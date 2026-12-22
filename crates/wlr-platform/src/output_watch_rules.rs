//! Portable rules of the output watches: when a snapshot is new, and when
//! macOS reads its screens again.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::{OutputsSnapshot, WatchedOutputs};

/// Replaces the snapshot and advances its revision when the outputs changed.
pub(crate) fn publish(latest: &mut OutputsSnapshot, outputs: WatchedOutputs) -> bool {
    if latest.outputs == outputs {
        return false;
    }
    latest.revision = latest.revision.saturating_add(1);
    latest.outputs = outputs;
    true
}

/// `kCGDisplayBeginConfigurationFlag` from CoreGraphics.
pub(crate) const BEGIN_CONFIGURATION: u32 = 1;

/// Whether a notification warrants reading the screen list.
pub(crate) fn refresh_wanted(flags: u32) -> bool {
    flags & BEGIN_CONFIGURATION == 0
}

/// Tracks whether a screen read has already been queued.
#[derive(Default)]
pub(crate) struct RefreshGate(AtomicBool);

impl RefreshGate {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    // Both operations run on the main thread. Relaxed suffices because this
    // flag orders no data across threads. The atomic makes Shared Sync.

    /// Returns true if the caller needs to enqueue a read.
    pub(crate) fn request(&self) -> bool {
        !self.0.swap(true, Ordering::Relaxed)
    }

    /// Clears the pending flag so a notification during a read can queue the next one.
    pub(crate) fn begin(&self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{OutputDescription, OutputTransform, ScaleSource};

    fn output(name: &str) -> OutputDescription {
        OutputDescription {
            name: name.into(),
            description: None,
            make: None,
            model: None,
            logical: None,
            physical: None,
            scale: 1.0,
            scale_source: ScaleSource::Backing,
            refresh_mhz: None,
            transform: OutputTransform::Normal,
        }
    }

    #[test]
    fn identical_outputs_do_not_change_revision() {
        let mut latest = OutputsSnapshot::default();
        assert!(publish(
            &mut latest,
            WatchedOutputs::Connected(vec![output("Built-in Display")])
        ));
        assert!(!publish(
            &mut latest,
            WatchedOutputs::Connected(vec![output("Built-in Display")])
        ));
        assert_eq!(latest.revision, 1);
    }

    #[test]
    fn new_outputs_and_unknown_snapshot_advance_revision() {
        let mut latest = OutputsSnapshot::default();
        assert!(publish(
            &mut latest,
            WatchedOutputs::Connected(vec![output("Built-in Display")])
        ));
        assert!(publish(
            &mut latest,
            WatchedOutputs::Connected(vec![output("External Display")])
        ));
        assert_eq!(
            latest.outputs,
            WatchedOutputs::Connected(vec![output("External Display")])
        );
        assert_eq!(latest.revision, 2);

        assert!(publish(&mut latest, WatchedOutputs::Unknown));
        assert_eq!(latest.outputs, WatchedOutputs::Unknown);
        assert!(!publish(&mut latest, WatchedOutputs::Unknown));
        assert_eq!(latest.revision, 3);
    }

    #[test]
    fn revision_saturates_and_outputs_still_change() {
        let mut latest = OutputsSnapshot {
            revision: u64::MAX,
            outputs: WatchedOutputs::Unknown,
        };
        assert!(publish(&mut latest, WatchedOutputs::Connected(vec![])));
        assert_eq!(latest.outputs, WatchedOutputs::Connected(vec![]));
        assert_eq!(latest.revision, u64::MAX);
    }

    #[test]
    fn begin_configuration_suppresses_screen_reads() {
        const SET_MODE: u32 = 1 << 3;
        const ADD: u32 = 1 << 4;
        const REMOVE: u32 = 1 << 5;

        assert!(!refresh_wanted(BEGIN_CONFIGURATION));
        for flags in [SET_MODE, ADD, REMOVE] {
            assert!(refresh_wanted(flags));
            assert!(!refresh_wanted(flags | BEGIN_CONFIGURATION));
        }
    }

    #[test]
    fn refresh_requests_coalesce_until_the_read_begins() {
        let gate = RefreshGate::new();
        assert_eq!((0..8).filter(|_| gate.request()).count(), 1);
        gate.begin();
        assert!(gate.request());
    }
}
