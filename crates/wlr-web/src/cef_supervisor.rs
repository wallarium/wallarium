//! Private supervisor facts on the existing fixed-size status channel.
//! A Final permits retirement entry only; the recovery worker still owns tree cleanup.
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::fd::{AsFd, AsRawFd};
use std::time::Instant;

use super::{LEAVING_LIMIT, ResourceCounts, StopCause};
use crate::WebError;
use crate::cef_ipc::{HEADER_BYTES, Header};

const VERSION: u64 = 3;
const MASK: u64 = (1 << 62) - 1;
const COUNT_MASK: u64 = (1 << 14) - 1;

// Each 14-bit field uses zero for unknown and stores known counts plus one.
fn count_bits(count: Option<u64>) -> u64 {
    count.map_or(0, |value| value.min(COUNT_MASK - 1) + 1)
}

fn decode_count(bits: u64) -> Option<u64> {
    (bits & COUNT_MASK).checked_sub(1)
}

/// How the browser ended, told by the supervisor once it has reaped it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Record {
    pid: u32,
    cause: StopCause,
    signal: bool,
    status: u8,
    counts: ResourceCounts,
}

fn invalid() -> WebError {
    WebError::Limit("invalid supervisor outcome")
}
fn cause_bits(cause: StopCause) -> u64 {
    match cause {
        StopCause::HostEof => 1,
        StopCause::HostReadError => 2,
        StopCause::HostLeaseExpired => 3,
        StopCause::SandboxNotEnding => 5,
        StopCause::ChildExit => 7,
        StopCause::ChildSignal => 8,
    }
}
fn decode_cause(bits: u64) -> Result<StopCause, WebError> {
    match bits {
        1 => Ok(StopCause::HostEof),
        2 => Ok(StopCause::HostReadError),
        3 => Ok(StopCause::HostLeaseExpired),
        5 => Ok(StopCause::SandboxNotEnding),
        7 => Ok(StopCause::ChildExit),
        8 => Ok(StopCause::ChildSignal),
        _ => Err(invalid()),
    }
}
impl Record {
    fn header(self) -> Header {
        Header {
            kind: crate::cef_ipc::Kind::Supervisor,
            generation: u64::from(self.pid),
            sequence: VERSION
                | (cause_bits(self.cause) << 6)
                | ((if self.signal { 2 } else { 1 }) << 10)
                | (u64::from(self.status) << 12)
                | (count_bits(self.counts.oom) << 20)
                | (count_bits(self.counts.oom_kill) << 34)
                | (count_bits(self.counts.pids_max) << 48),
            nanos: 0,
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
            || bits & 63 != VERSION
            || header.nanos != 0
            || header.width != 0
            || header.height != 0
            || header.payload != 0
        {
            return Err(invalid());
        }
        let cause = decode_cause((bits >> 6) & 15)?;
        let exit_kind = (bits >> 10) & 3;
        let status = ((bits >> 12) & 255) as u8;
        if !matches!(exit_kind, 1 | 2)
            || (exit_kind == 2 && !(1..=64).contains(&status))
            || (cause == StopCause::ChildExit && exit_kind != 1)
            || (cause == StopCause::ChildSignal && exit_kind != 2)
        {
            return Err(invalid());
        }
        Ok(Self {
            pid,
            cause,
            signal: exit_kind == 2,
            status,
            counts: ResourceCounts {
                oom: decode_count(bits >> 20),
                oom_kill: decode_count(bits >> 34),
                pids_max: decode_count(bits >> 48),
            },
        })
    }
    fn recovery(self) -> Option<crate::CefRecoveryReason> {
        match self.cause {
            StopCause::HostLeaseExpired => Some(crate::CefRecoveryReason::TransportDisconnected),
            StopCause::ChildExit if self.exited_cleanly() => {
                Some(crate::CefRecoveryReason::TransportDisconnected)
            }
            StopCause::ChildExit if self.status == 137 => {
                Some(crate::CefRecoveryReason::ProcessExited)
            }
            StopCause::ChildSignal if self.status == 9 => {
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
        match self.cause {
            StopCause::ChildExit => matches!(self.status, 133 | 134 | 139),
            StopCause::ChildSignal => matches!(self.status, 5 | 6 | 11),
            _ => false,
        }
    }

    fn exited_cleanly(self) -> bool {
        self.cause == StopCause::ChildExit && self.status == 0
    }

    fn frame_path_failed(self) -> bool {
        self.cause == StopCause::ChildExit
            && self.status == crate::cef_gpu_frames::FAILURE_EXIT_CODE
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
fn write_final(pipe: Option<&File>, header: Header) -> io::Result<()> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::io::Errno;

    let pipe = pipe.ok_or(ErrorKind::NotConnected)?;
    let bytes = header.encode();
    let deadline = Instant::now() + LEAVING_LIMIT;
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
        let timeout =
            Timespec::try_from(remaining).map_err(|_| io::Error::from(ErrorKind::TimedOut))?;
        match poll(&mut [PollFd::new(pipe, PollFlags::OUT)], Some(&timeout)) {
            Ok(0) => return Err(ErrorKind::TimedOut.into()),
            Ok(_) | Err(Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

pub(super) struct Reports {
    pipe: Option<File>,
}
impl Reports {
    pub(super) fn new() -> Self {
        Self {
            pipe: independent_pipe(&std::io::stdout()),
        }
    }
    #[cfg(test)]
    pub(super) fn over(pipe: File) -> Self {
        Self { pipe: Some(pipe) }
    }
    pub(super) fn final_child(
        &self,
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
        let record = Record {
            pid: std::process::id(),
            cause,
            signal,
            status,
            counts,
        };
        if let Err(error) = write_final(self.pipe.as_ref(), record.header()) {
            super::emit_stop(
                diagnostics,
                &format!("\nCEF supervisor Final delivery failed: {error}\n"),
            );
        }
    }
}

/// The outcome, bound to the owned supervisor PID.
#[derive(Debug, Default)]
pub(crate) struct Observed {
    pid: Option<u32>,
    final_record: Option<Record>,
}
impl Observed {
    pub(crate) fn bind(&mut self, pid: u32) {
        self.pid = Some(pid);
    }
    pub(crate) fn accept(&mut self, header: Header) -> Result<(), WebError> {
        let record = Record::decode(header)?;
        if self.pid != Some(record.pid) || self.final_record.is_some() {
            return Err(invalid());
        }
        self.final_record = Some(record);
        Ok(())
    }
    pub(crate) fn final_counts(&self) -> Option<ResourceCounts> {
        self.final_record.map(|record| record.counts)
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
}

#[cfg(test)]
#[path = "cef_supervisor_tests.rs"]
mod tests;
