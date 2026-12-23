//! A preparation thread (sound decoding, a probe) whose end wakes its owner:
//! a paused owner takes the result without polling for it.
use std::{
    sync::{Arc, Mutex},
    task::Waker,
};

/// A preparation thread that wakes its owner's loop when it ends, so a paused
/// owner learns of the result without polling for it.
pub(crate) struct Preparation<T> {
    thread: std::thread::JoinHandle<T>,
    end: Arc<Mutex<PreparationEnd>>,
}

/// Whether the thread ended and whom it wakes then; one lock, so a waker
/// registered after the end is woken at once instead of being lost.
#[derive(Default)]
struct PreparationEnd {
    ended: bool,
    waker: Option<Waker>,
}

/// Marks the end and wakes the owner when the thread's work returns or
/// panics: dropped by the thread itself.
struct EndGuard(Arc<Mutex<PreparationEnd>>);

impl Drop for EndGuard {
    fn drop(&mut self) {
        let waker = {
            let mut end = self
                .0
                .lock()
                .expect("no code panics under the preparation lock");
            end.ended = true;
            end.waker.take()
        };
        // Woken outside the lock: a waker may re-enter the owner.
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl<T: Send + 'static> Preparation<T> {
    pub(crate) fn spawn(
        name: &str,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> std::io::Result<Self> {
        let end = Arc::new(Mutex::new(PreparationEnd::default()));
        let guard = EndGuard(Arc::clone(&end));
        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let _guard = guard;
                work()
            })?;
        Ok(Self { thread, end })
    }

    /// Whether the work returned (or panicked): [`Self::join`] then waits
    /// only for the thread's exit.
    pub(crate) fn ended(&self) -> bool {
        self.end
            .lock()
            .expect("no code panics under the preparation lock")
            .ended
    }

    /// `waker` is woken once when the work ends, at once if it already has.
    pub(crate) fn set_waker(&self, waker: &Waker) {
        let ended = {
            let mut end = self
                .end
                .lock()
                .expect("no code panics under the preparation lock");
            if !end.ended {
                end.waker = Some(waker.clone());
            }
            end.ended
        };
        if ended {
            waker.wake_by_ref();
        }
    }

    pub(crate) fn join(self) -> std::thread::Result<T> {
        self.thread.join()
    }
}

impl<T: Send + 'static> Preparation<anyhow::Result<T>> {
    /// Ends a preparation whose owner no longer wants the result: what it
    /// prepared, for the owner to stop. A refusal of its own adds nothing to
    /// a stop; only work it could not retire, or a panic, is a failure.
    pub(crate) fn retire(self) -> anyhow::Result<Option<T>> {
        match self
            .join()
            .map_err(|_| anyhow::anyhow!("a preparation thread panicked"))?
        {
            Ok(prepared) => Ok(Some(prepared)),
            Err(error) if crate::cleanup::left_running(&error) => Err(error),
            Err(_) => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::mpsc::{Receiver, SyncSender, sync_channel},
        time::Duration,
    };

    /// Hands every wake to the test thread.
    struct Wakes(SyncSender<()>);

    impl std::task::Wake for Wakes {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            let _ = self.0.try_send(());
        }
    }

    fn waker() -> (Waker, Receiver<()>) {
        let (sender, woken) = sync_channel(4);
        (Waker::from(Arc::new(Wakes(sender))), woken)
    }

    /// A stop reads a preparation nobody took: its refusal is not a doubt
    /// about the cleanup, a decoder it could not retire is.
    #[test]
    fn a_retired_preparation_fails_only_for_what_it_left_running() {
        let ended = |result: fn() -> anyhow::Result<u8>| {
            Preparation::spawn("retired", result).unwrap().retire()
        };
        assert_eq!(ended(|| Ok(7)).unwrap(), Some(7));
        let refused =
            || Err(wlr_video::VideoError::Unreadable("moov atom not found".into()).into());
        assert_eq!(ended(refused).unwrap(), None);
        assert_eq!(ended(|| anyhow::bail!("no such sound")).unwrap(), None);
        let stuck = || Err(wlr_video::VideoError::Cleanup("decoder deadline".into()).into());
        assert!(ended(stuck).unwrap_err().to_string().contains("deadline"));
        assert!(ended(|| panic!("test: a lost preparation")).is_err());
    }

    /// A paused owner does not poll its preparation: the thread wakes it once
    /// when the work returns, and the result is ready to join then.
    #[test]
    fn preparation_wakes_its_owner_when_it_ends() {
        let (release, released) = sync_channel::<()>(0);
        let preparation = Preparation::spawn("prepare-test", move || {
            released.recv().expect("released");
            7
        })
        .expect("thread");
        let (waker, woken) = waker();
        preparation.set_waker(&waker);
        assert!(!preparation.ended());
        assert!(woken.try_recv().is_err(), "no wake before the end");
        release.send(()).expect("release");
        woken
            .recv_timeout(Duration::from_secs(30))
            .expect("woken at the end");
        assert!(preparation.ended(), "the wake comes after the end");
        assert_eq!(preparation.join().expect("joined"), 7);
        assert!(woken.try_recv().is_err(), "woken once");
    }

    /// A panic ends the work too; a waker registered after the end is woken
    /// at once, not lost.
    #[test]
    fn preparation_wakes_a_late_waker_and_after_a_panic() {
        let (release, released) = sync_channel::<()>(0);
        let preparation = Preparation::spawn("prepare-test", move || -> u8 {
            released.recv().expect("released");
            panic!("preparation fault")
        })
        .expect("thread");
        let (first, first_woken) = waker();
        preparation.set_waker(&first);
        release.send(()).expect("release");
        first_woken
            .recv_timeout(Duration::from_secs(30))
            .expect("the panicked work ends and wakes");
        let (late, late_woken) = waker();
        preparation.set_waker(&late);
        late_woken.try_recv().expect("woken at registration");
        assert!(preparation.join().is_err(), "the panic reaches the owner");
    }
}
