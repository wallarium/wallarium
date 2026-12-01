use std::{
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    process::{Child, ExitStatus},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender, SyncSender},
    },
    thread,
};

use rustix::io::Errno;

use super::ExitWatch;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;

// This is a soft limit: the reaper must accept ownership even when overloaded.
const PENDING_LIMIT: usize = 256;

pub(super) type OnReaped = Box<dyn FnOnce(Option<ExitStatus>) + Send>;

#[derive(Debug)]
struct Shared {
    pending: AtomicUsize,
    backend: platform::Backend,
    overflow: SyncSender<usize>,
}

#[derive(Clone, Debug)]
pub(super) struct Reaper {
    sender: Sender<platform::Pending>,
    shared: Arc<Shared>,
}

impl Reaper {
    pub(super) fn start() -> io::Result<Self> {
        static REAPER: Mutex<Option<Reaper>> = Mutex::new(None);
        let mut reaper = REAPER.lock().expect("child reaper startup mutex poisoned");
        if let Some(reaper) = reaper.as_ref() {
            return Ok(reaper.clone());
        }

        // Set up the reaper before spawning any children that could need it.
        let (sender, receiver) = mpsc::channel();
        // One buffered warning lets enqueue report overflow before the writer
        // is scheduled. A full slot drops further warnings to bound memory.
        let (overflow, diagnostics) = mpsc::sync_channel(1);
        let shared = Arc::new(Shared {
            pending: AtomicUsize::new(0),
            backend: platform::Backend::new()?,
            overflow,
        });
        let worker = Arc::clone(&shared);
        thread::Builder::new()
            .name("child-reaper".into())
            .spawn(move || worker.backend.run(receiver, &worker.pending))?;
        // If the diagnostic thread cannot start, its channel disconnects and
        // the reaper can still accept children.
        let _ = thread::Builder::new()
            .name("child-reaper-log".into())
            .spawn(move || log_overflows(diagnostics));
        let handle = Self { sender, shared };
        *reaper = Some(handle.clone());
        Ok(handle)
    }

    pub(super) fn enqueue(
        &self,
        mut child: Child,
        watch: Option<&mut ExitWatch>,
        on_reaped: Option<OnReaped>,
    ) {
        drop(child.stdin.take());
        drop(child.stdout.take());
        drop(child.stderr.take());
        let pending = self.shared.pending.fetch_add(1, Ordering::Relaxed) + 1;
        let reap = PendingReap { child, on_reaped };
        self.sender
            .send(platform::Backend::prepare(reap, watch))
            .expect("process-wide child reaper stays alive");
        self.shared.backend.wake();
        if pending > PENDING_LIMIT {
            let _ = self.shared.overflow.try_send(pending);
        }
    }
}

fn log_overflows(receiver: Receiver<usize>) {
    let stderr = io::stderr();
    for pending in receiver {
        let line = format!("child reaper: {pending} pending children\n");
        let mut remaining = line.as_bytes();
        // A blocked write must leave the standard library's stderr lock free.
        while !remaining.is_empty() {
            match rustix::io::retry_on_intr(|| rustix::io::write(&stderr, remaining)) {
                Ok(0) | Err(_) => break,
                Ok(written) => remaining = &remaining[written..],
            }
        }
    }
}

struct PendingReap {
    child: Child,
    on_reaped: Option<OnReaped>,
}

impl PendingReap {
    fn still_waiting(&mut self, pending_count: &AtomicUsize) -> bool {
        let status = match self.child.try_wait() {
            Ok(Some(status)) => Some(status),
            // There is no waitable child left and no status to pass on.
            Err(error) if error.raw_os_error() == Some(Errno::CHILD.raw_os_error()) => None,
            Ok(None) | Err(_) => return true,
        };
        pending_count.fetch_sub(1, Ordering::Relaxed);
        if let Some(on_reaped) = self.on_reaped.take() {
            // A callback panic must not strand the other owned children.
            let _ = catch_unwind(AssertUnwindSafe(|| on_reaped(status)));
        }
        false
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "reaper_tests.rs"]
mod tests;
