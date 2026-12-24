//! Whether an output may be given a process for a wallpaper, and why not.
//!
//! The record belongs to the output and is about one wallpaper: a refusal
//! stops that wallpaper, not the monitor. It changes only by the events below;
//! what holds a launch back for a moment (a process that still leaves, the
//! display, memory) is not recorded here.
use std::time::Instant;

use wlr_control::protocol::Problem;

use super::topology::RefusalKey;
use crate::restart_policy::{LaunchBudget, RestartBudget};

/// The records of one output: never more than these three, whatever is tried.
#[derive(Debug, Clone)]
pub(super) struct Attempts {
    pub(super) wanted: Attempt,
    /// What the output goes back to if `wanted` is refused; gone once `wanted`
    /// shows or stops.
    previous: Option<Attempt>,
    /// The wallpaper refused last, when the output went back from it.
    refused: Option<Refused>,
}

#[derive(Debug, Clone)]
pub(super) struct Attempt {
    of: RefusalKey,
    state: State,
    failures: RestartBudget,
    launches: LaunchBudget,
    /// The one retry after the previous wallpaper was taken off is spent.
    retry_used: bool,
    sound: Sound,
}

#[derive(Debug, Clone)]
struct Refused {
    of: RefusalKey,
    stop: Stop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum State {
    Ready,
    /// The process failed; the next one starts at `until`.
    Paused {
        until: Instant,
    },
    Stopped(Stop),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Stop {
    pub(super) problem: Problem,
    pub(super) kind: StopKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StopKind {
    /// It could not be started. Any command that shows it tries again.
    Launch,
    /// The previous process or the first frame was late.
    TimedOut,
    /// Another try would fail the same way.
    Repeats,
}

/// The sound within one series of failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Sound {
    Normal,
    Failed(SoundFault),
    /// The series reached its limit: the wallpaper runs without sound.
    Silent(SoundFault),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SoundFault {
    pub(super) failures: u32,
    pub(super) last: String,
}

/// Where a refusal before the first frame leaves the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    WentBack,
    Stopped,
}

impl StopKind {
    /// Only `recover` or the user's choice of a wallpaper lifts it.
    pub(super) fn needs_recover(self) -> bool {
        !matches!(self, Self::Launch)
    }

    /// The next service of the same session keeps it.
    pub(super) fn outlives_service(self) -> bool {
        matches!(self, Self::Repeats)
    }
}

impl Attempt {
    fn new(of: RefusalKey) -> Self {
        Self {
            of,
            state: State::Ready,
            failures: RestartBudget::default(),
            launches: LaunchBudget::default(),
            retry_used: false,
            sound: Sound::Normal,
        }
    }

    /// The stop that only `recover` or the user's choice lifts.
    pub(super) fn waits_for_recover(&self) -> Option<&Stop> {
        match &self.state {
            State::Stopped(stop) if stop.kind.needs_recover() => Some(stop),
            State::Ready | State::Paused { .. } | State::Stopped(_) => None,
        }
    }

    fn stop(&mut self, kind: StopKind, problem: Problem) {
        self.state = State::Stopped(Stop { problem, kind });
    }
}

impl Attempts {
    pub(super) fn new(of: RefusalKey) -> Self {
        Self {
            wanted: Attempt::new(of),
            previous: None,
            refused: None,
        }
    }

    /// What is known about wallpaper `of` on this output.
    pub(super) fn state_of(&self, of: &RefusalKey) -> State {
        if self.wanted.of == *of {
            return self.wanted.state.clone();
        }
        if let Some(refused) = self.refused.as_ref().filter(|refused| refused.of == *of) {
            return State::Stopped(refused.stop.clone());
        }
        self.previous
            .as_ref()
            .filter(|previous| previous.of == *of)
            .map_or(State::Ready, |previous| previous.state.clone())
    }

    /// The user chose `of` for the output, the same wallpaper or another one,
    /// or asked for `recover`: a fresh try.
    pub(super) fn choose(&mut self, of: RefusalKey) {
        self.refused.take_if(|refused| refused.of == of);
        let chosen = Attempt::new(of);
        if self.wanted.of == chosen.of {
            self.wanted = chosen;
            return;
        }
        let left = std::mem::replace(&mut self.wanted, chosen);
        // A change that never settled is not what the output goes back to.
        self.previous.get_or_insert(left);
        self.previous
            .take_if(|previous| previous.of == self.wanted.of);
    }

    /// `start`: a fresh try, unless the wallpaper waits for `recover`.
    pub(super) fn start(&mut self) -> Result<(), &Stop> {
        if self.wanted.waits_for_recover().is_none() {
            self.wanted = Attempt::new(self.wanted.of.clone());
        }
        self.wanted.waits_for_recover().map_or(Ok(()), Err)
    }

    /// The user's `stop` ends a pause: nothing starts by itself any more.
    pub(super) fn stop(&mut self) {
        if matches!(self.wanted.state, State::Paused { .. }) {
            self.wanted.state = State::Ready;
        }
    }

    /// Takes a pause that is over: a process may start now.
    pub(super) fn resume(&mut self, now: Instant) -> bool {
        let due = matches!(self.wanted.state, State::Paused { until } if now >= until);
        if due {
            self.wanted.state = State::Ready;
        }
        due
    }

    /// Counts a launch no command asked for; `shows`: the output has a
    /// picture. `false`: not allowed, or the limit is reached and `limit` stops
    /// it.
    pub(super) fn launch(&mut self, now: Instant, shows: bool, limit: Problem) -> bool {
        if self.wanted.state != State::Ready {
            return false;
        }
        let admitted = self.wanted.launches.admit(now, shows);
        if !admitted {
            self.wanted.stop(StopKind::Launch, limit);
        }
        admitted
    }

    /// The wanted wallpaper cannot go on for a reason other than its process
    /// failing.
    pub(super) fn give_up(&mut self, kind: StopKind, problem: Problem) {
        self.wanted.stop(kind, problem);
        self.previous = None;
    }

    /// The process of the wanted wallpaper ended before its first frame.
    /// `returns`: the output can go back to the previous wallpaper.
    pub(super) fn refuse(&mut self, kind: StopKind, problem: Problem, returns: bool) -> Refusal {
        match self.previous.take().filter(|_| returns) {
            Some(previous) => {
                let failed = std::mem::replace(&mut self.wanted, previous);
                self.refused = Some(Refused {
                    of: failed.of,
                    stop: Stop { problem, kind },
                });
                Refusal::WentBack
            }
            None => {
                self.give_up(kind, problem);
                Refusal::Stopped
            }
        }
    }

    /// The previous wallpaper is off already and the wanted one failed before
    /// its first frame: one more try. `false`: it was spent.
    pub(super) fn retry(&mut self, now: Instant) -> bool {
        self.previous = None;
        let retry = !std::mem::replace(&mut self.wanted.retry_used, true);
        if retry {
            self.wanted.state = State::Paused { until: now };
        }
        retry
    }

    /// The process that answered for the wanted wallpaper failed, and its end
    /// is proven. `sound`: the fault of its sound that ended it.
    pub(super) fn fail(&mut self, now: Instant, problem: Problem, sound: Option<String>) {
        let wanted = &mut self.wanted;
        if matches!(wanted.state, State::Stopped(_)) {
            return;
        }
        if let Some(last) = sound {
            let failures = match &wanted.sound {
                Sound::Normal => 1,
                Sound::Failed(fault) | Sound::Silent(fault) => fault.failures.saturating_add(1),
            };
            if !matches!(wanted.sound, Sound::Silent(_)) {
                wanted.sound = Sound::Failed(SoundFault { failures, last });
            }
        }
        if let Some(delay) = wanted.failures.fail(now) {
            wanted.state = State::Paused { until: now + delay };
        } else if let Sound::Failed(fault) = &wanted.sound {
            // A picture without sound is better than an empty monitor.
            wanted.sound = Sound::Silent(fault.clone());
            wanted.failures.failures = 0;
            wanted.state = State::Paused { until: now };
        } else {
            wanted.stop(StopKind::Repeats, problem);
        }
    }

    /// The wanted wallpaper shows: the change is over.
    pub(super) fn show(&mut self) {
        self.previous = None;
        self.wanted.retry_used = false;
    }

    /// One observation of the wanted wallpaper's process.
    pub(super) fn observe(&mut self, running: bool, now: Instant) {
        let wanted = &mut self.wanted;
        wanted.failures.observe_running(running, now);
        if wanted.failures.failures == 0 && matches!(wanted.sound, Sound::Failed(_)) {
            wanted.sound = Sound::Normal;
        }
    }

    /// The user changed the volume: the sound is tried again.
    pub(super) fn sound_changed(&mut self) {
        self.wanted.sound = Sound::Normal;
    }

    /// When the pause ends.
    pub(super) fn resumes_at(&self) -> Option<Instant> {
        match self.wanted.state {
            State::Paused { until } => Some(until),
            State::Ready | State::Stopped(_) => None,
        }
    }
}

#[cfg(test)]
#[path = "../tests/manager/attempt.rs"]
mod tests;
