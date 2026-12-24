use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Component, Path};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use crate::WebError;
use crate::cef_ipc::Header;
use crate::sandbox::ScopeProfile;

#[path = "cef_supervisor.rs"]
pub(crate) mod supervisor;

// These diagnostics never participate in recovery classification.
const STOP_PREFIX: &str = "WLR_CAPS_STOP1 ";
const STOP_LINE_MAX: usize = 512;
const HOST_LEASE: Duration = Duration::from_secs(5);
/// What a browser that goes, or one of its views, may take at most. Nothing healthy comes
/// near it: only the end itself, which the kernel tells, says that it is gone, and this
/// says that it hangs (decision `web/browser-leaves-by-event`).
pub(crate) const LEAVING_LIMIT: Duration = Duration::from_secs(10);
const FORWARD_MAX: usize = 16384;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StopCause {
    HostEof,
    HostReadError,
    HostLeaseExpired,
    /// The sandbox closed its input, as it does when it ends, and has not ended.
    SandboxNotEnding,
    ChildExit,
    ChildSignal,
}

fn wrapper_exit_code(
    status: ExitStatus,
    first_cause: Option<StopCause>,
    counts: ResourceCounts,
) -> i32 {
    use std::os::unix::process::ExitStatusExt;

    let code = status.code();
    let gpu_exit = code == Some(i32::from(crate::cef_gpu_frames::FAILURE_EXIT_CODE));
    // Preserve the GPU exit diagnostic only for a clean child exit.
    if !counts.within_limits() || gpu_exit && first_cause != Some(StopCause::ChildExit) {
        return 78;
    }
    code.unwrap_or_else(|| 128 + status.signal().unwrap_or(1))
}
impl StopCause {
    fn name(self) -> &'static str {
        match self {
            Self::HostEof => "host_eof",
            Self::HostReadError => "host_read_error",
            Self::HostLeaseExpired => "host_lease_expired",
            Self::SandboxNotEnding => "sandbox_not_ending",
            Self::ChildExit => "child_exit",
            Self::ChildSignal => "child_signal",
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FirstStop {
    cause: StopCause,
    host_age_ms: u64,
    queued: usize,
    io_errno: Option<i32>,
}
struct Forwarding {
    queued: Vec<u8>,
    last_host: Instant,
    first: Option<FirstStop>,
    /// Since when the sandbox takes no commands: it is ending, and its exit tells how.
    leaving: Option<Instant>,
}
/// What a supervisor with nothing to do waits for, besides the end of the sandbox.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Awaited {
    commands: bool,
    /// The sandbox takes what is queued for it.
    room: bool,
    deadline: Option<Instant>,
}
impl Forwarding {
    fn new(now: Instant) -> Self {
        Self {
            queued: Vec::with_capacity(FORWARD_MAX),
            last_host: now,
            first: None,
            leaving: None,
        }
    }
    fn note(
        &mut self,
        cause: StopCause,
        io_errno: Option<i32>,
        now: Instant,
        observe: &mut impl FnMut(FirstStop),
    ) {
        if self.first.is_none() {
            let first = FirstStop {
                cause,
                host_age_ms: u64::try_from(now.duration_since(self.last_host).as_millis())
                    .unwrap_or(u64::MAX),
                queued: self.queued.len(),
                io_errno,
            };
            self.first = Some(first); // Before observer emission or any stdin close action.
            observe(first);
        }
    }
    fn child_exit(
        &mut self,
        status: std::process::ExitStatus,
        now: Instant,
        observe: &mut impl FnMut(FirstStop),
    ) {
        use std::os::unix::process::ExitStatusExt;
        self.note(
            if status.signal().is_some() {
                StopCause::ChildSignal
            } else {
                StopCause::ChildExit
            },
            None,
            now,
            observe,
        );
    }
    /// What makes the next [`Self::step`] do something. An end that is not awaited is left
    /// out: its hang-up would be told again and again.
    fn awaited(&self) -> Awaited {
        if let Some(since) = self.leaving {
            return Awaited {
                commands: false,
                room: false,
                deadline: Some(since + LEAVING_LIMIT),
            };
        }
        let reads = self.queued.len() < FORWARD_MAX;
        Awaited {
            commands: reads,
            room: !self.queued.is_empty(),
            deadline: reads.then(|| self.last_host + HOST_LEASE),
        }
    }
    /// Moves commands from the host to the sandbox. True when the sandbox must be killed:
    /// the host is gone or silent and nobody needs the browser, or it hangs in its end.
    /// The supplied clock makes this production path controllable without sleeping in CPU controls.
    fn step<R: Read, W: Write>(
        &mut self,
        source: &mut R,
        sink: &mut Option<W>,
        mut now: impl FnMut() -> Instant,
        observe: &mut impl FnMut(FirstStop),
    ) -> bool {
        let mut bytes = [0; 8192];
        let available = FORWARD_MAX - self.queued.len();
        if self.first.is_none() && self.leaving.is_none() && available > 0 {
            let limit = available.min(bytes.len());
            match source.read(&mut bytes[..limit]) {
                Ok(0) => self.note(StopCause::HostEof, None, now(), observe),
                Ok(count) => {
                    self.last_host = now(); // Any command bytes, not only WLHB, renew the host lease.
                    self.queued.extend_from_slice(&bytes[..count]);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => self.note(
                    StopCause::HostReadError,
                    error.raw_os_error(),
                    now(),
                    observe,
                ),
            }
        }
        let at = now();
        if let Some(since) = self.leaving {
            if at.duration_since(since) >= LEAVING_LIMIT {
                self.note(StopCause::SandboxNotEnding, None, at, observe);
            }
        } else if available == 0 {
            // Pause host lease accounting while a full queue prevents reading.
            self.last_host = at;
        } else if at.duration_since(self.last_host) > HOST_LEASE {
            self.note(StopCause::HostLeaseExpired, None, at, observe);
        }
        if self.first.is_some() {
            return true;
        }
        if !self.queued.is_empty()
            && let Some(pipe) = sink
        {
            match pipe.write(&self.queued) {
                Ok(count) if count > 0 => {
                    self.queued.drain(..count);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Ok(_) | Err(_) => {
                    sink.take();
                    self.leaving = Some(at);
                }
            }
        }
        false
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ResourceCounts {
    pub(crate) oom: Option<u64>,
    pub(crate) oom_kill: Option<u64>,
    pub(crate) pids_max: Option<u64>,
}

impl ResourceCounts {
    fn from_text(memory: Option<&str>, pids: Option<&str>) -> Self {
        fn value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
            text.lines().find_map(|line| line.strip_prefix(key))
        }
        let memory = memory.and_then(|text| {
            let oom = value(text, "oom ")?.parse::<u64>().ok()?;
            let kills = value(text, "oom_kill ")?.parse::<u64>().ok()?;
            let group_kills = value(text, "oom_group_kill ").unwrap_or("0").parse().ok()?;
            Some((oom, kills.saturating_add(group_kills)))
        });
        Self {
            oom: memory.map(|(oom, _)| oom),
            oom_kill: memory.map(|(_, kills)| kills),
            pids_max: pids.and_then(|text| value(text, "max ")?.parse().ok()),
        }
    }

    pub(crate) fn read(memory: Option<&File>, pids: Option<&File>) -> Self {
        fn read<'a>(file: Option<&File>, bytes: &'a mut [u8]) -> Option<&'a str> {
            let count = rustix::io::pread(file?, &mut *bytes, 0).ok()?;
            std::str::from_utf8(&bytes[..count]).ok()
        }
        Self::from_text(read(memory, &mut [0; 4096]), read(pids, &mut [0; 4096]))
    }

    pub(crate) fn max(self, other: Self) -> Self {
        Self {
            oom: self.oom.max(other.oom),
            oom_kill: self.oom_kill.max(other.oom_kill),
            pids_max: self.pids_max.max(other.pids_max),
        }
    }

    pub(crate) fn complete(self) -> bool {
        self.oom.is_some() && self.oom_kill.is_some() && self.pids_max.is_some()
    }

    pub(crate) fn memory_exhausted(self) -> bool {
        self.oom.is_some_and(|oom| oom > 0) && self.oom_kill.is_some_and(|kills| kills > 0)
    }

    pub(crate) fn task_limit_reached(self) -> bool {
        self.pids_max.is_some_and(|max| max > 0)
    }

    pub(crate) fn within_limits(self) -> bool {
        self.oom == Some(0) && self.oom_kill == Some(0) && self.pids_max == Some(0)
    }
}

fn stop_line(
    first: FirstStop,
    phase: &str,
    status: Option<std::process::ExitStatus>,
    counts: ResourceCounts,
) -> String {
    use std::os::unix::process::ExitStatusExt;
    let value = serde_json::json!({
        "pid": std::process::id(), "phase": phase, "first": first.cause.name(),
        "host_age_ms": first.host_age_ms, "queued": first.queued, "io_errno": first.io_errno,
        "child_code": status.and_then(|s| s.code()), "child_signal": status.and_then(|s| s.signal()),
        "oom": counts.oom, "oom_kill": counts.oom_kill, "pids_max": counts.pids_max,
    });
    format!("\n{STOP_PREFIX}{value}\n")
}
fn independent_report_pipe() -> Option<File> {
    use rustix::fs::{FileType, Mode, OFlags};
    let errors = std::io::stderr();
    let original = rustix::fs::fstat(&errors).ok()?;
    if FileType::from_raw_mode(original.st_mode) != FileType::Fifo {
        return None;
    }
    // Opening proc-fd creates a new open-file description; no shared stderr flag is changed.
    let fd = rustix::fs::open(
        "/proc/self/fd/2",
        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let opened = rustix::fs::fstat(&fd).ok()?;
    if FileType::from_raw_mode(opened.st_mode) != FileType::Fifo
        || (opened.st_dev, opened.st_ino) != (original.st_dev, original.st_ino)
    {
        return None;
    }
    Some(File::from(fd))
}
fn emit_stop(pipe: &mut Option<File>, line: &str) {
    if line.len() <= STOP_LINE_MAX
        && let Some(pipe) = pipe
    {
        // One <=PIPE_BUF write on the separately-owned NONBLOCK pipe. No retry/flush/lock.
        let _ = rustix::io::write(pipe, line.as_bytes());
    }
}

/// Stderr is untrusted diagnostic input, never lifecycle/recovery authority.
/// Retains four provisional reports before verified supervisor binding; afterwards
/// only matching first/final reports survive. All records/partial lines are <=512B.
#[derive(Debug, Default)]
pub(crate) struct StopDiagnostics {
    partial: Vec<u8>,
    discarding: bool,
    expected_pid: Option<u32>,
    provisional: Vec<String>,
    first: Option<String>,
    final_report: Option<String>,
}
impl StopDiagnostics {
    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        for byte in bytes {
            if *byte == b'\n' {
                if !self.discarding && report_identity(&self.partial).is_some() {
                    let text = String::from_utf8_lossy(&self.partial).into_owned();
                    if self.expected_pid.is_some() {
                        self.retain_matching(text);
                    } else {
                        // Unverified startup text cannot establish its own supervisor identity.
                        if self.provisional.len() == 4 {
                            self.provisional.remove(0);
                        }
                        self.provisional.push(text);
                    }
                }
                self.partial.clear();
                self.discarding = false;
            } else if !self.discarding {
                if self.partial.len() == STOP_LINE_MAX {
                    self.partial.clear();
                    self.discarding = true;
                } else {
                    self.partial.push(*byte);
                }
            }
        }
    }
    pub(crate) fn bind_verified_pid(&mut self, pid: u32) {
        if pid == 0 || self.expected_pid.is_some() {
            return;
        }
        self.expected_pid = Some(pid);
        for text in std::mem::take(&mut self.provisional) {
            self.retain_matching(text);
        }
    }
    fn retain_matching(&mut self, text: String) {
        let Some((pid, phase)) = report_identity(text.as_bytes()) else {
            return;
        };
        if Some(pid) != self.expected_pid {
            return;
        }
        if self.first.is_none() {
            self.first = Some(text.clone());
        }
        if phase == "final" && self.final_report.is_none() {
            self.final_report = Some(text);
        }
    }
    pub(crate) fn append_unverified(&self, output: &mut String) {
        if let Some(first) = &self.first {
            output.push_str("unverified_caps_stop_first=");
            output.push_str(first);
            output.push('\n');
        }
        if let Some(final_report) = &self.final_report {
            output.push_str("unverified_caps_stop_final=");
            output.push_str(final_report);
            output.push('\n');
        }
    }
}
fn report_identity(line: &[u8]) -> Option<(u32, &'static str)> {
    let body = line.strip_prefix(STOP_PREFIX.as_bytes())?;
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let object = value.as_object()?;
    const KEYS: [&str; 11] = [
        "pid",
        "phase",
        "first",
        "host_age_ms",
        "queued",
        "io_errno",
        "child_code",
        "child_signal",
        "oom",
        "oom_kill",
        "pids_max",
    ];
    if object.len() != KEYS.len() || KEYS.iter().any(|key| !object.contains_key(*key)) {
        return None;
    }
    let pid = value["pid"].as_u64()?;
    if pid == 0
        || pid > u64::from(u32::MAX)
        || value["queued"].as_u64()? > FORWARD_MAX as u64
        || value["host_age_ms"].as_u64().is_none()
    {
        return None;
    }
    if ![
        "host_eof",
        "host_read_error",
        "host_lease_expired",
        "sandbox_input_closed",
        "sandbox_input_error",
        "child_exit",
        "child_signal",
    ]
    .contains(&value["first"].as_str()?)
    {
        return None;
    }
    for key in ["io_errno", "child_code", "child_signal"] {
        if !value[key].is_null()
            && value[key]
                .as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .is_none()
        {
            return None;
        }
    }
    for key in ["oom", "oom_kill", "pids_max"] {
        if !value[key].is_null() && value[key].as_u64().is_none() {
            return None;
        }
    }
    match value["phase"].as_str()? {
        "first" => Some((pid as u32, "first")),
        "final" => Some((pid as u32, "final")),
        _ => None,
    }
}

/// The scope holds a bound on memory and tasks the instance's views can have:
/// each of `memory.max` and `pids.max` is that limit of the profile's scope at
/// some number of views, and swap is off. Not the limits of one view, though an
/// instance launches with one: the host may raise the limits for a view created
/// right after launch before this check reads them, and writes the two files
/// one at a time (decision `web/bootstrap-checks-limits-a-view-count-can-hold`).
fn verify_scope_limits(
    scope_profile: ScopeProfile,
    mut read_limit: impl FnMut(&str) -> std::io::Result<String>,
) -> Result<(), WebError> {
    for name in ["memory.max", "memory.swap.max", "pids.max"] {
        let value = read_limit(name)?;
        let value = value.trim();
        let holds = match name {
            "memory.max" => value
                .parse()
                .is_ok_and(|value| scope_profile.holds_memory_max(value)),
            "pids.max" => value
                .parse()
                .is_ok_and(|value| scope_profile.holds_pids_max(value)),
            _ => value == "0",
        };
        if !holds {
            return Err(WebError::IsolationUnavailable(format!(
                "browser aggregate resource limit not enforced: {name}"
            )));
        }
    }
    Ok(())
}

/// The start notice descriptor a systemd launch passes as the bootstrap's
/// fourth argument (`--systemd-scope=<fd>`); `None` for a contained launch,
/// whose fourth argument is the sandbox command.
fn systemd_start_notice(
    argument: Option<&std::ffi::OsStr>,
) -> Result<Option<std::os::fd::RawFd>, WebError> {
    let Some(fd) = argument
        .and_then(|argument| argument.to_str())
        .and_then(|argument| argument.strip_prefix(crate::sandbox::SYSTEMD_SCOPE_ARG))
    else {
        return Ok(None);
    };
    match fd.parse() {
        Ok(fd) if fd > 2 => Ok(Some(fd)),
        _ => Err(WebError::IsolationUnavailable(
            "invalid systemd scope start notice".into(),
        )),
    }
}

/// Closes the inherited start notice `fd` of a systemd launch.
#[allow(
    unsafe_code,
    reason = "closes a descriptor inherited by number, which no owned handle in this process holds"
)]
fn close_start_notice(fd: std::os::fd::RawFd) {
    // SAFETY: the launcher handed this descriptor over only for this close;
    // nothing in this process opened, borrowed or owns it, so no handle is left
    // pointing at a closed or reused number.
    unsafe { rustix::io::close(fd) };
}

pub(crate) fn bootstrap() -> Result<(), WebError> {
    let arguments: Vec<_> = std::env::args_os().collect();
    // `systemd-run` executed this bootstrap after starting the scope: closing
    // the notice first tells the launcher the scope exists
    // (`sandbox::SystemdStart`).
    let systemd_notice = systemd_start_notice(arguments.get(4).map(|arg| arg.as_os_str()))?;
    if let Some(fd) = systemd_notice {
        close_start_notice(fd);
    }
    let unit = arguments
        .get(2)
        .and_then(|value| value.to_str())
        .ok_or_else(|| WebError::IsolationUnavailable("resource scope identity missing".into()))?;
    if !unit.starts_with("wlr-web-")
        || !unit.ends_with(".scope")
        || !unit
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(&byte))
    {
        return Err(WebError::IsolationUnavailable(
            "invalid owned scope identity".into(),
        ));
    }
    let scope_profile = arguments
        .get(3)
        .and_then(|value| value.to_str())
        .and_then(ScopeProfile::from_bootstrap_arg)
        .ok_or_else(|| WebError::IsolationUnavailable("invalid browser scope profile".into()))?;
    let cgroups = std::fs::read_to_string("/proc/self/cgroup")?;
    let path = cgroups
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .ok_or_else(|| WebError::IsolationUnavailable("unified cgroup v2 unavailable".into()))?;
    let path = Path::new(path);
    if path.file_name().and_then(|value| value.to_str()) != Some(unit)
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(WebError::IsolationUnavailable(
            "helper was not placed in its owned resource scope before execution".into(),
        ));
    }
    let root =
        Path::new("/sys/fs/cgroup")
            .join(path.strip_prefix("/").map_err(|_| {
                WebError::IsolationUnavailable("invalid kernel cgroup path".into())
            })?);
    verify_scope_limits(scope_profile, |name| {
        std::fs::read_to_string(root.join(name))
    })?;
    let systemd = systemd_notice.is_some();
    let executable_index = if systemd { 5 } else { 4 };
    let executable = arguments
        .get(executable_index)
        .ok_or_else(|| WebError::IsolationUnavailable("sandbox command missing".into()))?;
    crate::cef_tools::verify_bootstrap_sandbox(Path::new(executable))?;
    let sigterm = systemd.then(scope_sigterm::Blocked::install).transpose()?;
    // The ready header is written only after reading actual kernel limits. No CEF
    // library, browser code or project asset is loaded in this trusted bootstrap.
    let ready = Header {
        kind: crate::cef_ipc::Kind::ScopeReady,
        generation: 1,
        sequence: u64::from(std::process::id()),
        nanos: 0,
        width: 0,
        height: 0,
        payload: 0,
    }
    .encode();
    {
        let mut output = std::io::stdout().lock();
        output.write_all(&ready)?;
        output.flush()?; // exec never drops/flushed Rust's line-buffered stdout.
    }
    let mut command = Command::new(executable);
    command
        .args(&arguments[executable_index + 1..])
        .env_clear()
        .stdin(Stdio::piped());
    if let Some(sigterm) = &sigterm {
        sigterm.restore_in_child(&mut command);
    }
    let child = command.spawn();
    if let Some(sigterm) = sigterm {
        sigterm.unblock()?;
    }
    let mut child = child?;
    let sink = child
        .stdin
        .take()
        .ok_or(WebError::Limit("bootstrap command pipe missing"))?;
    // Read directly from the pipe so stdin buffering cannot read beyond the queue's free space.
    let mut source = File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    for fd in [&source as &dyn AsFd, &sink] {
        let flags = rustix::fs::fcntl_getfl(fd).map_err(std::io::Error::from)?;
        rustix::fs::fcntl_setfl(fd, flags | rustix::fs::OFlags::NONBLOCK)
            .map_err(std::io::Error::from)?;
    }
    let code = supervise(
        &mut child,
        &mut source,
        sink,
        || {
            let memory = std::fs::read_to_string(root.join("memory.events")).ok();
            let pids = std::fs::read_to_string(root.join("pids.events")).ok();
            ResourceCounts::from_text(memory.as_deref(), pids.as_deref())
        },
        supervisor::Reports::new(),
        independent_report_pipe(),
        systemd,
    )?;
    if code == 0 {
        return Ok(());
    }
    // The typed Final above is the only terminal status record; the
    // bounded first/final diagnostic JSON already contains status/caps.
    // No blocking terminal stdout/stderr write can delay wrapper retirement.
    std::process::exit(code)
}

/// Forwards the host's commands to the sandbox `child` until it ends, reports
/// its Final and returns the wrapper's exit code.
///
/// `scope_ends_with_wrapper`: systemd removes the scope with its last process,
/// this wrapper, and the host can no longer read its resource counters. The
/// wrapper then stays until the host has settled the Final.
fn supervise(
    child: &mut std::process::Child,
    source: &mut File,
    sink: impl Write + AsFd,
    read_counts: impl Fn() -> ResourceCounts,
    outcomes: supervisor::Reports,
    mut report_pipe: Option<File>,
    scope_ends_with_wrapper: bool,
) -> Result<i32, WebError> {
    let mut sink = Some(sink);
    let ended = rustix::process::pidfd_open(
        rustix::process::Pid::from_child(child),
        rustix::process::PidfdFlags::empty(),
    )
    .map_err(std::io::Error::from)?;
    let mut forwarding = Forwarding::new(Instant::now());
    loop {
        if let Some(status) = child.try_wait()? {
            forwarding.child_exit(status, Instant::now(), &mut |first| {
                emit_stop(
                    &mut report_pipe,
                    &stop_line(first, "first", None, ResourceCounts::default()),
                );
            });
            let counts = read_counts();
            if let Some(first) = forwarding.first {
                outcomes.final_child(first.cause, status, counts, &mut report_pipe);
                emit_stop(
                    &mut report_pipe,
                    &stop_line(first, "final", Some(status), counts),
                );
            }
            report_pipe.take(); // No diagnostic endpoint outlives final child observation.
            if scope_ends_with_wrapper {
                await_host_close(source, LEAVING_LIMIT);
            }
            if status.success() {
                return Ok(0);
            }
            return Ok(wrapper_exit_code(
                status,
                forwarding.first.map(|first| first.cause),
                counts,
            ));
        }
        if forwarding.step(source, &mut sink, Instant::now, &mut |first| {
            emit_stop(
                &mut report_pipe,
                &stop_line(first, "first", None, ResourceCounts::default()),
            );
        }) {
            let _ = child.kill();
            child.wait()?; // try_wait returns this status on the next iteration.
        } else {
            await_work(&ended, source, sink.as_ref(), forwarding.awaited())?;
        }
    }
}

/// Sleeps until the sandbox `ended` or something `awaited` came. It may return early.
fn await_work(
    ended: &OwnedFd,
    source: &File,
    sink: Option<&impl AsFd>,
    awaited: Awaited,
) -> Result<(), WebError> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let mut watched = Vec::with_capacity(3);
    watched.push(PollFd::new(ended, PollFlags::IN));
    if awaited.commands {
        watched.push(PollFd::new(source, PollFlags::IN));
    }
    if awaited.room
        && let Some(sink) = sink
    {
        watched.push(PollFd::new(sink, PollFlags::OUT));
    }
    let timeout = awaited
        .deadline
        .map(|deadline| Timespec::try_from(deadline.saturating_duration_since(Instant::now())))
        .transpose()
        .map_err(|_| WebError::Limit("supervisor deadline"))?;
    match poll(&mut watched, timeout.as_ref()) {
        Ok(_) | Err(rustix::io::Errno::INTR) => Ok(()),
        Err(error) => Err(std::io::Error::from(error).into()),
    }
}

/// Waits until the host closed its end of the command channel `source`, which
/// it does once it has settled the Final, or `budget` passed. Commands still
/// queued there are nobody's any more and are not read.
fn await_host_close(source: &File, budget: Duration) {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let deadline = Instant::now() + budget;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Ok(timeout) = Timespec::try_from(remaining) else {
            return;
        };
        // A hang-up is reported without being asked for.
        match poll(
            &mut [PollFd::new(source, PollFlags::empty())],
            Some(&timeout),
        ) {
            Err(rustix::io::Errno::INTR) if !remaining.is_zero() => {}
            _ => return,
        }
    }
}

#[allow(
    unsafe_code,
    reason = "libc signal mask and handler for the dedicated bootstrap"
)]
mod scope_sigterm {
    use std::ffi::{c_int, c_ulong};
    use std::io;
    use std::marker::PhantomData;
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use std::ptr;

    use rustix::process::Signal;

    // Linux libc sigset_t storage. Only libc accesses the bits.
    #[derive(Clone, Copy, Default)]
    #[repr(C)]
    struct SigSet([c_ulong; 128 / size_of::<c_ulong>()]);

    const MASK_OPS: (c_int, c_int, c_int) = if cfg!(any(
        target_arch = "mips",
        target_arch = "mips32r6",
        target_arch = "mips64",
        target_arch = "mips64r6"
    )) {
        (1, 2, 3)
    } else {
        (0, 1, 2)
    };
    const SIG_BLOCK: c_int = MASK_OPS.0;
    const SIG_UNBLOCK: c_int = MASK_OPS.1;
    const SIG_SETMASK: c_int = MASK_OPS.2;
    const SIG_DFL: usize = 0;
    const SIG_ERR: usize = usize::MAX;

    unsafe extern "C" {
        fn sigemptyset(set: *mut SigSet) -> c_int;
        fn sigaddset(set: *mut SigSet, sig: c_int) -> c_int;
        fn sigdelset(set: *mut SigSet, sig: c_int) -> c_int;
        fn pthread_sigmask(how: c_int, set: *const SigSet, old: *mut SigSet) -> c_int;
        fn signal(sig: c_int, handler: usize) -> usize;
    }
    extern "C" fn handle_sigterm(_: c_int) {}

    fn set_mask(how: c_int, set: &SigSet, old: Option<&mut SigSet>) -> io::Result<()> {
        // SAFETY: Sets are initialized libc storage. The old mask destination may be null.
        let result =
            unsafe { pthread_sigmask(how, set, old.map_or(ptr::null_mut(), ptr::from_mut)) };
        match result {
            0 => Ok(()),
            errno => Err(io::Error::from_raw_os_error(errno)),
        }
    }

    pub(super) struct Blocked {
        previous: SigSet,
        term: SigSet,
        restore_on_drop: bool,
        _same_thread: PhantomData<*mut ()>,
    }

    impl Blocked {
        pub(super) fn install() -> io::Result<Self> {
            let mut term = SigSet::default();
            // SAFETY: The set is writable and SIGTERM is a valid signal number.
            if unsafe {
                sigemptyset(&mut term) != 0 || sigaddset(&mut term, Signal::TERM.as_raw()) != 0
            } {
                return Err(io::Error::last_os_error());
            }
            let mut previous = SigSet::default();
            set_mask(SIG_BLOCK, &term, Some(&mut previous))?;
            let blocked = Self {
                previous,
                term,
                restore_on_drop: true,
                _same_thread: PhantomData,
            };

            // SAFETY: SIGTERM is blocked on the bootstrap thread and the C handler does no work.
            let previous_handler =
                unsafe { signal(Signal::TERM.as_raw(), handle_sigterm as *const () as usize) };
            if previous_handler == SIG_ERR {
                return Err(io::Error::last_os_error());
            }
            Ok(blocked)
        }

        pub(super) fn restore_in_child(&self, command: &mut Command) {
            let previous = self.previous;
            // SAFETY: The callback uses only async-signal-safe libc calls and errno conversion.
            // SIGTERM is valid and blocked until its disposition is reset and the copied mask applied.
            unsafe {
                command.pre_exec(move || {
                    let term = Signal::TERM.as_raw();
                    let mut mask = previous;
                    if signal(term, SIG_DFL) == SIG_ERR || sigdelset(&mut mask, term) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    set_mask(SIG_SETMASK, &mask, None)
                })
            };
        }

        pub(super) fn unblock(mut self) -> io::Result<()> {
            // The wrapper survives SIGTERM to reap the sandbox and send Final.
            set_mask(SIG_UNBLOCK, &self.term, None)?;
            self.restore_on_drop = false;
            Ok(())
        }
    }

    impl Drop for Blocked {
        fn drop(&mut self) {
            if self.restore_on_drop {
                let _ = set_mask(SIG_SETMASK, &self.previous, None);
            }
        }
    }
}

#[cfg(test)]
mod classification_tests {
    use super::*;
    use crate::cef_scope_limits::ViewCount;

    /// A systemd launch names its start notice, a descriptor beyond stdio; a
    /// contained launch's fourth argument is the sandbox command.
    #[test]
    fn bootstrap_reads_the_systemd_start_notice() {
        use std::ffi::OsStr;
        assert_eq!(
            systemd_start_notice(Some(OsStr::new("--systemd-scope=7"))).unwrap(),
            Some(7)
        );
        assert_eq!(
            systemd_start_notice(Some(OsStr::new("/usr/bin/bwrap"))).unwrap(),
            None
        );
        assert_eq!(systemd_start_notice(None).unwrap(), None);
        for invalid in ["--systemd-scope=", "--systemd-scope=2", "--systemd-scope=x"] {
            let error = systemd_start_notice(Some(OsStr::new(invalid)))
                .expect_err("not a start notice descriptor");
            assert!(
                matches!(&error, WebError::IsolationUnavailable(reason) if reason.contains("start notice")),
                "{invalid}: {error:?}"
            );
        }
    }

    #[test]
    fn scope_counts_distinguish_memory_exhaustion_from_recovery_denial() {
        for (memory, pids, exhausted, tasks, clean) in [
            ("oom 1\noom_kill 2\n", "max 0\n", true, false, false),
            (
                "oom 1\noom_kill 0\noom_group_kill 1\n",
                "max 0\n",
                true,
                false,
                false,
            ),
            ("oom 0\noom_kill 1\n", "max 0\n", false, false, false),
            ("oom 1\noom_kill 0\n", "max 0\n", false, false, false),
            ("oom 0\noom_kill 0\n", "max 5\n", false, true, false),
            ("oom 0\noom_kill 0\n", "max 0\n", false, false, true),
            ("oom 0\n", "max 0\n", false, false, false),
            ("oom 0\noom_kill 0\n", "", false, false, false),
        ] {
            let counts = ResourceCounts::from_text(Some(memory), Some(pids));
            assert_eq!(counts.memory_exhausted(), exhausted, "{memory:?}");
            assert_eq!(counts.task_limit_reached(), tasks, "{pids:?}");
            assert_eq!(counts.within_limits(), clean, "{counts:?}");
        }
    }

    #[test]
    fn group_kill_count_saturates_when_combined_with_individual_kills() {
        let memory = format!("oom 1\noom_kill {}\noom_group_kill 2\n", u64::MAX);
        let counts = ResourceCounts::from_text(Some(&memory), None);
        assert_eq!(counts.oom_kill, Some(u64::MAX));
        assert!(counts.memory_exhausted());
    }

    #[test]
    #[allow(unsafe_code, reason = "raise SIGTERM on the probe thread")]
    fn scope_sigterm_handler_survives_and_resets_on_exec() {
        use rustix::process::Signal;
        use std::ffi::c_int;
        use std::os::unix::process::ExitStatusExt;

        unsafe extern "C" {
            fn raise(sig: c_int) -> c_int;
        }
        fn has_sigterm(status: &str, field: &str) -> bool {
            let mask = status
                .lines()
                .find_map(|line| line.strip_prefix(field))
                .unwrap();
            let mask = u64::from_str_radix(mask.trim(), 16).unwrap();
            mask & (1 << (Signal::TERM.as_raw() - 1)) != 0
        }

        const PROBE: &str = "WLR_TEST_SCOPE_SIGTERM";
        if std::env::var_os(PROBE).is_some() {
            let thread_status = || std::fs::read_to_string("/proc/thread-self/status").unwrap();
            assert!(!has_sigterm(&thread_status(), "SigBlk:"));
            let blocked = scope_sigterm::Blocked::install().unwrap();
            // SAFETY: SIGTERM is valid and this isolated probe installed its handler.
            assert_eq!(unsafe { raise(Signal::TERM.as_raw()) }, 0);
            assert!(has_sigterm(&thread_status(), "SigPnd:"));

            let mut command = Command::new("/usr/bin/sh");
            command
                .args(["-c", "while IFS= read -r line; do case $line in SigBlk:*) printf '%s\\n' \"$line\";; esac; done < /proc/self/status; kill -TERM $$"])
                .stdout(Stdio::piped());
            blocked.restore_in_child(&mut command);
            let child = command.spawn().unwrap();
            assert!(has_sigterm(&thread_status(), "SigPnd:"));
            blocked.unblock().unwrap();
            assert!(!has_sigterm(&thread_status(), "SigPnd:"));
            assert!(!has_sigterm(&thread_status(), "SigBlk:"));

            let child = child.wait_with_output().unwrap();
            assert!(!has_sigterm(
                std::str::from_utf8(&child.stdout).unwrap(),
                "SigBlk:"
            ));
            assert_eq!(child.status.signal(), Some(Signal::TERM.as_raw()));
            println!("{PROBE}");
            return;
        }

        const TEST: &str =
            "cef_caps::classification_tests::scope_sigterm_handler_survives_and_resets_on_exec";
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(PROBE, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains(PROBE));
    }

    fn child_sigterm_probe(test: &str, check: impl FnOnce()) {
        const PROBE: &str = "WLR_TEST_CEF_CHILD_SIGTERM";
        if std::env::var_os(PROBE).as_deref() == Some(std::ffi::OsStr::new(test)) {
            check();
            println!("{PROBE}");
            return;
        }

        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("cef_caps::classification_tests::{test}"),
                "--nocapture",
            ])
            .env(PROBE, test)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains(PROBE));
    }

    #[test]
    #[allow(
        unsafe_code,
        reason = "raise SIGTERM between fork and exec in the probe"
    )]
    fn child_sigterm_has_default_disposition_before_exec() {
        use rustix::process::Signal;
        use std::ffi::c_int;
        use std::os::unix::process::{CommandExt, ExitStatusExt};

        unsafe extern "C" {
            fn raise(sig: c_int) -> c_int;
        }

        child_sigterm_probe("child_sigterm_has_default_disposition_before_exec", || {
            scope_sigterm::Blocked::install()
                .unwrap()
                .unblock()
                .unwrap();
            let blocked = scope_sigterm::Blocked::install().unwrap();
            let mut command = Command::new("/usr/bin/true");
            blocked.restore_in_child(&mut command);
            // SAFETY: The child callback only raises a valid signal and reads errno on failure.
            unsafe {
                command.pre_exec(|| {
                    if raise(Signal::TERM.as_raw()) == 0 {
                        Ok(())
                    } else {
                        Err(std::io::Error::last_os_error())
                    }
                });
            }
            let status = command.status().unwrap();
            assert_eq!(status.signal(), Some(Signal::TERM.as_raw()), "{status}");
        });
    }

    #[test]
    fn child_sigterm_is_unblocked_after_exec_with_inherited_block() {
        use rustix::process::Signal;

        child_sigterm_probe(
            "child_sigterm_is_unblocked_after_exec_with_inherited_block",
            || {
                // Keep SIGTERM blocked when the wrapper saves its previous mask.
                let _inherited_mask = scope_sigterm::Blocked::install().unwrap();
                let blocked = scope_sigterm::Blocked::install().unwrap();
                let mut command = Command::new("/usr/bin/cat");
                command.arg("/proc/self/status");
                blocked.restore_in_child(&mut command);

                let output = command.output().unwrap();
                assert!(output.status.success(), "{output:?}");
                let status = std::str::from_utf8(&output.stdout).unwrap();
                let mask = status
                    .lines()
                    .find_map(|line| line.strip_prefix("SigBlk:"))
                    .unwrap();
                let mask = u64::from_str_radix(mask.trim(), 16).unwrap();
                assert_eq!(mask & (1 << (Signal::TERM.as_raw() - 1)), 0);
            },
        );
    }

    #[test]
    fn scope_limit_check_rejects_limits_no_view_count_holds() {
        const PAGE: u64 = 4096;
        let refused = |result: Result<(), WebError>, name: &str| {
            matches!(result, Err(WebError::IsolationUnavailable(ref reason))
                if *reason == format!("browser aggregate resource limit not enforced: {name}"))
        };
        for scope_profile in [
            ScopeProfile::SoftwareComposited,
            ScopeProfile::GpuComposited,
        ] {
            let (one, two, max) = (
                scope_profile.limits(ViewCount::ONE),
                scope_profile.limits(ViewCount::new(2).unwrap()),
                scope_profile.limits(ViewCount::MAX),
            );
            let pids = format!("{}\n", one.pids_max);
            for memory_max in [
                "max\n".to_owned(),
                format!("{}\n", (one.memory_max + two.memory_max) / 2),
                format!("{}\n", max.memory_max + PAGE),
                "\n".to_owned(),
            ] {
                let result = check_limits(scope_profile, &memory_max, "0\n", &pids);
                assert!(
                    refused(result, "memory.max"),
                    "{scope_profile:?}: {memory_max}"
                );
            }
            let memory = format!("{}\n", one.memory_max);
            for pids_max in [
                "max\n".to_owned(),
                format!("{}\n", one.pids_max + 1),
                format!("{}\n", max.pids_max + 64),
            ] {
                let result = check_limits(scope_profile, &memory, "0\n", &pids_max);
                assert!(refused(result, "pids.max"), "{scope_profile:?}: {pids_max}");
            }
            for swap_max in ["max\n", "1\n"] {
                let result = check_limits(scope_profile, &memory, swap_max, &pids);
                assert!(
                    refused(result, "memory.swap.max"),
                    "{scope_profile:?}: {swap_max}"
                );
            }
        }
    }

    /// `verify_scope_limits` over a scope holding `memory_max`, `pids_max` and no swap.
    fn check_limits(
        scope_profile: ScopeProfile,
        memory_max: &str,
        swap_max: &str,
        pids_max: &str,
    ) -> Result<(), WebError> {
        verify_scope_limits(scope_profile, |name| {
            Ok(match name {
                "memory.max" => memory_max,
                "memory.swap.max" => swap_max,
                "pids.max" => pids_max,
                _ => panic!("unexpected limit {name}"),
            }
            .to_owned())
        })
    }

    /// The host raises the limits for a view created right after launch, so the
    /// check may read them raised, or raised in one file only.
    #[test]
    fn scope_limit_check_accepts_limits_raised_before_it() {
        for scope_profile in [
            ScopeProfile::SoftwareComposited,
            ScopeProfile::GpuComposited,
        ] {
            let (one, two, max) = (
                scope_profile.limits(ViewCount::ONE),
                scope_profile.limits(ViewCount::new(2).unwrap()),
                scope_profile.limits(ViewCount::MAX),
            );
            for (memory_max, pids_max) in [
                (one.memory_max, one.pids_max),
                (two.memory_max, one.pids_max),
                (two.memory_max, two.pids_max),
                (max.memory_max, max.pids_max),
            ] {
                let result = check_limits(
                    scope_profile,
                    &format!("{memory_max}\n"),
                    "0\n",
                    &format!("{pids_max}\n"),
                );
                assert!(
                    result.is_ok(),
                    "{scope_profile:?} {memory_max}/{pids_max}: {result:?}"
                );
            }
        }
    }

    #[test]
    fn wrapper_preserves_only_clean_recoverable_exit_statuses() {
        use std::os::unix::process::ExitStatusExt;

        let counts = ResourceCounts::from_text(Some("oom 0\noom_kill 0\n"), Some("max 0\n"));
        let code = i32::from(crate::cef_gpu_frames::FAILURE_EXIT_CODE);
        let status = ExitStatus::from_raw(code << 8);
        assert_eq!(
            wrapper_exit_code(status, Some(StopCause::ChildExit), counts),
            code
        );
        assert_eq!(
            wrapper_exit_code(status, Some(StopCause::HostReadError), counts),
            78
        );
        let killed = ExitStatus::from_raw(9);
        assert_eq!(
            wrapper_exit_code(killed, Some(StopCause::ChildSignal), counts),
            137
        );
        assert_eq!(
            wrapper_exit_code(
                killed,
                Some(StopCause::ChildSignal),
                ResourceCounts::default()
            ),
            78
        );
    }
}

#[cfg(test)]
#[path = "cef_caps_observability_tests.rs"]
mod observability_tests;
