//! Private supervisor facts on the existing fixed-size status channel.
//! A Final permits retirement entry only; the recovery worker still owns tree cleanup.
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::fd::{AsFd, AsRawFd};
use std::time::{Duration, Instant};

use super::{CLOSE_GRACE, ResourceCounts, StopCause};
use crate::WebError;
use crate::cef_ipc::{HEADER_BYTES, Header};

pub(crate) const DELIVERY: Duration = Duration::from_millis(200);
// After reaping, allow the host to drain a full status pipe within its delivery grace.
const FINAL_WRITE_BUDGET: Duration = Duration::from_millis(150);
const GRACE_NS: u64 = 2_000_000_000;
const DELIVERY_NS: u64 = 200_000_000;
const VERSION: u64 = 2;
const MASK: u64 = (1 << 62) - 1;
const COUNT_MASK: u64 = (1 << 14) - 1;

// Each 14-bit field uses zero for unknown and stores known counts plus one.
fn count_bits(count: Option<u64>) -> u64 {
    count.map_or(0, |value| value.min(COUNT_MASK - 1) + 1)
}

fn decode_count(bits: u64) -> Option<u64> {
    (bits & COUNT_MASK).checked_sub(1)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Closing,
    Final {
        signal: bool,
        status: u8,
        counts: ResourceCounts,
    },
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Record {
    pid: u32,
    cause: StopCause,
    deadline: u64,
    phase: Phase,
}

fn invalid() -> WebError {
    WebError::Limit("invalid supervisor outcome")
}
fn cause_bits(cause: StopCause) -> u64 {
    match cause {
        StopCause::HostEof => 1,
        StopCause::HostReadError => 2,
        StopCause::HostLeaseExpired => 3,
        StopCause::SandboxInputClosed => 5,
        StopCause::SandboxInputError => 6,
        StopCause::ChildExit => 7,
        StopCause::ChildSignal => 8,
    }
}
fn decode_cause(bits: u64) -> Result<StopCause, WebError> {
    match bits {
        1 => Ok(StopCause::HostEof),
        2 => Ok(StopCause::HostReadError),
        3 => Ok(StopCause::HostLeaseExpired),
        5 => Ok(StopCause::SandboxInputClosed),
        6 => Ok(StopCause::SandboxInputError),
        7 => Ok(StopCause::ChildExit),
        8 => Ok(StopCause::ChildSignal),
        _ => Err(invalid()),
    }
}
impl Record {
    fn header(self) -> Header {
        let phase = match self.phase {
            Phase::Closing => 1 << 4,
            Phase::Final {
                signal,
                status,
                counts,
            } => {
                (2 << 4)
                    | ((if signal { 2 } else { 1 }) << 10)
                    | (u64::from(status) << 12)
                    | (count_bits(counts.oom) << 20)
                    | (count_bits(counts.oom_kill) << 34)
                    | (count_bits(counts.pids_max) << 48)
            }
        };
        Header {
            kind: crate::cef_ipc::Kind::Supervisor,
            generation: u64::from(self.pid),
            sequence: VERSION | phase | (cause_bits(self.cause) << 6),
            nanos: self.deadline,
            width: 0,
            height: 0,
            payload: 0,
        }
    }
    fn decode(header: Header) -> Result<Self, WebError> {
        let bits = header.sequence;
        let pid = u32::try_from(header.generation).map_err(|_| invalid())?;
        if header.kind != crate::cef_ipc::Kind::Supervisor
            || pid == 0
            || bits & !MASK != 0
            || bits & 15 != VERSION
            || header.width != 0
            || header.height != 0
            || header.payload != 0
        {
            return Err(invalid());
        }
        let cause = decode_cause((bits >> 6) & 15)?;
        let child_cause = matches!(cause, StopCause::ChildExit | StopCause::ChildSignal);
        if (header.nanos == 0) != child_cause {
            return Err(invalid());
        }
        let phase = match (bits >> 4) & 3 {
            1 if bits >> 10 == 0 && !child_cause => Phase::Closing,
            2 => {
                let exit_kind = (bits >> 10) & 3;
                let status = ((bits >> 12) & 255) as u8;
                if !matches!(exit_kind, 1 | 2)
                    || (exit_kind == 2 && !(1..=64).contains(&status))
                    || (cause == StopCause::ChildExit && exit_kind != 1)
                    || (cause == StopCause::ChildSignal && exit_kind != 2)
                {
                    return Err(invalid());
                }
                Phase::Final {
                    signal: exit_kind == 2,
                    status,
                    counts: ResourceCounts {
                        oom: decode_count(bits >> 20),
                        oom_kill: decode_count(bits >> 34),
                        pids_max: decode_count(bits >> 48),
                    },
                }
            }
            _ => return Err(invalid()),
        };
        Ok(Self {
            pid,
            cause,
            deadline: header.nanos,
            phase,
        })
    }
    fn validate_time(self, now: u64) -> Result<(), WebError> {
        if self.deadline != 0 {
            self.deadline.checked_add(DELIVERY_NS).ok_or_else(invalid)?;
            let future = now.checked_add(GRACE_NS).ok_or_else(invalid)?;
            // Expired terminal facts remain facts after a paused host resumes.
            // They grant no renewed execution grace. Waiting is bounded separately.
            if self.deadline > future {
                return Err(invalid());
            }
        }
        Ok(())
    }
    fn recovery(self) -> Option<crate::CefRecoveryReason> {
        let Phase::Final { signal, status, .. } = self.phase else {
            return None;
        };
        match self.cause {
            StopCause::HostLeaseExpired => Some(crate::CefRecoveryReason::TransportDisconnected),
            StopCause::ChildExit if self.exited_cleanly() => {
                Some(crate::CefRecoveryReason::TransportDisconnected)
            }
            StopCause::ChildExit if !signal && status == 137 => {
                Some(crate::CefRecoveryReason::ProcessExited)
            }
            StopCause::ChildSignal if signal && status == 9 => {
                Some(crate::CefRecoveryReason::ProcessExited)
            }
            _ => self
                .crashed()
                .then_some(crate::CefRecoveryReason::ProcessExited),
        }
    }

    /// The browser ended itself: a fault, or Chromium's own fatal check, which
    /// traps. bwrap reports the signal as 128 + its number.
    fn crashed(self) -> bool {
        let Phase::Final { signal, status, .. } = self.phase else {
            return false;
        };
        match self.cause {
            StopCause::ChildExit => !signal && matches!(status, 133 | 134 | 139),
            StopCause::ChildSignal => signal && matches!(status, 5 | 6 | 11),
            _ => false,
        }
    }

    fn exited_cleanly(self) -> bool {
        self.cause == StopCause::ChildExit
            && matches!(
                self.phase,
                Phase::Final {
                    signal: false,
                    status: 0,
                    ..
                }
            )
    }

    fn frame_path_failed(self) -> bool {
        self.cause == StopCause::ChildExit
            && matches!(
                self.phase,
                Phase::Final {
                    signal: false,
                    status: crate::cef_gpu_frames::FAILURE_EXIT_CODE,
                    ..
                }
            )
    }
}

/// Reopening a FIFO through proc-fd creates an independent NONBLOCK OFD. No global
/// status/stderr flags are changed and no new endpoint is passed into the sandbox.
pub(super) fn independent_pipe(original: &impl AsFd) -> Option<File> {
    use rustix::fs::{FileType, Mode, OFlags};
    let before = rustix::fs::fstat(original).ok()?;
    if FileType::from_raw_mode(before.st_mode) != FileType::Fifo {
        return None;
    }
    let path = format!("/proc/self/fd/{}", original.as_fd().as_raw_fd());
    let fd = rustix::fs::open(
        path.as_str(),
        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let after = rustix::fs::fstat(&fd).ok()?;
    if FileType::from_raw_mode(after.st_mode) != FileType::Fifo
        || (before.st_dev, before.st_ino) != (after.st_dev, after.st_ino)
    {
        return None;
    }
    Some(File::from(fd))
}
pub(super) fn emit(pipe: Option<&File>, header: Header) -> bool {
    // Exactly one atomic <=PIPE_BUF write: WouldBlock/Interrupted/short/error mean
    // missing evidence. They must never delay sink-close, kill or child reaping.
    pipe.is_some_and(|fd| rustix::io::write(fd, &header.encode()) == Ok(HEADER_BYTES))
}

fn write_final(pipe: Option<&File>, header: Header) -> io::Result<()> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::io::Errno;

    let pipe = pipe.ok_or(ErrorKind::NotConnected)?;
    let bytes = header.encode();
    let deadline = Instant::now() + FINAL_WRITE_BUDGET;
    loop {
        // A nonblocking write of one header fits PIPE_BUF and is atomic.
        match rustix::io::write(pipe, &bytes) {
            Ok(HEADER_BYTES) => return Ok(()),
            Ok(_) => return Err(ErrorKind::WriteZero.into()),
            Err(Errno::AGAIN | Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: remaining.subsec_nanos().into(),
        };
        match poll(&mut [PollFd::new(pipe, PollFlags::OUT)], Some(&timeout)) {
            Ok(0) => return Err(ErrorKind::TimedOut.into()),
            Ok(_) | Err(Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

pub(super) struct Reports {
    pipe: Option<File>,
    closing: Option<Record>,
}
impl Reports {
    pub(super) fn new() -> Self {
        Self {
            pipe: independent_pipe(&std::io::stdout()),
            closing: None,
        }
    }
    #[cfg(test)]
    pub(super) fn over(pipe: File) -> Self {
        Self {
            pipe: Some(pipe),
            closing: None,
        }
    }
    pub(super) fn closing(&mut self, cause: StopCause, since: Instant) {
        // Sample kernel clock first: preemption only shortens the reported grace.
        let kernel = crate::audio::monotonic_nanos();
        let remaining = (since + CLOSE_GRACE).saturating_duration_since(Instant::now());
        let Some(deadline) = u64::try_from(remaining.as_nanos())
            .ok()
            .and_then(|n| kernel.checked_add(n))
        else {
            return;
        };
        let record = Record {
            pid: std::process::id(),
            cause,
            deadline,
            phase: Phase::Closing,
        };
        self.closing = Some(record);
        emit(self.pipe.as_ref(), record.header());
    }
    pub(super) fn final_child(
        &mut self,
        cause: StopCause,
        status: std::process::ExitStatus,
        counts: ResourceCounts,
        diagnostics: &mut Option<File>,
    ) {
        use std::os::unix::process::ExitStatusExt;
        let (signal, status) = match (status.code(), status.signal()) {
            (Some(code), _) => (false, u8::try_from(code).ok()),
            (_, Some(signal)) => (true, u8::try_from(signal).ok()),
            _ => return,
        };
        let Some(status) = status else {
            return;
        };
        let deadline = if matches!(cause, StopCause::ChildExit | StopCause::ChildSignal) {
            0
        } else if let Some(record) = self.closing.filter(|r| r.cause == cause) {
            record.deadline
        } else {
            return;
        }; // No invented close deadline if its observation was unavailable.
        let record = Record {
            pid: std::process::id(),
            cause,
            deadline,
            phase: Phase::Final {
                signal,
                status,
                counts,
            },
        };
        if let Err(error) = write_final(self.pipe.as_ref(), record.header()) {
            super::emit_stop(
                diagnostics,
                &format!("\nCEF supervisor Final delivery failed: {error}\n"),
            );
        }
    }
}

/// Outcomes are bound to the owned supervisor PID.
#[derive(Debug, Default)]
pub(crate) struct Observed {
    pid: Option<u32>,
    closing: Option<Record>,
    final_record: Option<Record>,
    first_observed: Option<u64>,
}
impl Observed {
    pub(crate) fn bind(&mut self, pid: u32) {
        self.pid = Some(pid);
    }
    pub(crate) fn accept(
        &mut self,
        header: Header,
        now: u64,
        delivery_started: u64,
    ) -> Result<(), WebError> {
        let record = Record::decode(header)?;
        if self.pid != Some(record.pid) {
            return Err(invalid());
        }
        record.validate_time(now)?;
        if delivery_started > now {
            return Err(invalid());
        }
        if self.final_record.is_some() {
            return Err(invalid());
        }
        if let Some(first) = self.closing
            && (first.cause != record.cause || first.deadline != record.deadline)
        {
            return Err(invalid());
        }
        match record.phase {
            Phase::Closing => {
                // Exact duplicate is idempotent; changed deadlines/causes are errors.
                now.checked_add(DELIVERY_NS).ok_or_else(invalid)?;
                self.closing.get_or_insert(record);
                self.first_observed.get_or_insert(delivery_started);
            }
            Phase::Final { .. } => self.final_record = Some(record),
        }
        Ok(())
    }
    pub(crate) fn final_counts(&self) -> Option<ResourceCounts> {
        let Phase::Final { counts, .. } = self.final_record?.phase else {
            return None;
        };
        Some(counts)
    }
    pub(crate) fn final_reason(&self) -> Option<Option<crate::CefRecoveryReason>> {
        self.final_record.map(Record::recovery)
    }
    /// Final reports that the helper itself exited with status 0.
    pub(crate) fn exited_cleanly(&self) -> bool {
        self.final_record.is_some_and(Record::exited_cleanly)
    }
    pub(crate) fn frame_path_failed(&self) -> bool {
        self.final_record.is_some_and(Record::frame_path_failed)
    }
    pub(crate) fn crashed(&self) -> bool {
        self.final_record.is_some_and(Record::crashed)
    }
    pub(crate) fn closing(&self) -> bool {
        self.closing.is_some()
    }
    pub(crate) fn waiting(&self, now: u64) -> bool {
        self.closing.is_some_and(|r| {
            r.cause == StopCause::HostLeaseExpired
                && self
                    .first_observed
                    .and_then(|seen| r.deadline.max(seen).checked_add(DELIVERY_NS))
                    .is_some_and(|last| now <= last)
        })
    }
}

#[cfg(test)]
#[path = "cef_supervisor_tests.rs"]
mod tests;
