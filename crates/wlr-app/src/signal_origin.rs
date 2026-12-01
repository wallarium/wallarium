//! Who asked the manager to stop (decision `manager/sigterm-sender-check`).
//!
//! `manager serve` treats SIGTERM/SIGINT as a stop request. A stop from its
//! supervisor (systemd after `ExecStop`, or the terminal) is ordinary. A stop
//! from any other process, such as a cleanup script matching a different
//! process by name, is not a user request: the manager still
//! retires its workers cleanly but then exits with a failure that names the
//! sender, so the journal shows the cause and `Restart=on-failure` brings the
//! wallpapers back.
//!
//! The only unsafe code is the sigaction registration and the `siginfo_t` union
//! read; the action stores plain atomics and is async-signal-safe.

use anyhow::{Context, Result};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering},
};

/// The first SIGTERM/SIGINT the manager received.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Origin {
    pub(crate) signal: i32,
    /// Sending process for a user-sent signal (`kill`, `pkill`, systemd);
    /// `None` for a kernel-generated one (terminal Ctrl-C).
    pub(crate) sender: Option<Sender>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Sender {
    pub(crate) pid: u32,
    pub(crate) uid: u32,
}

/// How the manager classifies a signal stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StopSource {
    /// The supervisor, the terminal or the manager itself asked to stop.
    Requested,
    /// Any other process; the stop is reported as a failure.
    Foreign(Sender),
    /// The origin was not recorded in time; treated as requested.
    Unknown,
}

/// Classifies `origin` against the supervisor PID: `$MANAGERPID` under
/// systemd, otherwise the parent process.
pub(crate) fn classify(origin: Option<Origin>, supervisor: Option<u32>, own: u32) -> StopSource {
    let Some(origin) = origin else {
        return StopSource::Unknown;
    };
    match origin.sender {
        None => StopSource::Requested,
        Some(sender) if Some(sender.pid) == supervisor || sender.pid == own => {
            StopSource::Requested
        }
        Some(sender) => StopSource::Foreign(sender),
    }
}

/// Supervisor PID and process names come from the service supervisor adapter
/// (decision `platform/service-supervisor-adapter`): `$MANAGERPID` under systemd,
/// `/proc/PID/comm` on Linux.
pub(crate) use crate::service_supervisor::{process_name, supervisor_pid};

pub(crate) fn signal_name(signal: i32) -> &'static str {
    match signal {
        libc::SIGTERM => "SIGTERM",
        libc::SIGINT => "SIGINT",
        _ => "signal",
    }
}

#[derive(Default)]
struct Slots {
    claimed: AtomicBool,
    ready: AtomicBool,
    signal: AtomicI32,
    has_sender: AtomicBool,
    pid: AtomicU32,
    uid: AtomicU32,
}

/// Records the first SIGTERM/SIGINT; unregisters on drop.
pub(crate) struct Recorder {
    slots: Arc<Slots>,
    actions: Vec<signal_hook_registry::SigId>,
}

impl Recorder {
    pub(crate) fn install() -> Result<Self> {
        let mut recorder = Self {
            slots: Arc::new(Slots::default()),
            actions: Vec::with_capacity(2),
        };
        for signal in [libc::SIGTERM, libc::SIGINT] {
            let slots = Arc::clone(&recorder.slots);
            // SAFETY: the action only performs atomic loads/stores on memory
            // kept alive by the captured Arc and reads the kernel-provided
            // `siginfo_t`; it neither allocates, locks nor panics, so it is
            // async-signal-safe as `register_sigaction` requires. It runs in
            // addition to (not instead of) the existing stop-flag action.
            let action = unsafe {
                signal_hook_registry::register_sigaction(signal, move |info| {
                    record(&slots, info);
                })
            }
            .with_context(|| format!("recording the origin of signal {signal}"))?;
            recorder.actions.push(action);
        }
        Ok(recorder)
    }

    /// The recorded origin, waiting up to `wait` for an action still running
    /// on another thread when the stop flag was observed first.
    pub(crate) fn origin(&self, wait: std::time::Duration) -> Option<Origin> {
        let deadline = std::time::Instant::now() + wait;
        loop {
            if self.slots.ready.load(Ordering::Acquire) {
                let sender = self
                    .slots
                    .has_sender
                    .load(Ordering::Relaxed)
                    .then(|| Sender {
                        pid: self.slots.pid.load(Ordering::Relaxed),
                        uid: self.slots.uid.load(Ordering::Relaxed),
                    });
                return Some(Origin {
                    signal: self.slots.signal.load(Ordering::Relaxed),
                    sender,
                });
            }
            if !self.slots.claimed.load(Ordering::Acquire) || std::time::Instant::now() >= deadline
            {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        for action in self.actions.drain(..) {
            signal_hook_registry::unregister(action);
        }
    }
}

fn record(slots: &Slots, info: &libc::siginfo_t) {
    if slots.claimed.swap(true, Ordering::AcqRel) {
        return;
    }
    if sent_by_process(info.si_code) {
        // SAFETY: `sent_by_process` admits only the codes for which the kernel
        // fills the sender part of `siginfo_t` (Linux: the `_kill`/`_rt` union
        // member; Darwin: the plain `si_pid`/`si_uid` fields), which is exactly
        // what si_pid/si_uid read.
        let (pid, uid) = unsafe { (info.si_pid(), info.si_uid()) };
        if sender_pid_known(pid) {
            slots.pid.store(pid.unsigned_abs(), Ordering::Relaxed);
            slots.uid.store(uid, Ordering::Relaxed);
            slots.has_sender.store(true, Ordering::Relaxed);
        }
    }
    slots.signal.store(info.si_signo, Ordering::Relaxed);
    slots.ready.store(true, Ordering::Release);
}

/// Linux: si_code <= 0 (SI_USER 0, SI_QUEUE -1, SI_TKILL -6, ...) means a
/// process sent the signal; > 0 is kernel-generated (SI_KERNEL 0x80).
#[cfg(target_os = "linux")]
fn sent_by_process(si_code: libc::c_int) -> bool {
    si_code <= 0
}

/// Darwin `<sys/signal.h>`: `#define SI_USER 0x10001` (kill(2)),
/// `#define SI_QUEUE 0x10002` (sigqueue(3)); libc has no Apple constants.
#[cfg(not(target_os = "linux"))]
const SI_USER: libc::c_int = 0x10001;
#[cfg(not(target_os = "linux"))]
const SI_QUEUE: libc::c_int = 0x10002;

/// Darwin: the header codes, plus 0 — XNU delivers kill(2) with si_code 0,
/// not SI_USER (the Go runtime pins `_SI_USER = 0` on darwin for this). A
/// terminal-generated signal also carries 0, but with si_pid 0, which
/// `sender_pid_known` turns into "no sender".
#[cfg(not(target_os = "linux"))]
fn sent_by_process(si_code: libc::c_int) -> bool {
    matches!(si_code, 0 | SI_USER | SI_QUEUE)
}

/// Linux: the kernel fills the sender for every admitted code; unchanged.
#[cfg(target_os = "linux")]
fn sender_pid_known(pid: libc::pid_t) -> bool {
    let _ = pid;
    true
}

/// Darwin: si_pid 0 is the kernel (terminal Ctrl-C) or an unfilled field,
/// not a sending process.
#[cfg(not(target_os = "linux"))]
fn sender_pid_known(pid: libc::pid_t) -> bool {
    pid > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(pid: u32) -> Option<Origin> {
        Some(Origin {
            signal: libc::SIGTERM,
            sender: Some(Sender { pid, uid: 1000 }),
        })
    }

    #[test]
    fn supervisor_and_self_are_requested_stops() {
        assert_eq!(classify(sent(967), Some(967), 50), StopSource::Requested);
        assert_eq!(classify(sent(50), Some(967), 50), StopSource::Requested);
    }

    #[test]
    fn any_other_sender_is_foreign() {
        assert_eq!(
            classify(sent(3253870), Some(967), 50),
            StopSource::Foreign(Sender {
                pid: 3253870,
                uid: 1000
            })
        );
        assert!(matches!(
            classify(sent(967), None, 50),
            StopSource::Foreign(_)
        ));
    }

    #[test]
    fn kernel_signal_and_missing_origin_are_not_failures() {
        let terminal = Some(Origin {
            signal: libc::SIGINT,
            sender: None,
        });
        assert_eq!(classify(terminal, Some(967), 50), StopSource::Requested);
        assert_eq!(classify(None, Some(967), 50), StopSource::Unknown);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_process_codes_are_non_positive() {
        for code in [libc::SI_USER, libc::SI_QUEUE, libc::SI_TKILL, 0, -1, -6] {
            assert!(sent_by_process(code), "si_code {code}");
        }
        for code in [libc::SI_KERNEL, 1, 0x10001] {
            assert!(!sent_by_process(code), "si_code {code}");
        }
        assert!(sender_pid_known(0));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn darwin_process_codes_and_kernel_pid() {
        for code in [SI_USER, SI_QUEUE, 0x10001, 0x10002, 0] {
            assert!(sent_by_process(code), "si_code {code}");
        }
        // SI_TIMER, SI_ASYNCIO, SI_MESGQ and fault codes are not a sender.
        for code in [0x10003, 0x10004, 0x10005, 1, -1, 0x80] {
            assert!(!sent_by_process(code), "si_code {code}");
        }
        assert!(sender_pid_known(1));
        assert!(!sender_pid_known(0));
    }
}
