//! Nonblocking, bounded subprocess pipes shared by probing and frame decoding.
//!
//! The pipes are Unix descriptors (a socket pair for stdout, `O_NONBLOCK`
//! stderr, `poll` readiness). Without them, spawning refuses with
//! `VideoError::Unsupported` before any child exists (decision `platform/cfg-module-boundary`).

use std::{
    fs::File,
    io::{self, Read},
    process::{Child, ChildStderr, Command},
    thread,
    time::{Duration, Instant},
};
#[cfg(unix)]
use std::{
    os::{fd::OwnedFd, unix::net::UnixStream},
    process::Stdio,
};

#[cfg(unix)]
use rustix::fs::{self, OFlags};

/// Read end of the child's stdout.
#[cfg(unix)]
pub(crate) type StdoutPipe = UnixStream;
/// Never constructed off Unix: spawning refuses first.
#[cfg(not(unix))]
pub(crate) type StdoutPipe = std::process::ChildStdout;

use crate::{PrepareCancel, VideoError};

/// Maximum time spent reaping a child after kill; kernel stalls become an explicit error.
const STOP_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug)]
pub(crate) struct Process {
    pub(crate) child: Child,
    pub(crate) stdout: StdoutPipe,
    pub(crate) stderr: ChildStderr,
    reaped: bool,
    kill_sent: bool,
    retiring_since: Option<Instant>,
    #[cfg(test)]
    reap_gate: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

impl Process {
    pub(crate) fn spawn(command: &mut Command, input: &File) -> Result<Self, VideoError> {
        Self::spawn_owned(command, input).map_err(OwnedProcessFailure::finish)
    }

    #[cfg(unix)]
    fn spawn_owned(command: &mut Command, input: &File) -> Result<Self, OwnedProcessFailure> {
        Self::spawn_owned_with_setup(command, input, |process| {
            let flags = fs::fcntl_getfl(&process.stderr).map_err(io::Error::from)?;
            fs::fcntl_setfl(&process.stderr, flags | OFlags::NONBLOCK).map_err(io::Error::from)?;
            Ok(())
        })
    }

    /// No nonblocking pipes on this OS: refuses before spawning.
    #[cfg(not(unix))]
    fn spawn_owned(_command: &mut Command, _input: &File) -> Result<Self, OwnedProcessFailure> {
        Err(VideoError::Unsupported("nonblocking subprocess pipes on this OS").into())
    }

    #[cfg(unix)]
    fn spawn_owned_with_setup(
        command: &mut Command,
        input: &File,
        setup: impl FnOnce(&mut Self) -> Result<(), VideoError>,
    ) -> Result<Self, OwnedProcessFailure> {
        let (stdout, writer) = UnixStream::pair().map_err(VideoError::from)?;
        stdout.set_nonblocking(true).map_err(VideoError::from)?;
        let child = command
            .stdin(Stdio::from(crate::ffmpeg_input::independent(input)?))
            .stdout(Stdio::from(OwnedFd::from(writer)))
            .stderr(Stdio::piped())
            .env("LC_ALL", "C")
            .spawn();
        // Release retained parent writers even when spawning failed.
        command.stdout(Stdio::null()).stdin(Stdio::null());
        let mut child = child.map_err(VideoError::from)?;
        let Some(stderr) = child.stderr.take() else {
            return Err(OwnedProcessFailure::retire(
                VideoError::Protocol("missing stderr pipe"),
                RetainedChild::Bare {
                    child,
                    reaped: false,
                    kill_sent: false,
                },
            ));
        };
        let mut process = Self {
            child,
            stdout,
            stderr,
            reaped: false,
            kill_sent: false,
            retiring_since: None,
            #[cfg(test)]
            reap_gate: None,
        };
        if let Err(error) = setup(&mut process) {
            return Err(OwnedProcessFailure::retire(
                error,
                RetainedChild::Process(process),
            ));
        }
        Ok(process)
    }

    /// One kill request followed by nonblocking reap attempts; ownership stays here.
    pub(crate) fn poll_stop(&mut self) -> Result<bool, VideoError> {
        self.retiring_since.get_or_insert_with(Instant::now);
        #[cfg(test)]
        if self
            .reap_gate
            .as_ref()
            .is_some_and(|gate| !gate.load(std::sync::atomic::Ordering::Acquire))
        {
            if !self.kill_sent {
                self.child.kill()?;
                self.kill_sent = true;
            }
            return Ok(false);
        }
        poll_child(&mut self.child, &mut self.reaped, &mut self.kill_sent)
    }

    pub(crate) fn stop(&mut self) -> Result<(), VideoError> {
        let deadline = *self.retiring_since.get_or_insert_with(Instant::now) + STOP_TIMEOUT;
        loop {
            if self.poll_stop()? {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(VideoError::Timeout("reaping decoder"));
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Block until the child is reaped, even if the bounded stop times out.
    /// Call only on the dedicated decode thread. Its `JoinHandle` owner enforces the join deadline.
    ///
    /// # Errors
    /// Returns the original kill or wait error after reaping the child.
    pub(crate) fn stop_until_reaped(&mut self) -> Result<(), VideoError> {
        let stopped = self.stop();
        if stopped.is_err() {
            self.quarantine();
        }
        match stopped {
            Err(VideoError::Timeout(_)) => Ok(()),
            other => other,
        }
    }

    /// Dedicated decoder-worker quarantine, used only after a failed bounded stop.
    /// Never return while an actual child is still owned and unreaped.
    pub(crate) fn quarantine(&mut self) {
        while !self.reaped {
            let _ = self.poll_stop();
            if !self.reaped {
                thread::sleep(Duration::from_millis(2));
            }
        }
    }

    /// Share only the existing test-only reap gate with a controlled decoder owner.
    #[cfg(test)]
    pub(crate) fn set_reap_gate_for_test(
        &mut self,
        gate: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        self.reap_gate = Some(gate);
    }

    pub(crate) fn status(&mut self) -> Result<Option<std::process::ExitStatus>, VideoError> {
        let status = self.child.try_wait()?;
        self.reaped |= status.is_some();
        Ok(status)
    }
}

/// Only failed preparation paths own this guard. Its emergency Drop may block;
/// callers must keep it on a dedicated preparation/producer worker, never a UI actor.
#[derive(Debug)]
pub(crate) enum RetainedChild {
    Process(Process),
    Bare {
        child: Child,
        reaped: bool,
        kill_sent: bool,
    },
}
impl RetainedChild {
    pub(crate) fn poll_stop(&mut self) -> Result<bool, VideoError> {
        match self {
            Self::Process(process) => process.poll_stop(),
            Self::Bare {
                child,
                reaped,
                kill_sent,
            } => poll_child(child, reaped, kill_sent),
        }
    }
    pub(crate) fn retirement_pending(&self) -> bool {
        match self {
            Self::Process(process) => !process.reaped,
            Self::Bare { reaped, .. } => !reaped,
        }
    }
}
impl Drop for RetainedChild {
    fn drop(&mut self) {
        while self.retirement_pending() {
            let _ = self.poll_stop();
            if self.retirement_pending() {
                thread::sleep(Duration::from_millis(2));
            }
        }
    }
}
fn poll_child(
    child: &mut Child,
    reaped: &mut bool,
    kill_sent: &mut bool,
) -> Result<bool, VideoError> {
    if *reaped {
        return Ok(true);
    }
    if child.try_wait()?.is_some() {
        *reaped = true;
        return Ok(true);
    }
    if !*kill_sent {
        // Mark only an accepted kill; transient errors can be retried explicitly.
        child.kill()?;
        *kill_sent = true;
    }
    if child.try_wait()?.is_some() {
        *reaped = true;
    }
    Ok(*reaped)
}

#[derive(Debug)]
pub(crate) struct OwnedProcessFailure {
    pub(crate) error: VideoError,
    pub(crate) cleanup: Option<std::sync::Arc<str>>,
    pub(crate) pending: Option<Box<RetainedChild>>,
    pub(crate) retiring_since: Option<Instant>,
}
impl From<VideoError> for OwnedProcessFailure {
    fn from(error: VideoError) -> Self {
        Self {
            error,
            cleanup: None,
            pending: None,
            retiring_since: None,
        }
    }
}
impl From<io::Error> for OwnedProcessFailure {
    fn from(error: io::Error) -> Self {
        VideoError::Io(error).into()
    }
}
impl OwnedProcessFailure {
    fn retire(error: VideoError, mut owner: RetainedChild) -> Self {
        let since = Instant::now();
        let deadline = since + STOP_TIMEOUT;
        loop {
            match owner.poll_stop() {
                Ok(true) => {
                    return Self {
                        error,
                        cleanup: None,
                        pending: None,
                        retiring_since: Some(since),
                    };
                }
                Err(cleanup) => {
                    return Self {
                        error,
                        cleanup: Some(cleanup.to_string().into()),
                        pending: Some(Box::new(owner)),
                        retiring_since: Some(since),
                    };
                }
                Ok(false) if Instant::now() >= deadline => {
                    return Self {
                        error,
                        cleanup: Some("probe retirement deadline".into()),
                        pending: Some(Box::new(owner)),
                        retiring_since: Some(since),
                    };
                }
                Ok(false) => thread::sleep(Duration::from_millis(2)),
            }
        }
    }
    /// Compatibility failure path: quarantine locally, preserving the original API.
    /// This emergency cleanup can outlive the normal preparation deadline.
    pub(crate) fn finish(mut self) -> VideoError {
        drop(self.pending.take());
        match self.cleanup {
            Some(fault) => {
                VideoError::Cleanup(format!("{}; retirement failed: {fault}", self.error).into())
            }
            None => self.error,
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if !self.reaped {
            // Explicit stop owns bounded reaping. Drop never waits on the child.
            let _ = self.child.kill();
            let _ = self.child.try_wait();
        }
    }
}

/// Read available bytes once, distinguishing EOF from a temporarily empty pipe.
pub(crate) fn read_available(
    reader: &mut impl Read,
    buffer: &mut [u8],
) -> Result<Option<usize>, VideoError> {
    match reader.read(buffer) {
        Ok(count) => Ok(Some(count)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn capture_controlled(
    command: &mut Command,
    input: &File,
    control: &PrepareCancel,
) -> Result<Vec<u8>, VideoError> {
    capture_owned_controlled(command, input, control).map_err(OwnedProcessFailure::finish)
}

pub(crate) fn capture_owned_controlled(
    command: &mut Command,
    input: &File,
    control: &PrepareCancel,
) -> Result<Vec<u8>, OwnedProcessFailure> {
    control.check_stage(
        "probe-admission",
        Instant::now(),
        format_args!("owner=none"),
    )?;
    let process = Process::spawn_owned(command, input)?;
    capture_owned_process(process, control)
}
fn capture_owned_process(
    mut process: Process,
    control: &PrepareCancel,
) -> Result<Vec<u8>, OwnedProcessFailure> {
    const MAX_PROBE_BYTES: usize = 64 * 1024;
    let started = Instant::now();
    let result = (|| {
        let mut output = Vec::new();
        let mut error_bytes = 0;
        let mut stdout_eof = false;
        let mut stderr_eof = false;
        let mut buffer = [0; 4096];
        loop {
            control.check_stage("ffprobe-capture", started, format_args!(
                "owner=probe pid={} reaped={} stdout_eof={} stderr_eof={} stdout_bytes={} stderr_bytes={}",
                process.child.id(), process.reaped, stdout_eof, stderr_eof, output.len(), error_bytes,
            ))?;
            if let Some(count) = read_available(&mut process.stdout, &mut buffer)? {
                stdout_eof |= count == 0;
                if output.len() + count > MAX_PROBE_BYTES {
                    return Err(VideoError::Limit("probe output"));
                }
                output.extend_from_slice(&buffer[..count]);
            }
            if let Some(count) = read_available(&mut process.stderr, &mut buffer)? {
                stderr_eof |= count == 0;
                error_bytes += count;
                if error_bytes > MAX_PROBE_BYTES {
                    return Err(VideoError::Limit("probe diagnostics"));
                }
            }
            if stdout_eof
                && stderr_eof
                && let Some(status) = process.status()?
            {
                return if status.success() {
                    Ok(output)
                } else {
                    Err(VideoError::Backend("ffprobe", status.code()))
                };
            }
            thread::sleep(Duration::from_millis(2));
        }
    })();
    let since = *process.retiring_since.get_or_insert_with(Instant::now);
    match process.stop() {
        Ok(()) => result.map_err(|error| OwnedProcessFailure {
            error,
            cleanup: None,
            pending: None,
            retiring_since: Some(since),
        }),
        Err(cleanup) => Err(OwnedProcessFailure {
            error: result.err().unwrap_or_else(|| {
                VideoError::Cleanup("probe retirement failed after capture".into())
            }),
            cleanup: Some(cleanup.to_string().into()),
            pending: Some(Box::new(RetainedChild::Process(process))),
            retiring_since: Some(since),
        }),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEST: AtomicU64 = AtomicU64::new(0);

    /// Baseline finding 13 on macOS: each spawn reads its stdin from the start,
    /// whatever an earlier spawn consumed. `cat` reads stdin itself, the way
    /// FFmpeg reads `/dev/fd/0` (a dup) on macOS; with a shared description the
    /// second spawn would see EOF.
    #[test]
    fn consecutive_spawns_read_the_input_from_its_start() {
        use std::io::{Seek, SeekFrom, Write};
        let path = std::env::temp_dir().join(format!(
            "wlr-video-spawn-input-{}-{}",
            std::process::id(),
            NEXT_TEST.fetch_add(1, Ordering::Relaxed)
        ));
        File::create(&path)
            .unwrap()
            .write_all(b"probe then decode")
            .unwrap();
        let mut input = File::open(&path).unwrap();
        input.seek(SeekFrom::Start(6)).unwrap();
        let control = PrepareCancel::new();
        for spawn in ["probe", "decode", "audio"] {
            let output = capture_controlled(&mut Command::new("/bin/cat"), &input, &control)
                .unwrap_or_else(|error| panic!("{spawn}: {error}"));
            assert_eq!(output, b"probe then decode", "{spawn}");
        }
        assert_eq!(input.stream_position().unwrap(), 6);
        std::fs::remove_file(path).unwrap();
    }

    struct HangingProbe {
        pid_file: std::path::PathBuf,
    }
    impl HangingProbe {
        fn new() -> Self {
            use std::os::unix::fs::DirBuilderExt;
            let directory = std::env::temp_dir().join(format!(
                "wlr-prepare-child-{}-{}",
                std::process::id(),
                NEXT_TEST.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&directory)
                .expect("create private test directory");
            Self {
                pid_file: directory.join("pid"),
            }
        }
        fn command(&self) -> Command {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", "echo $$ > \"$1\"; exec /bin/sleep 30", "prepare-test"]);
            command.arg(&self.pid_file);
            command
        }
        fn assert_reaped(&self) {
            let pid = std::fs::read_to_string(&self.pid_file).expect("child published its pid");
            let pid: u32 = pid.trim().parse().expect("numeric child pid");
            assert!(
                !std::path::Path::new(&format!("/proc/{pid}")).exists(),
                "owned child {pid} still exists or is a zombie"
            );
        }
    }
    impl Drop for HangingProbe {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.pid_file);
            let _ = std::fs::remove_dir(self.pid_file.parent().expect("private test directory"));
        }
    }

    #[test]
    fn oversized_probe_stdout_or_diagnostics_are_stopped_and_reaped() {
        for descriptor in [1, 2] {
            let probe = HangingProbe::new();
            let script = format!(
                "import os,sys,time;open(sys.argv[1], 'w').write(str(os.getpid()));os.write({descriptor}, bytes(70000));time.sleep(30)"
            );
            let result = capture_controlled(
                Command::new("/usr/bin/python3")
                    .args(["-I", "-c", &script])
                    .arg(&probe.pid_file),
                &File::open("/dev/null").unwrap(),
                &PrepareCancel::new(),
            );
            assert!(matches!(
                result,
                Err(VideoError::Limit("probe output" | "probe diagnostics"))
            ));
            probe.assert_reaped();
        }
    }

    #[test]
    fn cancelled_hanging_probe_is_killed_and_reaped() {
        let probe = HangingProbe::new();
        let control = PrepareCancel::new();
        let cancel = control.clone();
        let pid_file = probe.pid_file.clone();
        let canceller = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !pid_file.exists() {
                assert!(Instant::now() < deadline, "probe did not start");
                thread::sleep(Duration::from_millis(2));
            }
            cancel.cancel();
        });
        let started = Instant::now();
        let result = capture_controlled(
            &mut probe.command(),
            &File::open("/dev/null").unwrap(),
            &control,
        );
        canceller.join().unwrap();
        assert!(matches!(result, Err(VideoError::Cancelled)), "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(1));
        probe.assert_reaped();
    }

    #[test]
    fn hanging_probe_uses_original_shared_deadline_and_is_reaped() {
        let probe = HangingProbe::new();
        let control = PrepareCancel::new();
        // Spend part of the one preparation budget before entering the probe.
        thread::sleep(Duration::from_secs(1));
        let shared = control.clone();
        let started = Instant::now();
        let result = capture_controlled(
            &mut probe.command(),
            &File::open("/dev/null").unwrap(),
            &shared,
        );
        let elapsed = started.elapsed();
        assert!(
            matches!(result, Err(VideoError::Timeout("preparing audio"))),
            "{result:?}"
        );
        assert!(elapsed >= Duration::from_millis(3_800), "{elapsed:?}");
        assert!(elapsed < Duration::from_millis(4_800), "{elapsed:?}");
        probe.assert_reaped();
        let expired = capture_controlled(
            &mut Command::new("/does/not/exist"),
            &File::open("/dev/null").unwrap(),
            &control,
        );
        assert!(matches!(
            expired,
            Err(VideoError::Timeout("preparing audio"))
        ));
    }
}

/// Hold the actual child's reap behind a test gate, without fake process ownership.
#[cfg(test)]
pub(crate) fn delayed_probe_failure() -> (
    OwnedProcessFailure,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    u32,
) {
    let gate = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut process = Process::spawn(
        Command::new("/bin/sleep").arg("30"),
        &File::open("/dev/null").unwrap(),
    )
    .unwrap();
    let pid = process.child.id();
    process.reap_gate = Some(std::sync::Arc::clone(&gate));
    let control = PrepareCancel::new();
    control.cancel();
    let failure = capture_owned_process(process, &control).unwrap_err();
    (failure, gate, pid)
}

#[cfg(all(test, unix))]
mod owned_retirement_tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    #[test]
    fn post_spawn_setup_failure_retains_actual_child_and_initial_stop_clock() {
        let gate = Arc::new(AtomicBool::new(false));
        let mut pid = 0;
        let mut failure = Process::spawn_owned_with_setup(
            Command::new("/bin/sleep").arg("30"),
            &File::open("/dev/null").unwrap(),
            |process| {
                pid = process.child.id();
                process.reap_gate = Some(Arc::clone(&gate));
                Err(VideoError::Io(io::Error::other("stderr nonblocking setup")))
            },
        )
        .unwrap_err();
        let retained = failure
            .pending
            .as_ref()
            .is_some_and(|owner| owner.retirement_pending());
        let child_exists = std::path::Path::new(&format!("/proc/{pid}")).exists();
        let clock = failure.retiring_since.unwrap();
        let already_expired = clock.elapsed() >= STOP_TIMEOUT;
        gate.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(2);
        while failure
            .pending
            .as_mut()
            .is_some_and(|owner| !owner.poll_stop().unwrap())
        {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        assert!(retained && child_exists && already_expired);
        assert!(
            matches!(failure.error, VideoError::Io(_)),
            "primary setup error stays distinct"
        );
        assert!(
            failure.cleanup.is_some(),
            "late reap must not clear prior uncertainty"
        );
        assert_eq!(failure.retiring_since, Some(clock));
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    }

    #[test]
    fn missing_pipe_fallback_guard_reaps_actual_bare_child() {
        let child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        let owner = RetainedChild::Bare {
            child,
            reaped: false,
            kill_sent: false,
        };
        drop(owner);
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    }

    #[test]
    fn decoder_worker_quarantine_keeps_actual_child_until_reap_then_returns_cleanup() {
        let gate = Arc::new(AtomicBool::new(false));
        let mut process = Process::spawn(
            Command::new("/bin/sleep").arg("30"),
            &File::open("/dev/null").unwrap(),
        )
        .unwrap();
        let pid = process.child.id();
        process.reap_gate = Some(Arc::clone(&gate));
        let (entered, wait) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let error = process.stop().unwrap_err();
            let fault = VideoError::Cleanup(error.to_string().into());
            entered.send(()).unwrap();
            process.quarantine();
            fault
        });
        let entered_result = wait.recv_timeout(Duration::from_secs(2));
        let still_owned = !worker.is_finished();
        let child_exists = std::path::Path::new(&format!("/proc/{pid}")).exists();
        gate.store(true, Ordering::Release);
        let fault = worker.join().unwrap();
        assert!(entered_result.is_ok() && still_owned && child_exists);
        assert!(matches!(fault, VideoError::Cleanup(_)));
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    }
}

#[cfg(all(test, unix))]
mod clean_failure_clock_tests {
    use super::*;

    #[test]
    fn clean_setup_and_cancelled_probe_reap_preserve_actual_retirement_start() {
        let input = File::open("/dev/null").unwrap();
        let setup_begin = Instant::now();
        let setup =
            Process::spawn_owned_with_setup(Command::new("/bin/sleep").arg("30"), &input, |_| {
                Err(VideoError::Protocol("controlled post-spawn setup error"))
            })
            .unwrap_err();
        assert!(setup.pending.is_none() && setup.cleanup.is_none());
        assert!(
            setup
                .retiring_since
                .is_some_and(|since| since >= setup_begin && since <= Instant::now())
        );
        assert!(matches!(
            setup.error,
            VideoError::Protocol("controlled post-spawn setup error")
        ));

        let process = Process::spawn(Command::new("/bin/sleep").arg("30"), &input).unwrap();
        let pid = process.child.id();
        let control = PrepareCancel::new();
        control.cancel();
        let capture_begin = Instant::now();
        let capture = capture_owned_process(process, &control).unwrap_err();
        assert!(capture.pending.is_none() && capture.cleanup.is_none());
        assert!(
            capture
                .retiring_since
                .is_some_and(|since| since >= capture_begin && since <= Instant::now())
        );
        assert!(matches!(capture.error, VideoError::Cancelled));
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    }
}
