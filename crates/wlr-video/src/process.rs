//! Nonblocking, bounded subprocess pipes shared by probing and frame decoding.
//!
//! The pipes are Unix descriptors (a socket pair for stdout, `O_NONBLOCK`
//! stderr, `poll` readiness). The shared supervisor sets the worker limits and
//! starts it with only the environment set on its command. Without Unix pipes, spawning refuses with
//! `VideoError::Unsupported` before any child exists (decision `platform/cfg-module-boundary`).

use std::{
    fs::File,
    io::{self, Read},
    process::{ChildStderr, Command, ExitStatus},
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
#[cfg(unix)]
use wlr_process::{
    limits::{Profile, Resource},
    supervisor::Supervised,
};

/// Read end of the child's stdout.
#[cfg(unix)]
pub(crate) type StdoutPipe = UnixStream;
/// Never constructed off Unix: spawning refuses first.
#[cfg(not(unix))]
pub(crate) type StdoutPipe = std::process::ChildStdout;

use crate::{PrepareCancel, VideoError, prepare::PrepareStage};

/// Maximum time spent reaping a child after kill; kernel stalls become an explicit error.
#[cfg(unix)]
const STOP_TIMEOUT: Duration = Duration::from_millis(500);

/// Address-space cap of every video child. Measured peaks: CPU decode of 4K H.264
/// to RGBA in FFmpeg reaches 1.83 GiB with one thread and 2.69 GiB with 16 (the
/// libavcodec auto-thread cap); the VA-API helper on Intel iHD decodes under
/// 512 MiB and fails under 256 MiB. 8 GiB leaves threefold headroom over the
/// largest peak and still stops a runaway decoder long before the desktop's memory.
/// macOS has no usable `RLIMIT_AS` (decision `platform/macos-no-address-space-limit`).
#[cfg(target_os = "linux")]
const ADDRESS_BYTES: u64 = 8 << 30;

/// Cap descriptors, regular-file writes and (on Linux) address space, and disable
/// core dumps and privilege gains (decision `process/video-profile`).
#[cfg(unix)]
static VIDEO_PROFILE: Profile = Profile {
    limits: &[
        (Resource::CoreSize, 0),
        (Resource::OpenFiles, 256),
        (Resource::FileSize, 64 << 20),
        #[cfg(target_os = "linux")]
        (Resource::AddressSpace, ADDRESS_BYTES),
    ],
    #[cfg(target_os = "linux")]
    no_new_privs: true,
};

/// Keep explicit libva driver selection so a configured host can still decode in hardware.
#[cfg(unix)]
const FORWARDED_ENVIRONMENT: [&str; 2] = ["LIBVA_DRIVER_NAME", "LIBVA_DRIVERS_PATH"];

/// Off Unix, spawning fails before a child can be owned.
#[cfg(not(unix))]
#[derive(Debug)]
pub(crate) enum UnavailableChild {}

#[cfg(not(unix))]
impl UnavailableChild {
    pub(crate) fn id(&self) -> u32 {
        match *self {}
    }
}

#[derive(Debug)]
pub(crate) struct Process {
    #[cfg(unix)]
    pub(crate) child: Supervised,
    #[cfg(not(unix))]
    pub(crate) child: UnavailableChild,
    pub(crate) stdout: StdoutPipe,
    /// Packet metadata of a decoder (`framecrc`), or the diagnostics of ffprobe.
    pub(crate) stderr: ChildStderr,
    /// What an FFmpeg decoder says; apart from its metadata.
    log: Option<Log>,
    retiring_since: Option<Instant>,
}

/// The end of an FFmpeg decoder's log. The child's writes never wait: words that do not
/// fit the pipe are lost, not the picture.
#[derive(Debug)]
struct Log {
    pipe: ChildStderr,
    tail: Vec<u8>,
}

impl Log {
    const TAIL: usize = 4096;

    /// Take what has arrived, up to one full pipe; the log is not worth an error of its own.
    fn drain(&mut self) {
        let mut buffer = [0; Self::TAIL];
        for _ in 0..16 {
            let Ok(Some(count @ 1..)) = read_available(&mut self.pipe, &mut buffer) else {
                return;
            };
            self.tail.extend_from_slice(&buffer[..count]);
            let excess = self.tail.len().saturating_sub(Self::TAIL);
            self.tail.drain(..excess);
        }
    }
}

impl Process {
    pub(crate) fn spawn(command: &mut Command, input: &File) -> Result<Self, VideoError> {
        Self::spawn_owned(command, input).map_err(OwnedProcessFailure::finish)
    }

    /// Keep the decoder's log from filling its pipe.
    pub(crate) fn drain_log(&mut self) {
        if let Some(log) = &mut self.log {
            log.drain();
        }
    }

    /// The error of this decoder, which exited with `code`: its own words when it left any.
    pub(crate) fn failure(&mut self, backend: &'static str, code: Option<i32>) -> VideoError {
        self.drain_log();
        let said = self.log.as_ref().and_then(|log| decode_failure(&log.tail));
        said.map_or(VideoError::Backend(backend, code), VideoError::Undecodable)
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
}

#[cfg(unix)]
fn nonblocking(pipe: &impl std::os::fd::AsFd) -> io::Result<()> {
    let flags = fs::fcntl_getfl(pipe)?;
    Ok(fs::fcntl_setfl(pipe, flags | OFlags::NONBLOCK)?)
}

#[cfg(unix)]
impl Process {
    /// Run an FFmpeg decode of `command`: raw `format` data to `stdout`, packet metadata to
    /// `stderr`, the log apart from both. FFmpeg writes its log only to the child's stderr,
    /// in pieces that would break metadata lines, so the metadata gets its own pipe.
    pub(crate) fn spawn_ffmpeg(
        mut command: Command,
        format: &str,
        input: &File,
    ) -> Result<Self, VideoError> {
        let (metadata, writer) = io::pipe()?;
        let writer = wlr_process::supervisor::inherit(&mut command, writer.into());
        command.args([
            "-f",
            "tee",
            &format!("[f={format}]pipe:1|[f=framecrc]pipe:{writer}"),
        ]);
        let (log, log_writer) = io::pipe()?;
        nonblocking(&log_writer)?;
        Self::spawn_owned_with_setup(&mut command, input, (log, log_writer), |process| {
            Self::set_nonblocking(process)?;
            nonblocking(&metadata)?;
            process.log = Some(Log {
                pipe: std::mem::replace(&mut process.stderr, OwnedFd::from(metadata).into()),
                tail: Vec::new(),
            });
            Ok(())
        })
        .map_err(OwnedProcessFailure::finish)
    }

    fn set_nonblocking(process: &mut Self) -> Result<(), VideoError> {
        process.stdout.set_nonblocking(true)?;
        nonblocking(&process.stderr)?;
        Ok(())
    }

    fn spawn_owned(command: &mut Command, input: &File) -> Result<Self, OwnedProcessFailure> {
        Self::spawn_owned_with_setup(command, input, io::pipe()?, Self::set_nonblocking)
    }

    fn spawn_owned_with_setup(
        command: &mut Command,
        input: &File,
        (stderr_reader, stderr_writer): (io::PipeReader, io::PipeWriter),
        setup: impl FnOnce(&mut Self) -> Result<(), VideoError>,
    ) -> Result<Self, OwnedProcessFailure> {
        let (stdout, writer) = UnixStream::pair().map_err(VideoError::from)?;
        command
            .stdin(Stdio::from(crate::ffmpeg_input::independent(input)?))
            .stdout(Stdio::from(OwnedFd::from(writer)))
            .stderr(Stdio::from(OwnedFd::from(stderr_writer)))
            .env("LC_ALL", "C");
        for name in FORWARDED_ENVIRONMENT {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let child = Supervised::spawn(command, &VIDEO_PROFILE);
        // Release retained parent writers even when spawning failed.
        command
            .stdout(Stdio::null())
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        let mut process = Self {
            child: child.map_err(VideoError::from)?,
            stdout,
            stderr: ChildStderr::from(OwnedFd::from(stderr_reader)),
            log: None,
            retiring_since: None,
        };
        if let Err(error) = setup(&mut process) {
            return Err(OwnedProcessFailure::retire(error, process));
        }
        Ok(process)
    }

    pub(crate) fn id(&self) -> u32 {
        self.child.id()
    }

    fn is_reaped(&self) -> bool {
        self.child.reaped().is_some()
    }

    /// Signal the group before a nonblocking reap; ownership stays here.
    pub(crate) fn poll_stop(&mut self) -> Result<bool, VideoError> {
        self.retiring_since.get_or_insert_with(Instant::now);
        self.child.kill();
        if self.child.try_reap()?.is_none() {
            return Ok(false);
        }
        match self.child.terminal_uncertainty() {
            Some(reason) => Err(VideoError::Cleanup(reason.into())),
            None => Ok(true),
        }
    }

    pub(crate) fn stop(&mut self) -> Result<(), VideoError> {
        let deadline = *self.retiring_since.get_or_insert_with(Instant::now) + STOP_TIMEOUT;
        match self.child.retire_until(deadline) {
            Ok(_) => Ok(()),
            Err(_)
                if !self.is_reaped()
                    && self.child.terminal_uncertainty().is_none()
                    && Instant::now() >= deadline =>
            {
                Err(VideoError::Timeout("reaping decoder"))
            }
            Err(error) => Err(VideoError::Cleanup(error.reason().into())),
        }
    }

    /// Dedicated decoder-worker quarantine, used only after a failed bounded stop.
    /// Never return while an actual child is still owned and unreaped.
    pub(crate) fn quarantine(&mut self) {
        while !self.is_reaped() {
            if self.child.kill_and_reap().is_err() {
                thread::sleep(Duration::from_millis(2));
            }
        }
    }

    /// Delay reap of the real child in tests of decoder ownership.
    #[cfg(test)]
    pub(crate) fn set_reap_gate_for_test(
        &mut self,
        gate: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        self.child.hold_reap_for_test(gate);
    }

    pub(crate) fn status(&mut self) -> Result<Option<ExitStatus>, VideoError> {
        if !self.child.wait_exit(Duration::ZERO)? {
            return Ok(None);
        }
        // The exited leader still reserves the group ID until reap.
        self.child.kill();
        self.child.try_reap().map_err(VideoError::from)
    }
}

#[cfg(not(unix))]
impl Process {
    pub(crate) fn spawn_ffmpeg(
        mut command: Command,
        _format: &str,
        input: &File,
    ) -> Result<Self, VideoError> {
        Self::spawn(&mut command, input)
    }

    /// No nonblocking pipes on this OS: refuses before spawning.
    fn spawn_owned(_command: &mut Command, _input: &File) -> Result<Self, OwnedProcessFailure> {
        Err(VideoError::Unsupported("nonblocking subprocess pipes on this OS").into())
    }

    pub(crate) fn id(&self) -> u32 {
        match self.child {}
    }

    fn is_reaped(&self) -> bool {
        match self.child {}
    }

    pub(crate) fn poll_stop(&mut self) -> Result<bool, VideoError> {
        match self.child {}
    }

    pub(crate) fn stop(&mut self) -> Result<(), VideoError> {
        match self.child {}
    }

    pub(crate) fn quarantine(&mut self) {
        match self.child {}
    }

    pub(crate) fn status(&mut self) -> Result<Option<ExitStatus>, VideoError> {
        match self.child {}
    }

    #[cfg(test)]
    pub(crate) fn set_reap_gate_for_test(
        &mut self,
        _gate: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        match self.child {}
    }
}

/// Only failed preparation paths own this guard. Its emergency Drop may block;
/// callers must keep it on a dedicated preparation/producer worker, never a UI actor.
#[derive(Debug)]
pub(crate) struct RetainedChild(Process);

impl RetainedChild {
    pub(crate) fn poll_stop(&mut self) -> Result<bool, VideoError> {
        self.0.poll_stop()
    }

    pub(crate) fn retirement_pending(&self) -> bool {
        !self.0.is_reaped()
    }
}

impl Drop for RetainedChild {
    fn drop(&mut self) {
        self.0.quarantine();
    }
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
    #[cfg(unix)]
    fn retire(error: VideoError, mut process: Process) -> Self {
        let since = *process.retiring_since.get_or_insert_with(Instant::now);
        let cleanup = match process.stop() {
            Ok(()) => None,
            Err(VideoError::Timeout(_)) => Some("probe retirement deadline".into()),
            Err(cleanup) => Some(cleanup.to_string().into()),
        };
        let pending = cleanup.as_ref().map(|_| Box::new(RetainedChild(process)));
        Self {
            error,
            cleanup,
            pending,
            retiring_since: Some(since),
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
        PrepareStage::Probe,
        Instant::now(),
        format_args!("owner=none"),
    )?;
    let process = Process::spawn_owned(command, input)?;
    capture_owned_process(process, control)
}
/// The refusal of a probe that exited with `code`: the format it recognised outside the
/// whitelist, or its error lines.
fn refusal(diagnostics: &[u8], code: Option<i32>) -> VideoError {
    let text = String::from_utf8_lossy(diagnostics);
    if let Some((format, allowed)) = text.lines().find_map(refused_format) {
        return VideoError::Unreadable(bounded(&format!(
            "format {format} is not supported here, only {allowed}"
        )));
    }
    said(text.lines()).map_or(VideoError::Backend("ffprobe", code), VideoError::Unreadable)
}

/// `[gif @ 0x…] Format not on whitelist 'mov,avi'`: the format of the file, which only the
/// tag names, and the whitelist.
fn refused_format(line: &str) -> Option<(&str, &str)> {
    let (tag, allowed) = line.split_once("] Format not on whitelist '")?;
    let (format, _) = tag.strip_prefix('[')?.split_once(" @ ")?;
    Some((format, allowed.strip_suffix('\'')?))
}

/// Why a decode failed, from the end of FFmpeg's log. A damaged stream makes the codec
/// report every packet, and the stages after the failed one repeat its error, so the reason
/// is the first line of a pipeline stage (`[vist#0:0/h264 @ …]`) with the line before it.
fn decode_failure(log: &[u8]) -> Option<Box<str>> {
    let text = String::from_utf8_lossy(log);
    let lines: Vec<_> = text
        .lines()
        .filter(|line| !line.is_empty() && !line.trim_start().starts_with("Last message repeated"))
        .collect();
    let stage = |line: &&str| {
        line.strip_prefix('[')
            .and_then(|line| line.split_once(" @ "))
            .is_some_and(|(name, _)| name.contains('#'))
    };
    let last = lines
        .iter()
        .position(stage)
        .map_or(lines.len(), |index| index + 1);
    said(lines[last.saturating_sub(2)..last].iter().copied())
}

/// FFmpeg's words in one line: without the reporting components' addresses and the
/// descriptor path.
fn said<'a>(lines: impl Iterator<Item = &'a str>) -> Option<Box<str>> {
    let input = crate::ffmpeg_input::stdin_path().unwrap_or("stdin");
    let said = lines
        .map(|mut line| {
            while let Some((_, rest)) = line
                .strip_prefix('[')
                .and_then(|tagged| tagged.split_once("] "))
            {
                line = rest;
            }
            line.trim()
        })
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("; ")
        .replace(&format!("{input}: "), "");
    let said = bounded(&said);
    (!said.is_empty()).then_some(said)
}

/// Words of a tool can quote the file: no control characters, bounded length.
fn bounded(words: &str) -> Box<str> {
    const MAX_CHARS: usize = 240;
    words
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_CHARS)
        .collect::<String>()
        .into()
}
fn capture_owned_process(
    mut process: Process,
    control: &PrepareCancel,
) -> Result<Vec<u8>, OwnedProcessFailure> {
    const MAX_PROBE_BYTES: usize = 64 * 1024;
    let started = Instant::now();
    let result = (|| {
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut stdout_eof = false;
        let mut stderr_eof = false;
        let mut buffer = [0; 4096];
        loop {
            control.check_stage(PrepareStage::Probe, started, format_args!(
                "owner=probe pid={} reaped={} stdout_eof={} stderr_eof={} stdout_bytes={} stderr_bytes={}",
                process.id(), process.is_reaped(), stdout_eof, stderr_eof, output.len(), diagnostics.len(),
            ))?;
            if let Some(count) = read_available(&mut process.stdout, &mut buffer)? {
                stdout_eof |= count == 0;
                if count > 0 {
                    control.progress();
                }
                if output.len() + count > MAX_PROBE_BYTES {
                    return Err(VideoError::Limit("probe output"));
                }
                output.extend_from_slice(&buffer[..count]);
            }
            if let Some(count) = read_available(&mut process.stderr, &mut buffer)? {
                stderr_eof |= count == 0;
                if diagnostics.len() + count > MAX_PROBE_BYTES {
                    return Err(VideoError::Limit("probe diagnostics"));
                }
                diagnostics.extend_from_slice(&buffer[..count]);
            }
            if stdout_eof
                && stderr_eof
                && let Some(status) = process.status()?
            {
                return if status.success() {
                    Ok(output)
                } else {
                    Err(refusal(&diagnostics, status.code()))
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
            pending: Some(Box::new(RetainedChild(process))),
            retiring_since: Some(since),
        }),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEST: AtomicU64 = AtomicU64::new(0);

    /// What ffprobe says about a broken file is the reason the user reads.
    #[test]
    fn a_refused_probe_keeps_what_the_tool_said() {
        let input = crate::ffmpeg_input::stdin_path().unwrap();
        let said = format!(
            "[mov,mp4,m4a @ 0x55d0c8a0] moov atom not found\n{input}: Invalid data found\x1b[31m\n"
        );
        assert_eq!(
            refusal(said.as_bytes(), Some(1)).to_string(),
            "the media file cannot be read: moov atom not found; Invalid data found[31m"
        );
        assert!(matches!(
            refusal(b" \n", Some(1)),
            VideoError::Backend("ffprobe", Some(1))
        ));
        let long = refusal("é".repeat(5000).as_bytes(), None).to_string();
        assert!(long.chars().count() < 300, "{}", long.len());

        let mut failing = Command::new("/bin/sh");
        failing.args(["-c", "echo 'moov atom not found' >&2; exit 1"]);
        let file = File::open("/dev/null").unwrap();
        let error = capture_controlled(&mut failing, &file, &PrepareCancel::new());
        assert!(
            matches!(&error, Err(VideoError::Unreadable(said)) if &**said == "moov atom not found"),
            "{error:?}"
        );
    }

    #[test]
    fn a_refused_format_is_named() {
        let said =
            b"[gif @ 0x5] Format not on whitelist 'mov,avi'\n/proc/self/fd/0: Invalid argument\n";
        assert_eq!(
            refusal(said, Some(1)).to_string(),
            "the media file cannot be read: format gif is not supported here, only mov,avi"
        );
        let forged = format!(
            "[g\x1b[31mif{} @ 0x5] Format not on whitelist 'mov'\n",
            "x".repeat(5000)
        );
        let refused = refusal(forged.as_bytes(), Some(1)).to_string();
        assert!(
            !refused.contains('\x1b') && refused.len() < 300,
            "{refused}"
        );
    }

    #[test]
    fn a_failed_decode_names_the_first_stage_that_failed_and_the_codecs_reason() {
        let log = b"ncated line of the kept tail\n\
            [h264 @ 0x1] Invalid NAL unit size (0 > 4866).\n\
            [h264 @ 0x1] Error splitting the input into NAL units.\n\
            \x20   Last message repeated 3 times\n\
            [vist#0:0/h264 @ 0x2] [dec:h264 @ 0x3] Error submitting packet to decoder: Invalid data\n\
            [vist#0:0/h264 @ 0x2] [dec:h264 @ 0x3] Task finished with error: Invalid data\n\
            [vost#0:0/rawvideo @ 0x4] Task finished with error: Invalid argument\n";
        assert_eq!(
            decode_failure(log).as_deref(),
            Some(
                "Error splitting the input into NAL units.; \
                 Error submitting packet to decoder: Invalid data"
            )
        );
        assert_eq!(
            decode_failure(b"one\ntwo\nthree\n").as_deref(),
            Some("two; three")
        );
        assert_eq!(decode_failure(b"\n"), None);
    }

    /// A decoder that never stops talking neither waits for its owner nor grows it, and its
    /// metadata stays whole.
    #[test]
    fn a_talkative_decoder_is_not_held_up_and_only_the_end_of_its_log_is_kept() {
        let mut command = Command::new("/usr/bin/python3");
        command.args([
            "-c",
            "import os,re,sys\n\
             try:\n\
             \x20for _ in range(4000): os.write(2, b'x' * 99 + b'\\n')\n\
             except BlockingIOError: pass\n\
             os.write(int(re.search(r'framecrc.pipe:(\\d+)', sys.argv[-1])[1]), b'#metadata')\n\
             sys.exit(3)",
        ]);
        let input = File::open("/dev/null").unwrap();
        let mut process = Process::spawn_ffmpeg(command, "rawvideo", &input).unwrap();
        assert!(
            process.child.wait_exit(Duration::from_secs(10)).unwrap(),
            "the full log held the decoder"
        );
        let status = process.status().unwrap().expect("exited");
        assert_eq!(status.code(), Some(3));
        let mut metadata = [0; 64];
        let count = read_available(&mut process.stderr, &mut metadata).unwrap();
        assert_eq!(
            count.map(|count| &metadata[..count]),
            Some(&b"#metadata"[..])
        );
        assert_eq!(
            read_available(&mut process.stderr, &mut metadata).unwrap(),
            Some(0),
            "only the child held the writing end"
        );
        let failure = process.failure("ffmpeg", status.code());
        assert!(matches!(failure, VideoError::Undecodable(_)), "{failure}");
        assert_eq!(process.log.as_ref().unwrap().tail.len(), Log::TAIL);
    }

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

    #[cfg(target_os = "linux")]
    mod confinement {
        use super::*;
        use rustix::{
            io::Errno,
            process::{self, Pid, PidfdFlags, Signal, WaitOptions},
        };
        use std::{fs, os::unix::ffi::OsStrExt, path::Path};

        #[test]
        fn video_child_runs_confined_with_explicit_environment() {
            let input = File::open("/dev/null").unwrap();
            let control = PrepareCancel::new();
            let limits = capture_controlled(
                Command::new("/bin/sh").args([
                    "-c",
                    "/usr/bin/grep '^NoNewPrivs:' /proc/self/status; \
                     /usr/bin/grep '^Max core file size ' /proc/self/limits",
                ]),
                &input,
                &control,
            )
            .expect("capture child limits");
            let limits = std::str::from_utf8(&limits).unwrap();
            assert!(
                limits.lines().any(|line| line == "NoNewPrivs:\t1"),
                "{limits}"
            );
            let core = limits
                .lines()
                .find_map(|line| line.strip_prefix("Max core file size"))
                .expect("child core limit");
            assert_eq!(
                core.split_whitespace().collect::<Vec<_>>(),
                ["0", "0", "bytes"]
            );

            let environment =
                capture_controlled(Command::new("/usr/bin/env").arg("-0"), &input, &control)
                    .expect("capture child environment");
            let entries: Vec<_> = environment
                .strip_suffix(&[0])
                .expect("NUL-terminated environment")
                .split(|&byte| byte == 0)
                .map(|entry| {
                    let separator = entry
                        .iter()
                        .position(|&byte| byte == b'=')
                        .expect("environment assignment");
                    (&entry[..separator], &entry[separator + 1..])
                })
                .collect();
            let unexpected: Vec<_> = entries
                .iter()
                .map(|&(name, _)| name)
                .filter(|&name| {
                    ![
                        b"LC_ALL".as_slice(),
                        b"LIBVA_DRIVER_NAME",
                        b"LIBVA_DRIVERS_PATH",
                    ]
                    .contains(&name)
                })
                .map(String::from_utf8_lossy)
                .collect();
            assert!(
                unexpected.is_empty(),
                "unexpected environment names: {unexpected:?}"
            );
            assert!(entries.contains(&(b"LC_ALL", b"C")), "expected LC_ALL=C");
            for name in ["LIBVA_DRIVER_NAME", "LIBVA_DRIVERS_PATH"] {
                let expected = std::env::var_os(name);
                let actual = entries
                    .iter()
                    .find_map(|&(key, value)| (key == name.as_bytes()).then_some(value));
                assert!(
                    actual == expected.as_deref().map(OsStrExt::as_bytes),
                    "unexpected value or presence of {name}"
                );
            }
        }

        #[test]
        fn video_child_is_killed_with_its_process_group() {
            check_group_retirement("/bin/sleep 30 & echo $! > \"$1\"; wait", |decoder| {
                decoder.stop().expect("stop decoder fixture")
            });
        }

        #[test]
        fn video_group_is_killed_before_reaping_an_exited_leader() {
            let script = "/bin/sleep 30 & echo $! > \"$1\"; exit 0";
            check_group_retirement(script, |decoder| {
                assert!(decoder.child.wait_exit(Duration::from_secs(2)).unwrap());
                assert!(decoder.poll_stop().expect("stop decoder fixture"));
            });
            check_group_retirement(script, |decoder| {
                assert!(decoder.child.wait_exit(Duration::from_secs(2)).unwrap());
                assert!(decoder.status().unwrap().unwrap().success());
            });
        }

        fn check_group_retirement(script: &str, retire: impl FnOnce(&mut Process)) {
            // Adopt and reap this fixture's orphan even when PID 1 does not reap.
            struct RestoreSubreaper(Option<Pid>);
            impl Drop for RestoreSubreaper {
                fn drop(&mut self) {
                    process::set_child_subreaper(self.0).expect("restore test subreaper");
                }
            }
            let _restore = RestoreSubreaper(process::child_subreaper().unwrap());
            process::set_child_subreaper(Some(Pid::INIT)).expect("adopt the test grandchild");
            let probe = HangingProbe::new();
            let mut decoder = Process::spawn(
                Command::new("/bin/sh")
                    .args(["-c", script, "group-test"])
                    .arg(&probe.pid_file),
                &File::open("/dev/null").unwrap(),
            )
            .expect("spawn decoder fixture");
            let started = Instant::now() + Duration::from_secs(2);
            let grandchild = loop {
                if let Ok(contents) = fs::read_to_string(&probe.pid_file)
                    && let Some(line) = contents.strip_suffix('\n')
                {
                    break Pid::from_raw(line.parse().unwrap()).expect("grandchild PID");
                }
                assert!(Instant::now() < started, "grandchild did not start");
                thread::sleep(Duration::from_millis(2));
            };
            let grandchild_fd =
                process::pidfd_open(grandchild, PidfdFlags::empty()).expect("pin test grandchild");
            let proc_path = format!("/proc/{}", grandchild.as_raw_pid());
            let proc_path = Path::new(&proc_path);
            retire(&mut decoder);
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match process::waitpid(Some(grandchild), WaitOptions::NOHANG) {
                    Ok(Some((_, status))) => {
                        assert_eq!(status.terminating_signal(), Some(Signal::KILL.as_raw()));
                        break;
                    }
                    // The shell can reap its child before the group kill finishes.
                    Err(Errno::CHILD) if !proc_path.exists() => break,
                    Ok(None) | Err(Errno::CHILD | Errno::INTR) => (),
                    Err(error) => panic!("wait for the adopted grandchild: {error}"),
                }
                if Instant::now() >= deadline {
                    match process::pidfd_send_signal(&grandchild_fd, Signal::KILL) {
                        Ok(()) | Err(Errno::SRCH) => (),
                        Err(error) => panic!("clean up test grandchild: {error}"),
                    }
                    match process::waitpid(Some(grandchild), WaitOptions::empty()) {
                        Ok(_) | Err(Errno::CHILD) => (),
                        Err(error) => panic!("reap test grandchild after cleanup: {error}"),
                    }
                    panic!("grandchild survived the decoder's group kill");
                }
                thread::sleep(Duration::from_millis(2));
            }
            assert!(!proc_path.exists(), "grandchild still exists after reap");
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

    /// The end of a stream reads as zero bytes again and again; that is no progress.
    #[test]
    fn a_probe_that_hangs_after_its_output_ended_is_stalled() {
        let started = Instant::now();
        let result = capture_controlled(
            Command::new("/bin/sh").args(["-c", "exec /bin/sleep 30 >&-"]),
            &File::open("/dev/null").unwrap(),
            &PrepareCancel::with_limits(Duration::from_millis(300), Duration::from_secs(20)),
        );
        assert!(matches!(result, Err(VideoError::Timeout(_))), "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn hanging_probe_uses_original_shared_deadline_and_is_reaped() {
        let probe = HangingProbe::new();
        let control = PrepareCancel::with_limits(Duration::from_secs(5), Duration::from_secs(9));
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
            matches!(
                result,
                Err(VideoError::Timeout("reading the media headers"))
            ),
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
            Err(VideoError::Timeout("reading the media headers"))
        ));
    }
}

/// Hold the actual child's reap behind a test gate, without fake process ownership.
#[cfg(all(test, unix))]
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
    let pid = process.id();
    process.set_reap_gate_for_test(std::sync::Arc::clone(&gate));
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
            io::pipe().unwrap(),
            |process| {
                pid = process.child.id();
                process.set_reap_gate_for_test(Arc::clone(&gate));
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
    fn decoder_worker_quarantine_keeps_actual_child_until_reap_then_returns_cleanup() {
        let gate = Arc::new(AtomicBool::new(false));
        let mut process = Process::spawn(
            Command::new("/bin/sleep").arg("30"),
            &File::open("/dev/null").unwrap(),
        )
        .unwrap();
        let pid = process.child.id();
        process.set_reap_gate_for_test(Arc::clone(&gate));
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
        let setup = Process::spawn_owned_with_setup(
            Command::new("/bin/sleep").arg("30"),
            &input,
            io::pipe().unwrap(),
            |_| Err(VideoError::Protocol("controlled post-spawn setup error")),
        )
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
