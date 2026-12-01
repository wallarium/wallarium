//! Release of a value that may only be dropped on the main thread, from
//! whichever thread drops its last owner (decision
//! `platform/macos-target-release-never-waits`).
//!
//! The macOS window behind a `NativeTarget` must be released on the main
//! thread, yet the target is `Send + Sync` and a presenter factory may keep a
//! clone of its `Arc` past `run`. A release that waits for the main thread
//! (what `dispatch2::MainThreadBound` does) deadlocks when nobody pumps the
//! main queue any more, for example when the main thread joins the very
//! thread that drops the last clone. So a drop off the main thread only
//! queues the release and returns; on the main thread it releases at once.
//!
//! Portable and AppKit-free so the rule is tested on every OS; the macOS
//! queue is `appkit::AppKitMain`.

/// Runs jobs on the thread that owns main-thread-only values.
pub(crate) trait MainQueue {
    /// Whether the calling thread is the main thread.
    fn is_main(&self) -> bool;
    /// Queues `job` to run on the main thread and returns without waiting.
    fn post(&self, job: Box<dyn FnOnce() + Send>);
}

/// Owns `T` and drops it on the main thread: inline when the last owner is
/// there, otherwise through [`MainQueue::post`], never waiting for it.
pub(crate) struct MainOwned<T: Send + 'static, Q: MainQueue> {
    value: Option<T>,
    queue: Q,
}

impl<T: Send + 'static, Q: MainQueue> MainOwned<T, Q> {
    pub(crate) fn new(value: T, queue: Q) -> Self {
        Self {
            value: Some(value),
            queue,
        }
    }

    pub(crate) fn get(&self) -> &T {
        self.value.as_ref().expect("value lives until drop")
    }
}

impl<T: Send + 'static, Q: MainQueue> Drop for MainOwned<T, Q> {
    fn drop(&mut self) {
        let Some(value) = self.value.take() else {
            return;
        };
        if self.queue.is_main() {
            drop(value);
            return;
        }
        self.queue.post(Box::new(move || drop(value)));
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::mpsc::{self, Receiver, Sender},
        thread::{self, ThreadId},
        time::Duration,
    };

    use super::*;

    type Job = Box<dyn FnOnce() + Send>;

    /// A main queue nobody drains until the test says so.
    struct Parked {
        main: ThreadId,
        jobs: Sender<Job>,
    }

    impl MainQueue for Parked {
        fn is_main(&self) -> bool {
            thread::current().id() == self.main
        }

        fn post(&self, job: Job) {
            self.jobs.send(job).expect("test keeps the queue");
        }
    }

    /// Reports the thread it was dropped on.
    struct Released(Sender<ThreadId>);

    impl Drop for Released {
        fn drop(&mut self) {
            let _ = self.0.send(thread::current().id());
        }
    }

    fn owned() -> (
        MainOwned<Released, Parked>,
        Receiver<Job>,
        Receiver<ThreadId>,
    ) {
        let (jobs, queue) = mpsc::channel();
        let (released, on) = mpsc::channel();
        let owned = MainOwned::new(
            Released(released),
            Parked {
                main: thread::current().id(),
                jobs,
            },
        );
        (owned, queue, on)
    }

    /// Review 2026-11-23, finding 1: `run` has returned, the main thread
    /// joins a worker that drops the last owner, and nothing pumps the main
    /// queue. The drop must return; the release waits on the queue.
    #[test]
    fn last_owner_dropped_off_main_while_main_is_blocked_does_not_wait() {
        let (owned, queue, on) = owned();
        let main = thread::current().id();
        let (finished, worker_done) = mpsc::channel();
        let worker = thread::spawn(move || {
            drop(owned);
            let _ = finished.send(());
        });
        // The main thread is "joining": it does not service `queue` here.
        worker_done
            .recv_timeout(Duration::from_secs(5))
            .expect("drop off the main thread waited for the main queue");
        worker.join().expect("worker");
        assert!(on.try_recv().is_err(), "released off the main thread");
        // The main thread pumps again: the release runs there.
        queue.recv().expect("release queued")();
        assert_eq!(on.recv().expect("released"), main);
    }

    #[test]
    fn last_owner_dropped_on_main_releases_inline() {
        let (owned, queue, on) = owned();
        drop(owned);
        assert_eq!(
            on.try_recv().expect("released inline"),
            thread::current().id()
        );
        assert!(queue.try_recv().is_err(), "nothing queued");
    }
}
