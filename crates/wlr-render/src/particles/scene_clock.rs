//! The particles' own time: the scene time without the delays of a live display
//! (decision `particles/late-time-is-dropped`). Every step costs work, so a late frame that made up for
//! its whole delay would be later still.
use std::time::Duration;

/// Overload is judged over windows of scene time this long.
const WINDOW: Duration = Duration::from_secs(10);

/// Longest step of one frame.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    /// What a frame shown as planned, or one frame late, needs.
    pub planned: Duration,
    /// What the frame work limit allows with every particle alive.
    pub work: Duration,
}

impl Limits {
    fn longest(self) -> Duration {
        self.planned.min(self.work)
    }
}

/// Why particles lag behind their scene.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Cause {
    /// The computer shows frames later than planned.
    LateFrames,
    /// The wallpaper has more particles than the frame work limit moves.
    WorkLimit,
}

#[derive(Debug, Default)]
pub(super) struct SceneClock {
    /// `None` outside a live display: a capture computes every requested time
    /// exactly.
    limits: Option<Limits>,
    /// Limit of the previous frame. A step that began before the display became
    /// faster may still be as long as before.
    last_limit: Duration,
    last: Option<Duration>,
    /// Scene time the particles never lived through.
    dropped: Duration,
    window: Window,
    reported: bool,
}

#[derive(Debug, Default)]
struct Window {
    passed: Duration,
    dropped: Duration,
    /// The part of `dropped` that frames shown as planned would lose as well.
    dropped_by_work: Duration,
}

impl SceneClock {
    pub(super) fn set_limits(&mut self, limits: Limits) {
        self.limits = Some(limits);
    }

    /// Particle time of a frame at scene time `scene`. Scene time of a running
    /// scene does not go back; an earlier time means that it started again, and
    /// what was dropped before is forgotten.
    pub(super) fn advance(&mut self, scene: Duration) -> Duration {
        let step = self.last.replace(scene).map(|last| scene.checked_sub(last));
        match (self.limits, step) {
            (_, Some(None)) => {
                self.dropped = Duration::ZERO;
                self.window = Window::default();
            }
            (Some(limits), Some(Some(step))) => {
                let limit = limits.longest();
                let longest = limit.max(std::mem::replace(&mut self.last_limit, limit));
                let late = step.saturating_sub(longest);
                self.window.dropped_by_work +=
                    late.min(step.min(limits.planned).saturating_sub(limits.work));
                self.dropped += late;
                self.window.passed += step;
                self.window.dropped += late;
            }
            _ => {}
        }
        scene.saturating_sub(self.dropped)
    }

    /// The part of the scene's speed the particles kept and why, once per scene,
    /// when a tenth or more of a whole window was dropped.
    pub(super) fn overload(&mut self) -> Option<(f64, Cause)> {
        if self.window.passed < WINDOW {
            return None;
        }
        let Window {
            passed,
            dropped,
            dropped_by_work,
        } = std::mem::take(&mut self.window);
        let slow = !self.reported && dropped >= passed / 10;
        self.reported |= slow;
        let cause = if dropped_by_work * 2 >= dropped {
            Cause::WorkLimit
        } else {
            Cause::LateFrames
        };
        slow.then(|| (1. - dropped.as_secs_f64() / passed.as_secs_f64(), cause))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    fn limits(planned: u64, work: u64) -> Limits {
        Limits {
            planned: ms(planned),
            work: ms(work),
        }
    }

    #[test]
    fn a_late_frame_advances_by_the_limit_and_the_rest_is_never_made_up() {
        let mut clock = SceneClock::default();
        clock.set_limits(limits(40, 1_000));
        // The first frame may start anywhere, and steps within the limit are exact.
        for scene in [1_000, 1_020, 1_060] {
            assert_eq!(clock.advance(ms(scene)), ms(scene));
        }
        assert_eq!(clock.advance(ms(1_860)), ms(1_100));
        assert_eq!(clock.advance(ms(1_880)), ms(1_120));
        assert_eq!(clock.advance(ms(1_880)), ms(1_120));
        // A scene that starts again has no delay behind it.
        assert_eq!(clock.advance(ms(5)), ms(5));
        assert_eq!(clock.advance(ms(25)), ms(25));
    }

    #[test]
    fn a_capture_computes_every_time_exactly() {
        let mut clock = SceneClock::default();
        for scene in [0, 10_000, 3_000, 90_000] {
            assert_eq!(clock.advance(ms(scene)), ms(scene));
        }
    }

    #[test]
    fn a_faster_display_does_not_cut_the_step_in_flight() {
        let mut clock = SceneClock::default();
        clock.set_limits(limits(132, 1_000));
        clock.advance(ms(0));
        clock.advance(ms(66));
        clock.set_limits(limits(32, 1_000));
        assert_eq!(clock.advance(ms(132)), ms(132));
        assert_eq!(clock.advance(ms(198)), ms(164));
    }

    #[test]
    fn lasting_overload_is_reported_once_and_a_single_delay_is_not() {
        let mut clock = SceneClock::default();
        clock.set_limits(limits(40, 1_000));
        let mut scene = 0;
        let mut reports = |clock: &mut SceneClock, step: u64, frames: u64| {
            (0..frames)
                .filter_map(|_| {
                    scene += step;
                    clock.advance(ms(scene));
                    clock.overload()
                })
                .collect::<Vec<_>>()
        };
        assert!(reports(&mut clock, 900, 1).is_empty());
        assert!(reports(&mut clock, 20, 1_000).is_empty());
        let slow = reports(&mut clock, 80, 1_000);
        assert_eq!(slow.len(), 1);
        assert!((0.4..0.95).contains(&slow[0].0), "{slow:?}");
        assert_eq!(slow[0].1, Cause::LateFrames);
    }

    #[test]
    fn frames_on_time_that_the_work_limit_cuts_do_not_blame_the_computer() {
        let mut clock = SceneClock::default();
        clock.set_limits(limits(66, 25));
        let slow = (0..400).find_map(|frame| {
            clock.advance(ms(frame * 33));
            clock.overload()
        });
        let (kept, cause) = slow.unwrap();
        assert!((0.7..0.8).contains(&kept), "{kept}");
        assert_eq!(cause, Cause::WorkLimit);
    }
}
