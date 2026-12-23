//! When the tray tells the panel something again.
//!
//! A StatusNotifierItem signal (`NewIcon`, `NewToolTip`) says only that
//! something changed; the panel then reads it. A panel can miss the signal:
//! Waybar listens only once its first read of the item is done, and forgets
//! signals that arrive while it reads. Nothing tells the item, and the panel
//! keeps the old picture until the next change, which may be hours away. So
//! every change is announced a few more times, further and further apart
//! (decision `gui/tray-repeats-changes`). The registration with a panel that
//! has just started is repeated the same way: each monitor's bar can miss it.

use std::time::{Duration, Instant};

/// Times after a change at which it is announced again: soon enough to
/// correct the icon before the user looks, late enough for a panel that is
/// still starting.
const AFTER: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(4),
    Duration::from_secs(15),
];

/// The pending repeats of the last change (or registration).
#[derive(Debug, Default)]
pub struct Repeats {
    /// When the state last changed and how many repeats are done.
    last: Option<(Instant, usize)>,
}

impl Repeats {
    /// The state changed at `now`; repeats of the earlier one are pointless.
    pub fn changed(&mut self, now: Instant) {
        self.last = Some((now, 0));
    }

    /// When the next repeat is due, if any is left.
    #[must_use]
    pub fn due(&self) -> Option<Instant> {
        let (changed, done) = self.last?;
        Some(changed + *AFTER.get(done)?)
    }

    /// Whether to announce the state again now; counts that repeat. Repeats
    /// missed while the machine slept collapse into one.
    pub fn take(&mut self, now: Instant) -> bool {
        let mut taken = false;
        while self.due().is_some_and(|due| due <= now) {
            if let Some((_, done)) = &mut self.last {
                *done += 1;
            }
            taken = true;
        }
        taken
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_is_repeated_three_times_and_then_rests() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut repeats = Repeats::default();
        assert_eq!(repeats.due(), None, "nothing changed yet");
        assert!(!repeats.take(at(100)));
        repeats.changed(start);
        for seconds in [1, 4, 15] {
            assert_eq!(repeats.due(), Some(at(seconds)));
            assert!(!repeats.take(at(seconds) - Duration::from_millis(1)));
            assert!(repeats.take(at(seconds)));
            assert!(!repeats.take(at(seconds)), "once per repeat");
        }
        assert_eq!(repeats.due(), None);
    }

    #[test]
    fn a_new_change_starts_over_and_late_repeats_collapse() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut repeats = Repeats::default();
        repeats.changed(start);
        assert!(repeats.take(at(1)));
        repeats.changed(at(2));
        assert_eq!(repeats.due(), Some(at(3)));
        assert!(repeats.take(at(60)));
        assert_eq!(repeats.due(), None);
    }
}
