//! A machine-wide signal for audio playback by applications outside the engine.

use crate::AudioError;
use std::task::Waker;

#[cfg(any(target_os = "linux", test))]
mod detector;
#[cfg(target_os = "linux")]
mod pulse;
#[cfg(target_os = "linux")]
use pulse as native;

#[cfg(not(target_os = "linux"))]
mod native {
    use super::{AudioError, Snapshot, Waker};
    use std::convert::Infallible;

    #[derive(Debug)]
    pub(super) struct Worker(Infallible);

    impl Worker {
        pub(super) fn start(_: Waker) -> Result<Self, AudioError> {
            Err(AudioError::Unsupported(
                "other audio observation requires Linux PulseAudio",
            ))
        }

        pub(super) fn snapshot(&self) -> Snapshot {
            match self.0 {}
        }
    }
}

/// A sink input that currently meets the criteria for playback by another application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayingStream {
    /// The application's reported name, limited to 64 characters when present.
    pub name: Option<String>,
    /// The application's reported process ID, when available.
    pub pid: Option<u32>,
}

/// The monitor's latest playback signal and the streams that contributed to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// Increases on each change to the published signal, watch status or stream list.
    pub revision: u64,
    /// The debounced signal. `None` means the monitor has no reliable inventory.
    pub playing: Option<bool>,
    /// Watch status for diagnostics.
    ///
    /// `starting` waits for the first inventory, `connected` observes a current
    /// inventory, `disconnected` waits to retry after a failure and `stopped`
    /// denotes shutdown. A host may report `unsupported` when starting the
    /// monitor returns [`AudioError::Unsupported`].
    pub watch: &'static str,
    /// Up to eight streams meeting the raw playback criteria, ordered by sink input index.
    ///
    /// The list can change before the debounced `playing` signal changes.
    pub streams: Vec<PlayingStream>,
}

/// Owns the other-audio watcher and stops and joins it when dropped.
#[derive(Debug)]
pub struct OtherAudioMonitor {
    worker: native::Worker,
}

impl OtherAudioMonitor {
    /// Starts the watcher. The worker wakes `wake` after each snapshot change.
    ///
    /// The signal is unknown while connecting, after a connection failure or
    /// when the inventory exceeds the worker's bounds. The worker retries every
    /// five seconds while disconnected.
    ///
    /// # Errors
    /// Returns an error if the worker cannot start or the platform is unsupported.
    pub fn start(wake: Waker) -> Result<Self, AudioError> {
        Ok(Self {
            worker: native::Worker::start(wake)?,
        })
    }

    /// Reads the latest published signal and diagnostics.
    pub fn snapshot(&self) -> Snapshot {
        self.worker.snapshot()
    }
}

#[cfg(all(test, not(target_os = "linux")))]
mod tests {
    use super::{AudioError, OtherAudioMonitor, Waker};

    #[test]
    fn starting_other_audio_off_linux_reports_unsupported() {
        assert!(matches!(
            OtherAudioMonitor::start(Waker::clone(Waker::noop())),
            Err(AudioError::Unsupported(_))
        ));
    }
}
