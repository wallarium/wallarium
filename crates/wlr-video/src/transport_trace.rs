//! Opt-in V2 aggregates distinguish real polling sleeps from descriptor waits.
#[cfg(unix)]
use std::os::fd::OwnedFd;
use std::time::Duration;

#[cfg(unix)]
use rustix::fs::{self, FileType, Mode, OFlags};
use serde_json::json;

const RECORD_CAP: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadinessOutcome {
    Ready,
    Timeout,
    Interrupted,
}

#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub(crate) readiness_count: u64,
    pub(crate) readiness_ns: u64,
    pub(crate) readiness_ready: u64,
    pub(crate) readiness_timeouts: u64,
    pub(crate) readiness_interrupted: u64,
    pub(crate) readiness_errors: u64,
    pub(crate) readiness_empty: u64,
    pub(crate) stdout_attempts: u64,
    pub(crate) stderr_attempts: u64,
    pub(crate) stdout_bytes: u64,
    pub(crate) stderr_bytes: u64,
    pub(crate) stdout_eof_reads: u64,
    pub(crate) stderr_eof_reads: u64,
    pub(crate) pending_partial: u64,
    pub(crate) pending_zero: u64,
    pub(crate) frames: u64,
    pub(crate) eof: u64,
    pub(crate) errors: u64,
    pub(crate) sleep_count: u64,
    pub(crate) sleep_ns: u64,
    pub(crate) queue_wait_count: u64,
    pub(crate) queue_wait_ns: u64,
    pub(crate) overflow: bool,
}

fn add(target: &mut u64, value: u64, overflow: &mut bool) {
    if let Some(sum) = target.checked_add(value) {
        *target = sum;
    } else {
        *target = u64::MAX;
        *overflow = true;
    }
}

impl Counters {
    pub(crate) fn attempt(&mut self, stdout: bool) {
        add(
            if stdout {
                &mut self.stdout_attempts
            } else {
                &mut self.stderr_attempts
            },
            1,
            &mut self.overflow,
        );
    }
    pub(crate) fn read(&mut self, stdout: bool, count: usize) {
        add(
            if stdout {
                &mut self.stdout_bytes
            } else {
                &mut self.stderr_bytes
            },
            count as u64,
            &mut self.overflow,
        );
        if count == 0 {
            add(
                if stdout {
                    &mut self.stdout_eof_reads
                } else {
                    &mut self.stderr_eof_reads
                },
                1,
                &mut self.overflow,
            );
        }
    }
    pub(crate) fn outcome(
        &mut self,
        result: &Result<crate::DecodePoll, crate::VideoError>,
        progress: bool,
    ) {
        let target = match result {
            Ok(crate::DecodePoll::Pending) if progress => &mut self.pending_partial,
            Ok(crate::DecodePoll::Pending) => &mut self.pending_zero,
            Ok(
                crate::DecodePoll::Frame(_)
                | crate::DecodePoll::Yuv420Frame(_)
                | crate::DecodePoll::DmabufFrame(_),
            ) => &mut self.frames,
            Ok(crate::DecodePoll::Eof) => &mut self.eof,
            Err(_) => &mut self.errors,
        };
        add(target, 1, &mut self.overflow);
    }
    pub(crate) fn waited(&mut self, duration: Duration, queue: bool) {
        let ns = duration.as_nanos();
        self.overflow |= ns > u128::from(u64::MAX);
        let ns = ns.min(u128::from(u64::MAX)) as u64;
        if queue {
            add(&mut self.queue_wait_count, 1, &mut self.overflow);
            add(&mut self.queue_wait_ns, ns, &mut self.overflow);
        } else {
            add(&mut self.sleep_count, 1, &mut self.overflow);
            add(&mut self.sleep_ns, ns, &mut self.overflow);
        }
    }
    pub(crate) fn readiness_waited(
        &mut self,
        duration: Duration,
        empty: bool,
        outcome: Option<ReadinessOutcome>,
    ) {
        let ns = duration.as_nanos();
        self.overflow |= ns > u128::from(u64::MAX);
        add(&mut self.readiness_count, 1, &mut self.overflow);
        add(
            &mut self.readiness_ns,
            ns.min(u128::from(u64::MAX)) as u64,
            &mut self.overflow,
        );
        if empty {
            add(&mut self.readiness_empty, 1, &mut self.overflow);
        }
        let counter = match outcome {
            Some(ReadinessOutcome::Ready) => &mut self.readiness_ready,
            Some(ReadinessOutcome::Timeout) => &mut self.readiness_timeouts,
            Some(ReadinessOutcome::Interrupted) => &mut self.readiness_interrupted,
            None => &mut self.readiness_errors,
        };
        add(counter, 1, &mut self.overflow);
    }
    fn record(
        &self,
        native_pid: Option<u32>,
        reason: &'static str,
        cleanup_ok: Option<bool>,
    ) -> Option<Vec<u8>> {
        let value = json!({"schema":"worker-transport-v2","wait_policy":crate::worker::WAIT_POLICY.label(),
            "readiness_wait_count":self.readiness_count,"readiness_wait_wall_ns":self.readiness_ns,
            "readiness_ready":self.readiness_ready,"readiness_timeouts":self.readiness_timeouts,
            "readiness_interrupted":self.readiness_interrupted,"readiness_errors":self.readiness_errors,
            "readiness_empty_mask":self.readiness_empty,"helper_pid":std::process::id(),"native_pid":native_pid,
            "reason":reason,"cleanup_ok":cleanup_ok,"overflow":self.overflow,
            "stdout_read_attempts":self.stdout_attempts,"stderr_read_attempts":self.stderr_attempts,
            "stdout_positive_bytes":self.stdout_bytes,"stderr_positive_bytes":self.stderr_bytes,
            "stdout_eof_reads":self.stdout_eof_reads,"stderr_eof_reads":self.stderr_eof_reads,
            "pending_partial_progress":self.pending_partial,"pending_zero_progress":self.pending_zero,
            "frames":self.frames,"eof":self.eof,"errors":self.errors,
            "worker_sleep_count":self.sleep_count,"worker_sleep_wall_ns":self.sleep_ns,
            "queue_full_wait_count":self.queue_wait_count,"queue_full_wait_wall_ns":self.queue_wait_ns});
        let mut line = b"WLR_VIDEO_TRANSPORT_V2 ".to_vec();
        line.extend(serde_json::to_vec(&value).ok()?);
        line.push(b'\n');
        (line.len() <= RECORD_CAP).then_some(line)
    }
    /// Off Unix the record is dropped, as when stderr is not a nonblocking FIFO.
    pub(crate) fn emit(
        &self,
        native_pid: Option<u32>,
        reason: &'static str,
        cleanup_ok: Option<bool>,
    ) {
        let Some(line) = self.record(native_pid, reason, cleanup_ok) else {
            return;
        };
        #[cfg(not(unix))]
        drop(line);
        #[cfg(unix)]
        Self::write_stderr(&line);
    }

    #[cfg(unix)]
    fn write_stderr(line: &[u8]) {
        // A distinct open-file description avoids changing the helper's stderr flags.
        // NONBLOCK + FIFO + <=PIPE_BUF means a single all-or-EAGAIN write; there
        // is no retry, flush, blocking fallback, or diagnostics thread to join.
        let Ok(fd) = fs::open(
            "/proc/self/fd/2",
            OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) else {
            return;
        };
        let _ = write_once(&fd, line);
    }
}

#[cfg(unix)]
fn write_once(fd: &OwnedFd, line: &[u8]) -> bool {
    if line.len() > RECORD_CAP {
        return false;
    }
    let Ok(info) = fs::fstat(fd) else {
        return false;
    };
    let Ok(flags) = fs::fcntl_getfl(fd) else {
        return false;
    };
    if FileType::from_raw_mode(info.st_mode) != FileType::Fifo || !flags.contains(OFlags::NONBLOCK)
    {
        return false;
    }
    rustix::io::write(fd, line).is_ok_and(|count| count == line.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_wait_metrics_separate_outcomes_and_overflow() {
        let mut counters = Counters::default();
        for outcome in [
            Some(ReadinessOutcome::Ready),
            Some(ReadinessOutcome::Timeout),
            Some(ReadinessOutcome::Interrupted),
            None,
        ] {
            counters.readiness_waited(Duration::from_nanos(3), true, outcome);
        }
        assert_eq!(counters.readiness_count, 4);
        assert_eq!(counters.readiness_ns, 12);
        assert_eq!(counters.readiness_empty, 4);
        assert_eq!(counters.readiness_ready, 1);
        assert_eq!(counters.readiness_timeouts, 1);
        assert_eq!(counters.readiness_interrupted, 1);
        assert_eq!(counters.readiness_errors, 1);
        assert_eq!(counters.sleep_count, 0);
        counters.readiness_count = u64::MAX;
        counters.readiness_waited(Duration::ZERO, false, Some(ReadinessOutcome::Timeout));
        assert!(counters.overflow);
        assert_eq!(counters.readiness_count, u64::MAX);
    }

    #[test]
    fn transport_trace_overflow_is_explicit_and_record_remains_bounded() {
        let mut counters = Counters {
            stdout_attempts: u64::MAX,
            ..Counters::default()
        };
        counters.attempt(true);
        assert!(counters.overflow);
        assert_eq!(counters.stdout_attempts, u64::MAX);
        let line = counters
            .record(Some(u32::MAX), "cancelled", Some(false))
            .unwrap();
        assert!(line.len() <= RECORD_CAP);
        let body = line
            .strip_prefix(b"WLR_VIDEO_TRANSPORT_V2 ")
            .expect("transport trace prefix");
        let record: serde_json::Value = serde_json::from_slice(body).unwrap();
        assert_eq!(record["cleanup_ok"], false);
        assert_eq!(record["overflow"], true);
    }
}

/// The FIFO test reopens descriptors through `/proc/self/fd` and relies on Linux
/// pipe capacity, so it exists only on Linux.
#[cfg(all(test, target_os = "linux"))]
mod linux_fifo_tests {
    use super::*;
    use std::{
        fs as stdfs,
        sync::atomic::{AtomicU64, Ordering},
    };

    #[test]
    fn transport_trace_fifo_backpressure_drops_record_without_changing_flags() {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "wlr-trace-fifo-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        struct Remove(std::path::PathBuf);
        impl Drop for Remove {
            fn drop(&mut self) {
                let _ = stdfs::remove_file(&self.0);
            }
        }
        fs::mknodat(fs::CWD, &path, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).unwrap();
        let _remove = Remove(path.clone());
        let original = fs::open(&path, OFlags::RDWR | OFlags::CLOEXEC, Mode::empty()).unwrap();
        let original_flags = fs::fcntl_getfl(&original).unwrap();
        use std::os::fd::AsRawFd;
        let reopened = fs::open(
            format!("/proc/self/fd/{}", original.as_raw_fd()),
            OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        assert_eq!(fs::fcntl_getfl(&original).unwrap(), original_flags);
        assert!(write_once(&reopened, b"one\n"));
        let mut full = false;
        for _ in 0..256 {
            match rustix::io::write(&reopened, &[0_u8; 4096]) {
                Ok(_) => {}
                Err(rustix::io::Errno::AGAIN) => {
                    full = true;
                    break;
                }
                Err(error) => panic!("FIFO write: {error}"),
            }
        }
        assert!(
            full,
            "bounded Linux pipe capacity should reach backpressure"
        );
        assert!(!write_once(&reopened, &[0_u8; 4096]));
        assert_eq!(fs::fcntl_getfl(&original).unwrap(), original_flags);
        assert!(!write_once(&original, b"must not use blocking descriptor"));
        drop(original);
        // Keep a writer descriptor alive but remove the last reader. Reopening
        // that same FIFO must fail promptly; production has no fallback.
        let result = fs::open(
            format!("/proc/self/fd/{}", reopened.as_raw_fd()),
            OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        );
        assert_eq!(result.unwrap_err(), rustix::io::Errno::NXIO);
    }
}
