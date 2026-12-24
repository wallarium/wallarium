//! Whether an output may be given a process for its wallpaper, and why not.
//!
//! The record belongs to the output and is about one wallpaper: a refusal
//! stops that wallpaper, not the monitor. It changes only by the events below;
//! what holds a launch back for a moment (a process that still leaves, the
//! display, memory) is not recorded here.
//!
//! Every try has a number, and a process carries the number of the try it was
//! started for. What happens to a process concerns the record of that try and
//! no other: the end of one that was replaced says nothing about the wallpaper
//! that shows.
use std::time::Instant;

use wlr_control::protocol::Problem;

use super::topology::RefusalKey;
use crate::restart_policy::{LaunchBudget, RestartBudget};

/// The records of one output: never more than these three, whatever is tried.
#[derive(Debug, Clone)]
pub(super) struct Attempts {
    wanted: Attempt,
    /// What the output goes back to if `wanted` is refused; gone once `wanted`
    /// shows or stops.
    previous: Option<Attempt>,
    /// The wallpaper refused last, when the output went back from it.
    refused: Option<Refused>,
    next: u64,
}

#[derive(Debug, Clone)]
pub(super) struct Attempt {
    number: AttemptNumber,
    of: RefusalKey,
    state: State,
    progress: Progress,
    failures: RestartBudget,
    launches: LaunchBudget,
    /// The one retry after the previous wallpaper was taken off is spent.
    retry_used: bool,
    sound: Sound,
}

/// Which try of its output a process was started for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AttemptNumber(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Progress {
    /// No process was started for it.
    Untried,
    /// A process was, and its first frame is not here yet.
    Tried,
    Shown,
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
    /// Its first frame was late: another try may be in time.
    Late,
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

/// What the end of a process before its first frame means for its output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    /// The previous wallpaper is the wanted one again.
    WentBack,
    /// The wallpaper is stopped: there is nothing to go back to.
    Stopped,
    /// The wallpaper has shown before, or the process was not for the wanted
    /// one: no refusal of it.
    NotRefused,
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
    fn stop(&mut self, kind: StopKind, problem: Problem) {
        self.state = State::Stopped(Stop { problem, kind });
    }

    /// Its process failed at `now`.
    fn fail(&mut self, now: Instant, problem: Problem, sound: Option<String>) {
        if matches!(self.state, State::Stopped(_)) {
            return;
        }
        if let Some(last) = sound {
            let failures = match &self.sound {
                Sound::Normal => 1,
                Sound::Failed(fault) | Sound::Silent(fault) => fault.failures.saturating_add(1),
            };
            if !matches!(self.sound, Sound::Silent(_)) {
                self.sound = Sound::Failed(SoundFault { failures, last });
            }
        }
        if let Some(delay) = self.failures.fail(now) {
            self.state = State::Paused { until: now + delay };
        } else if let Sound::Failed(fault) = &self.sound
            && self.failures.window_allows(now)
        {
            // A picture without sound is better than an empty monitor.
            self.sound = Sound::Silent(fault.clone());
            self.failures.failures = 0;
            self.state = State::Paused { until: now };
        } else {
            self.stop(StopKind::Repeats, problem);
        }
    }

    /// Whether an output can go back to it: not while its own fate is open.
    fn is_settled(&self) -> bool {
        self.progress != Progress::Tried || matches!(self.state, State::Stopped(_))
    }
}

impl Attempts {
    pub(super) fn new(of: RefusalKey) -> Self {
        let mut next = 0;
        Self {
            wanted: Self::fresh(&mut next, of),
            previous: None,
            refused: None,
            next,
        }
    }

    fn fresh(next: &mut u64, of: RefusalKey) -> Attempt {
        *next += 1;
        Attempt {
            number: AttemptNumber(*next),
            of,
            state: State::Ready,
            progress: Progress::Untried,
            failures: RestartBudget::default(),
            launches: LaunchBudget::default(),
            retry_used: false,
            sound: Sound::Normal,
        }
    }

    /// Whether the wanted wallpaper may start.
    pub(super) fn state(&self) -> &State {
        &self.wanted.state
    }

    /// The stop of the wanted wallpaper that only `recover` or the user's
    /// choice lifts.
    pub(super) fn waits_for_recover(&self) -> Option<&Stop> {
        match &self.wanted.state {
            State::Stopped(stop) if stop.kind.needs_recover() => Some(stop),
            State::Ready | State::Paused { .. } | State::Stopped(_) => None,
        }
    }

    /// Why wallpaper `of` was refused here, whether it is still wanted or the
    /// output went back from it.
    pub(super) fn refused(&self, of: &RefusalKey) -> Option<&Stop> {
        match &self.wanted.state {
            State::Stopped(stop) if self.wanted.of == *of => Some(stop),
            _ => self
                .refused
                .as_ref()
                .filter(|refused| refused.of == *of)
                .map(|refused| &refused.stop),
        }
    }

    fn replace(&mut self, of: RefusalKey) {
        self.refused.take_if(|refused| refused.of == of);
        let chosen = Self::fresh(&mut self.next, of);
        let left = std::mem::replace(&mut self.wanted, chosen);
        if left.of == self.wanted.of {
            return;
        }
        if self.previous.is_none() && left.is_settled() {
            self.previous = Some(left);
        }
        self.previous
            .take_if(|previous| previous.of == self.wanted.of);
    }

    /// The user chose `of` for the output, the same wallpaper or another one,
    /// or asked for `recover`: a try with nothing held against it.
    pub(super) fn choose(&mut self, of: RefusalKey) {
        self.replace(of);
    }

    /// An edit left the output with `of`. Another recipe is another try, but the
    /// failures of the last hour stay: whoever edits a wallpaper that crashes
    /// does not restart it for ever.
    pub(super) fn edit(&mut self, of: RefusalKey, now: Instant) {
        if self.wanted.of == of {
            return;
        }
        let window = self.wanted.failures.recent.clone();
        let stop = match &self.wanted.state {
            State::Stopped(stop) if !self.wanted.failures.window_allows(now) => Some(stop.clone()),
            _ => None,
        };
        self.replace(of);
        self.wanted.failures.recent = window;
        if let Some(stop) = stop {
            self.wanted.state = State::Stopped(stop);
        }
    }

    /// `start`: another try, unless the wallpaper waits for `recover`. The
    /// failures of the last hour stay.
    pub(super) fn start(&mut self) -> Result<(), &Stop> {
        if self.waits_for_recover().is_none() {
            let window = self.wanted.failures.recent.clone();
            let progress = self.wanted.progress;
            self.wanted = Self::fresh(&mut self.next, self.wanted.of.clone());
            self.wanted.failures.recent = window;
            if progress == Progress::Shown {
                self.wanted.progress = progress;
            }
        }
        self.waits_for_recover().map_or(Ok(()), Err)
    }

    /// The user's `stop` ends a pause: nothing starts by itself any more. A
    /// change that is not over keeps what it can go back to.
    pub(super) fn stop(&mut self) {
        if matches!(self.wanted.state, State::Paused { .. }) {
            self.wanted.state = State::Ready;
        }
    }

    /// Takes a pause that is over: a process may start now.
    pub(super) fn resume(&mut self, now: Instant) -> bool {
        let due = self.resumes_at().is_some_and(|until| now >= until);
        if due {
            self.wanted.state = State::Ready;
        }
        due
    }

    /// A command starts the process this output shares with the one it is
    /// about: the pause ends with it, the count stays.
    pub(super) fn resume_with_neighbour(&mut self) {
        self.stop();
    }

    /// Counts a launch no command asked for. `shows`: the output has a picture.
    /// `false`: not now. Past the limit an empty output is stopped with
    /// `limit`; one with a picture just gets no further process.
    pub(super) fn launch(&mut self, now: Instant, shows: bool, limit: Problem) -> bool {
        if self.wanted.state != State::Ready {
            return false;
        }
        let admitted = self.wanted.launches.admit(now, shows);
        if !admitted {
            self.give_up(limit, shows);
        }
        admitted
    }

    /// A process is started for the wanted wallpaper; it carries the number.
    pub(super) fn begin(&mut self) -> AttemptNumber {
        if self.wanted.progress == Progress::Untried {
            self.wanted.progress = Progress::Tried;
        }
        self.wanted.number
    }

    /// The wanted wallpaper cannot be started: the launch failed, memory ran
    /// out, the process scopes are gone. A picture that shows stays as it is.
    pub(super) fn give_up(&mut self, problem: Problem, shows: bool) {
        if !shows {
            self.wanted.stop(StopKind::Launch, problem);
            self.previous = None;
        }
    }

    /// The process of try `number` ended before its first frame. A wallpaper
    /// that has shown is not refused: the caller counts a failure, or, while the
    /// output shows it elsewhere, nothing.
    pub(super) fn refuse(
        &mut self,
        number: AttemptNumber,
        kind: StopKind,
        problem: Problem,
    ) -> Refusal {
        if self.wanted.number != number || self.wanted.progress == Progress::Shown {
            return Refusal::NotRefused;
        }
        let Some(previous) = self.previous.take() else {
            self.wanted.stop(kind, problem);
            return Refusal::Stopped;
        };
        let failed = std::mem::replace(&mut self.wanted, previous);
        self.refused = Some(Refused {
            of: failed.of,
            stop: Stop { problem, kind },
        });
        Refusal::WentBack
    }

    /// The previous wallpaper is off already and the process of try `number`
    /// failed before its first frame: one more try. `false`: it was spent.
    pub(super) fn retry(&mut self, number: AttemptNumber, now: Instant) -> bool {
        if self.wanted.number != number {
            return false;
        }
        self.previous = None;
        let retry = !std::mem::replace(&mut self.wanted.retry_used, true);
        if retry {
            self.wanted.state = State::Paused { until: now };
        }
        retry
    }

    fn of_number(&mut self, number: AttemptNumber) -> Option<&mut Attempt> {
        std::iter::once(&mut self.wanted)
            .chain(&mut self.previous)
            .find(|attempt| attempt.number == number)
    }

    /// The process of try `number` failed, and its end is proven. `sound`: the
    /// fault of its sound that ended it. The previous wallpaper counts its own
    /// failure while the next one prepares.
    pub(super) fn fail(
        &mut self,
        number: AttemptNumber,
        now: Instant,
        problem: Problem,
        sound: Option<String>,
    ) {
        if let Some(attempt) = self.of_number(number) {
            attempt.fail(now, problem, sound);
        }
    }

    /// The first frame of try `number` is here: the change is over.
    pub(super) fn show(&mut self, number: AttemptNumber) {
        if self.wanted.number == number {
            self.previous = None;
            self.wanted.progress = Progress::Shown;
            self.wanted.retry_used = false;
        }
    }

    /// One observation of the process of try `number`.
    pub(super) fn observe(&mut self, number: AttemptNumber, running: bool, now: Instant) {
        let Some(attempt) = self.of_number(number) else {
            return;
        };
        attempt.failures.observe_running(running, now);
        if attempt.failures.failures == 0 && matches!(attempt.sound, Sound::Failed(_)) {
            attempt.sound = Sound::Normal;
        }
    }

    pub(super) fn sound(&self) -> &Sound {
        &self.wanted.sound
    }

    /// The user changed the volume: the next process tries the sound again.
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
