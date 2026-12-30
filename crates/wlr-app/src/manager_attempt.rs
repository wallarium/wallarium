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
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use anyhow::Result;
use wlr_control::protocol::{Problem, ProblemCode, ProcessRestart, RejectedCode, RestartState};
use wlr_host_env::clock::BootInstant;

#[cfg(test)]
use super::controller_audio::group_id;
use super::group_runtime::Launch;
use super::group_runtime::output_owners::Owner;
use super::rejection::Subject;
use super::topology::RefusalKey;
use super::topology_refusals::{FilesVersion, refusal_key};
use super::wallpapers::Generation;
use super::{Server, Stage};
use crate::config::Assignment;
use crate::restart_policy::{
    FAILURE_WINDOW, LaunchBudget, MAX_FAILURES, MAX_WINDOW_FAILURES, RestartBudget, STABLE_RUN,
    retry_delay,
};

/// The records of one output: never more than these two, whatever is tried.
#[derive(Debug, Clone)]
pub(super) struct Attempts {
    wanted: Attempt,
    /// What the output goes back to if `wanted` is refused; gone once `wanted`
    /// shows or stops.
    previous: Option<Attempt>,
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
    /// A Shared process for it came to nothing: the output runs separately.
    alone: bool,
    /// When its process last lost the graphics device.
    gpu_lost: Option<Instant>,
}

/// Which try of its output a process was started for. A later try has a greater one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct AttemptNumber(u64);

impl AttemptNumber {
    /// Of a process that was taken off the output: no try starts with it.
    pub(super) const NONE: Self = Self(0);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Progress {
    /// No process was started for it.
    Untried,
    /// A process was, and its first frame is not here yet.
    Tried,
    Shown,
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
    /// The failures reached their limit.
    Limit,
    /// The graphics device was lost twice while it ran, by its fault or not.
    /// The user's `start` tries again; the next loss stops it again.
    GpuLost,
}

/// What ended a process that showed a wallpaper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ProcessEnd {
    Failed,
    /// Its sound failed, and with it the process: what the sound said.
    Sound(String),
    CompositorLost,
    /// The graphics device was lost. `through_sleep`: by a process that lived
    /// through a sleep of the machine.
    GpuLost {
        through_sleep: bool,
    },
    GpuOutOfMemory,
}

/// When a process was started, by the clock that stops while the machine sleeps
/// and by the one that does not.
#[derive(Debug, Clone, Copy)]
pub(super) struct Started {
    awake: Instant,
    boot: BootInstant,
}

impl Started {
    pub(super) fn now() -> Self {
        Self {
            awake: Instant::now(),
            boot: BootInstant::now(),
        }
    }

    /// The same start, as if the machine had slept since it was switched on.
    #[cfg(test)]
    pub(super) fn test_before_a_sleep(self) -> Self {
        Self {
            boot: BootInstant::from_offset(Duration::ZERO),
            ..self
        }
    }

    /// The machine slept between `self` and `now`.
    pub(super) fn slept_until(self, now: Self) -> bool {
        // The clocks are read one after the other and drift apart by no more.
        const READING: Duration = Duration::from_secs(1);
        let awake = now.awake.saturating_duration_since(self.awake);
        now.boot.saturating_duration_since(self.boot) > awake + READING
    }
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

impl StopKind {
    /// How a wallpaper refused with `code` before its first frame stops.
    pub(super) fn of_refusal(code: RejectedCode) -> Self {
        match code {
            RejectedCode::ActivationTimeout => Self::Late,
            _ => Self::Repeats,
        }
    }

    /// The kind of a stop that an earlier service saved with `code`.
    fn of_saved(code: &ProblemCode) -> Self {
        match code {
            ProblemCode::GpuLost => Self::GpuLost,
            ProblemCode::RestartExhausted | ProblemCode::GpuOutOfMemory => Self::Limit,
            _ => Self::Repeats,
        }
    }

    /// Only `recover` or the user's choice of a wallpaper lifts it, `start`
    /// does not.
    pub(super) fn needs_recover(self) -> bool {
        !matches!(self, Self::Launch | Self::GpuLost)
    }

    /// The next service of the same session keeps it.
    pub(super) fn outlives_service(self) -> bool {
        matches!(self, Self::Repeats | Self::Limit | Self::GpuLost)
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
            self.stop(StopKind::Limit, problem);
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
            alone: false,
            gpu_lost: None,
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

    /// The stop the next service of this session keeps.
    pub(super) fn saved_stop(&self) -> Option<&Problem> {
        match &self.wanted.state {
            State::Stopped(stop) if stop.kind.outlives_service() => Some(&stop.problem),
            State::Ready | State::Paused { .. } | State::Stopped(_) => None,
        }
    }

    /// The records a new service starts with: the saved `stops` of the wallpapers
    /// that are still `desired`.
    pub(super) fn restored(
        desired: &BTreeMap<String, Assignment>,
        stops: Vec<(String, Problem)>,
    ) -> BTreeMap<String, Self> {
        let mut records = BTreeMap::new();
        for (name, problem) in stops {
            if let Some(wanted) = desired.get(&name) {
                let mut attempts = Self::new(refusal_key(wanted));
                attempts.halt(StopKind::of_saved(&problem.code), problem);
                records.insert(name, attempts);
            }
        }
        records
    }

    /// The output has `of` again after the wanted wallpaper was refused: with
    /// the record it had, or a fresh one if that is gone.
    pub(super) fn go_back(&mut self, of: RefusalKey) {
        self.wanted = self
            .previous
            .take()
            .filter(|previous| previous.of == of)
            .unwrap_or_else(|| Self::fresh(&mut self.next, of));
    }

    fn replace(&mut self, of: RefusalKey) {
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

    /// A person asked for a change: the launches in a row count from here. What failed
    /// in the last hour stays.
    pub(super) fn asked_anew(&mut self) {
        self.wanted.launches = LaunchBudget::default();
    }

    /// An edit left the output with `of`. Another recipe is another try, but the
    /// failures of the last hour stay: whoever edits a wallpaper that crashes
    /// does not restart it for ever.
    pub(super) fn edit(&mut self, of: RefusalKey, now: Instant) {
        if self.wanted.of == of {
            return;
        }
        let window = self.wanted.failures.recent.clone();
        let gpu_lost = self.wanted.gpu_lost;
        let stop = match &self.wanted.state {
            State::Stopped(stop) if !self.wanted.failures.window_allows(now) => Some(stop.clone()),
            _ => None,
        };
        self.replace(of);
        self.wanted.failures.recent = window;
        self.wanted.gpu_lost = gpu_lost;
        if let Some(stop) = stop {
            self.wanted.state = State::Stopped(stop);
        }
    }

    /// `start`: another try, unless the wallpaper waits for `recover`. The
    /// failures of the last hour stay.
    pub(super) fn start(&mut self) {
        if self.waits_for_recover().is_none() {
            let window = self.wanted.failures.recent.clone();
            let progress = self.wanted.progress;
            let gpu_lost = self.wanted.gpu_lost;
            self.wanted = Self::fresh(&mut self.next, self.wanted.of.clone());
            self.wanted.failures.recent = window;
            self.wanted.gpu_lost = gpu_lost;
            if progress == Progress::Shown {
                self.wanted.progress = progress;
            }
        }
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
        let showed = shows || self.has_shown();
        let admitted = self.wanted.launches.admit(now, showed);
        if !admitted && !shows {
            self.stop_launching(limit);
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
    /// out, the process scopes are gone. While the output shows a picture that
    /// counts as a failure: it stays, and the next try waits.
    pub(super) fn give_up(&mut self, problem: Problem, shows: bool, now: Instant) {
        if shows {
            self.wanted.fail(now, problem, None);
        } else {
            self.stop_launching(problem);
        }
    }

    fn stop_launching(&mut self, problem: Problem) {
        self.halt(StopKind::Launch, problem);
    }

    /// The wanted wallpaper gets no further process, whatever it did so far.
    pub(super) fn halt(&mut self, kind: StopKind, problem: Problem) {
        self.wanted.stop(kind, problem);
        self.previous = None;
    }

    /// A Shared process of try `number` failed or was late: until the next try
    /// the output runs separately, whatever the plan could merge.
    pub(super) fn part(&mut self, number: AttemptNumber) {
        if self.wanted.number == number {
            self.wanted.alone = true;
        }
    }

    pub(super) fn runs_alone(&self) -> bool {
        self.wanted.alone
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

    /// The process of try `number` lost the graphics device, which every process
    /// on that device then loses. One more try; a second loss within the hour
    /// stops the wallpaper: a minute of picture does not forgive it. A driver can
    /// lose the device at every wake-up: a loss of a process that lived `through`
    /// a `sleep` is an ordinary failure and not one of the two. `failed` tells of
    /// one loss, `stopped` of the stop.
    pub(super) fn lose_gpu(
        &mut self,
        number: AttemptNumber,
        now: Instant,
        through_sleep: bool,
        failed: Problem,
        stopped: Problem,
    ) {
        let Some(attempt) = self.of_number(number) else {
            return;
        };
        let again = !through_sleep
            && attempt
                .gpu_lost
                .replace(now)
                .is_some_and(|at| now.saturating_duration_since(at) <= FAILURE_WINDOW);
        if again {
            attempt.stop(StopKind::GpuLost, stopped);
        } else {
            attempt.fail(now, failed, None);
        }
    }

    /// The process of try `number` that showed is gone while another one of the
    /// same try prepares: the failure counts, but holds nothing back.
    pub(super) fn fail_beside_successor(&mut self, number: AttemptNumber, now: Instant) {
        if let Some(attempt) = self.of_number(number) {
            attempt.failures.fail(now);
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

    /// The failures in a row and within the hour.
    pub(super) fn failures(&self) -> (u8, usize) {
        let failures = &self.wanted.failures;
        (failures.failures, failures.recent.len())
    }

    /// Since when its process runs without interruption.
    pub(super) fn running_since(&self) -> Option<Instant> {
        self.wanted.failures.running_since
    }

    /// The wanted wallpaper, with the version of its files at the choice.
    pub(super) fn wanted_key(&self) -> &RefusalKey {
        &self.wanted.of
    }

    /// The try that a new process would get, or the running one has.
    pub(super) fn number(&self) -> AttemptNumber {
        self.wanted.number
    }

    /// Some process showed it.
    pub(super) fn has_shown(&self) -> bool {
        self.wanted.progress == Progress::Shown
    }

    /// The one retry after the previous wallpaper went is under way.
    pub(super) fn retry_armed(&self) -> bool {
        self.wanted.retry_used
            && self.wanted.progress != Progress::Shown
            && !matches!(self.wanted.state, State::Stopped(_))
    }

    /// When the pause ends.
    pub(super) fn resumes_at(&self) -> Option<Instant> {
        match self.wanted.state {
            State::Paused { until } => Some(until),
            State::Ready | State::Stopped(_) => None,
        }
    }
}

/// What an accepted command asks of the outputs it is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asked {
    /// These wallpapers, the same ones or others.
    Choice,
    Recover,
    /// A document or a setting: a try only where the wallpaper became another.
    Edit,
    /// These outputs by name: whoever presses it wants another try.
    Start,
    /// Whatever is off and may start.
    StartAll,
}

impl Server {
    /// The accepted command `asked` for the wallpapers the `named` outputs have
    /// now instead of `previous`. The other `touched` ones share a process with
    /// them and start with it.
    pub(super) fn follow_command(
        &mut self,
        named: &BTreeSet<String>,
        touched: &BTreeSet<String>,
        previous: &BTreeMap<String, Assignment>,
        asked: Asked,
        chosen: &BTreeSet<String>,
    ) {
        #[cfg(test)]
        self.test_bind_tries();
        let now = Instant::now();
        // An edit of a wallpaper that a person has started is still that start.
        let mut started: Vec<String> = named
            .iter()
            .filter(|name| {
                asked != Asked::Edit || chosen.contains(*name) || self.started_by_a_person(name)
            })
            .cloned()
            .collect();
        for name in named {
            self.restore_sound(name);
            if matches!(asked, Asked::Start | Asked::StartAll) {
                // Whoever starts a wallpaper gives the process before it time.
                self.answer_recovery(name);
            }
            if asked == Asked::Choice || chosen.contains(name) {
                self.reread_files(name);
            }
        }
        for name in touched {
            let Some(wanted) = self.desired.get(name) else {
                self.forget_attempts(name);
                continue;
            };
            let changed = previous.get(name) != Some(wanted);
            let Some(attempts) = self.attempts.get_mut(name) else {
                let of = refusal_key(wanted);
                self.attempts.insert(name.clone(), Attempts::new(of));
                continue;
            };
            let asked = if chosen.contains(name) {
                Asked::Choice
            } else {
                asked
            };
            let before = attempts.number();
            match asked {
                _ if !named.contains(name) => attempts.resume_with_neighbour(),
                Asked::Choice | Asked::Recover => attempts.choose(refusal_key(wanted)),
                Asked::Start if attempts.waits_for_recover().is_some() => {
                    attempts.choose(refusal_key(wanted));
                }
                // One that waits for `recover` keeps its stop: the change ends
                // with that reason.
                Asked::Start | Asked::StartAll => attempts.start(),
                Asked::Edit if changed => attempts.edit(refusal_key(wanted), now),
                Asked::Edit => attempts.resume_with_neighbour(),
            }
            if attempts.number() != before
                && let Some(output) = self.state.outputs.get_mut(name)
            {
                output.failure_before = output.last_failure.clone();
            }
        }
        started.retain(|name| self.desired.contains_key(name));
        self.ask_the_keeper(started);
        // What shows already answers for this command.
        self.adopt_showing_processes();
    }

    /// The record of `name`; an output without a wallpaper has none.
    pub(super) fn attempts_of(&mut self, name: &str) -> Option<&mut Attempts> {
        let wanted = self.desired.get(name)?;
        Some(
            self.attempts
                .entry(name.to_owned())
                .or_insert_with(|| Attempts::new(refusal_key(wanted))),
        )
    }

    /// Why the launches of `name` are stopped until `recover` or a choice.
    pub(super) fn launch_stop(&self, name: &str) -> Option<&Problem> {
        let stop = self.attempts.get(name)?.waits_for_recover()?;
        Some(&stop.problem)
    }

    /// The launches of `name` are stopped: `code` names the cause (decision
    /// `protocol/status-error-codes`), `reason` is its diagnostic.
    pub(super) fn stop_launches(
        &mut self,
        name: &str,
        kind: StopKind,
        code: ProblemCode,
        reason: &str,
    ) -> Result<()> {
        let problem = crate::manager::problem(code.clone(), reason);
        if let Some(attempts) = self.attempts_of(name) {
            attempts.halt(kind, problem);
            self.store_owed = true;
        }
        self.state.failed(name, code, reason)
    }

    /// The launches of `name` were stopped before.
    #[cfg(test)]
    pub(super) fn test_stop(&mut self, name: &str, code: ProblemCode, reason: &str) -> Result<()> {
        self.state.cancel(name);
        self.stop_launches(name, StopKind::Repeats, code, reason)
    }

    /// The processes a test put there without tries run for the present ones.
    #[cfg(test)]
    pub(super) fn test_bind_tries(&mut self) {
        let names: Vec<String> = self.desired.keys().cloned().collect();
        for name in names {
            let _ = self.attempts_of(&name);
        }
        let planned = self
            .desired_edit()
            .groups
            .into_iter()
            .map(|group| (format!("@shared:{}", group.id), group.members))
            .collect();
        self.recovery.test_bind_tries(
            &self.attempts,
            &self.groups,
            &self.group_candidates,
            &planned,
        );
    }

    /// No output waits for `recover` or a choice because of its wallpaper.
    #[cfg(test)]
    pub(super) fn nothing_stopped(&self) -> bool {
        let mut records = self.attempts.values();
        records.all(|attempts| attempts.waits_for_recover().is_none())
    }

    /// The process of `name` could not be started.
    pub(super) fn launch_failed(&mut self, name: &str, reason: &str) -> Result<()> {
        let shows = self.owners(name).showing.is_some();
        let problem = crate::manager::problem(ProblemCode::LaunchFailed, reason);
        if let Some(attempts) = self.attempts_of(name) {
            attempts.give_up(problem, shows, Instant::now());
        }
        self.state.failed(name, ProblemCode::LaunchFailed, reason)
    }

    /// The next process for the outputs `names` starts without sound: it failed
    /// for each of them until the limit (decision
    /// `groups/exhausted-sound-failures-start-silent`).
    pub(super) fn silent_for<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> bool {
        let mut names = names.into_iter().peekable();
        names.peek().is_some() && names.all(|name| self.sound_fault(name).is_some())
    }

    /// Why the wallpaper of `name` runs without sound.
    pub(super) fn sound_fault(&self, name: &str) -> Option<&SoundFault> {
        match self.attempts.get(name)?.sound() {
            Sound::Silent(fault) => Some(fault),
            Sound::Normal | Sound::Failed(_) => None,
        }
    }

    /// The user stopped `name`: nothing starts there by itself any more.
    pub(super) fn end_pause(&mut self, name: &str) {
        if let Some(attempts) = self.attempts.get_mut(name) {
            attempts.stop();
        }
    }
}

/// The restarts the manager does by itself.
impl Server {
    /// Process `request` of `name` failed after the previous wallpaper was taken off:
    /// one more try, once every process before it is proven gone (decision
    /// `manager/retry-once-after-destructive-retirement`). `false`: it was spent, or
    /// another try is wanted since.
    pub(super) fn arm_retry(&mut self, request: u64, name: &str) -> bool {
        let Some(number) = self.try_of(request, name) else {
            return false;
        };
        self.attempts_of(name)
            .is_some_and(|attempts| attempts.retry(number, Instant::now()))
    }

    /// Another try of `name` is wanted since process `request` was started: how it
    /// ends says nothing about what is wanted now (decision
    /// `manager/given-up-choice-is-undone`).
    pub(super) fn runs_an_earlier_try(&self, request: u64, name: &str) -> bool {
        let wanted = self.attempts.get(name).map(Attempts::number);
        self.try_of(request, name)
            .zip(wanted)
            .is_some_and(|(number, wanted)| number < wanted)
    }

    /// Process `request` of `name` failed: the last failure of the output. That of an
    /// earlier try is told until the wanted wallpaper shows.
    pub(super) fn record_failure(
        &mut self,
        request: u64,
        name: &str,
        code: ProblemCode,
        reason: &str,
    ) -> Result<()> {
        self.state.failed(name, code, reason)?;
        if self.runs_an_earlier_try(request, name)
            && let Some(output) = self.state.outputs.get_mut(name)
        {
            output.failure_before = output.last_failure.clone();
            self.store_owed = true;
        }
        Ok(())
    }

    /// The wanted wallpaper of `name` shows. `true`: by the one retry.
    pub(super) fn wallpaper_shown(&mut self, name: &str) -> bool {
        let Some(attempts) = self.attempts_of(name) else {
            return false;
        };
        let retried = attempts.retry_armed();
        let first = !attempts.has_shown() && attempts.failures().0 == 0;
        attempts.show(attempts.number());
        if first && let Some(output) = self.state.outputs.get_mut(name) {
            let before = output.failure_before.take();
            output
                .last_failure
                .take_if(|last| before.as_ref() == Some(last));
        }
        retried
    }

    pub(super) fn retry_armed(&self, name: &str) -> bool {
        self.attempts.get(name).is_some_and(Attempts::retry_armed)
    }

    /// The process of `name` ended by itself, and its end is proven.
    pub(super) fn process_failed(
        &mut self,
        name: &str,
        number: AttemptNumber,
        end: ProcessEnd,
        now: Instant,
    ) {
        let replaced = matches!(
            self.owners(name).preparing,
            Some(Owner::Independent { .. } | Owner::Member { .. })
        );
        let Some(wanted) = self.desired.get(name) else {
            return;
        };
        let project = wanted.project.display().to_string();
        let Some(attempts) = self.attempts_of(name) else {
            return;
        };
        if replaced && attempts.number() == number {
            // Another process of the same try prepares already.
            attempts.fail_beside_successor(number, now);
            return;
        }
        let stopped = attempts.waits_for_recover().is_some();
        let limit = |failures: u8, window: usize| {
            let what = match end {
                ProcessEnd::Failed | ProcessEnd::Sound(_) | ProcessEnd::GpuLost { .. } => "failed",
                ProcessEnd::CompositorLost => "lost its compositor",
                ProcessEnd::GpuOutOfMemory => "ran out of video memory or failed",
            };
            format!(
                "automatic restart stopped: the process of project {project} {what} {failures} times in a row ({window} within an hour); run `manager recover` to start it again"
            )
        };
        let (failures, window) = attempts.failures();
        let reason = limit(failures.saturating_add(1), window + 1);
        // Out of video memory the cause says more than the limit does.
        let code = match end {
            ProcessEnd::GpuOutOfMemory => ProblemCode::GpuOutOfMemory,
            _ => ProblemCode::RestartExhausted,
        };
        let problem = crate::manager::problem(code, &reason);
        if let ProcessEnd::GpuLost { through_sleep } = end {
            let reason = "the graphics device was lost twice within an hour while this wallpaper ran; `manager start` starts it again";
            let lost = crate::manager::problem(ProblemCode::GpuLost, reason);
            attempts.lose_gpu(number, now, through_sleep, problem, lost.clone());
            let stopped = matches!(
                attempts.state(),
                State::Stopped(stop) if stop.kind == StopKind::GpuLost
            );
            if stopped {
                eprintln!("manager output {name}: {reason}");
                if let Some(output) = self.state.outputs.get_mut(name) {
                    output.last_failure = Some(lost);
                }
                self.end_owed_change(name, reason);
                return;
            }
        } else {
            let sound = match end {
                ProcessEnd::Sound(reason) => Some(reason),
                _ => None,
            };
            let sounded = !matches!(attempts.sound(), Sound::Silent(_));
            attempts.fail(number, now, problem, sound);
            if sounded && let Sound::Silent(fault) = attempts.sound() {
                eprintln!(
                    "manager output {name}: sound failed {} times; running without sound: {}",
                    fault.failures, fault.last
                );
            }
        }
        let Some(attempts) = self.attempts.get(name) else {
            return;
        };
        if !stopped && attempts.waits_for_recover().is_some() {
            eprintln!("manager output {name}: {reason}");
            self.end_owed_change(name, &reason);
        }
    }

    /// No restart follows by itself: `name` waits for `recover`. The last
    /// failure stays beside the reason, and an owed change ends here.
    pub(super) fn stop_restarts(&mut self, name: &str, code: ProblemCode, reason: &str) {
        if let Some(attempts) = self.attempts_of(name) {
            attempts.halt(StopKind::Repeats, crate::manager::problem(code, reason));
        }
        self.end_owed_change(name, reason);
    }

    /// The one retry of `name` does not follow a cleanup nobody confirmed.
    pub(super) fn stop_armed_retry(&mut self, name: &str) {
        if self.retry_armed(name) {
            let reason = super::owned_scope::RETRY_CLEANUP_UNCONFIRMED;
            eprintln!("manager output {name}: {reason}");
            self.stop_restarts(name, ProblemCode::RestartBlocked, reason);
        }
    }

    fn end_owed_change(&mut self, name: &str, reason: &str) {
        self.store_owed = true;
        self.fail_outputs(&[name.to_owned()], RejectedCode::RecoveryRequired, reason);
    }

    /// The process of the wanted wallpaper of `name` failed by itself and is not
    /// proven gone yet.
    fn ending(&self, name: &str) -> bool {
        let wanted = self
            .attempts
            .get(name)
            .map_or(Some(AttemptNumber(1)), |attempts| Some(attempts.number()));
        self.recovery.failing().any(|request| {
            let number = self.try_of(request, name);
            number.is_some() && number == wanted
        })
    }

    /// The try of `name` that process `request` runs for.
    pub(super) fn try_of(&self, request: u64, name: &str) -> Option<AttemptNumber> {
        #[cfg(test)]
        if let Some(owner) = self.recovery.test_owner_without_tries(request) {
            let holds = owner == name || self.root_holds(request, name);
            let wanted = self.attempts.get(name).map(Attempts::number);
            return holds.then(|| wanted.unwrap_or(AttemptNumber(1)));
        }
        self.recovery.try_of(request, name)
    }

    /// Process `request` starts for the wallpapers `names` want now.
    pub(super) fn begin_tries(&mut self, request: u64, names: &[String]) {
        let tries = names
            .iter()
            .filter_map(|name| Some((name.clone(), self.attempts_of(name)?.begin())))
            .collect();
        self.recovery.begin_tries(request, tries);
        self.desktop_is_tried();
    }

    /// A command can leave the process of an output running: nothing changed for
    /// it, the change was applied live, or it was rejected. The process answers
    /// for the try of that command from then on (decision
    /// `manager/kept-process-holds-the-intent`).
    pub(super) fn adopt_showing_processes(&mut self) {
        let names: Vec<String> = self.enabled.iter().cloned().collect();
        for name in names {
            let Some(number) = self.attempts_of(&name).map(|attempts| attempts.number()) else {
                continue;
            };
            if let Some(request) = self.showing_request(&name) {
                self.recovery.adopt_try(request, &name, number);
                // The one place that learns of the first frame of a try, whether
                // its process is separate or shared.
                let shown = self.attempts.get(&name).is_some_and(Attempts::has_shown);
                if !shown {
                    self.wallpaper_shown(&name);
                }
            } else if let Some(request) = self.serving_request(&name) {
                self.recovery.adopt_try(request, &name, number);
            }
        }
    }

    /// The process of the wanted try failed before its first frame on `name` and there
    /// is nothing to go back to. A wallpaper that has shown only fails once more,
    /// and `shared`: runs separately until its next try.
    pub(super) fn refuse_try(
        &mut self,
        name: &str,
        shared: bool,
        kind: StopKind,
        failure: Problem,
    ) {
        let Some(attempts) = self.attempts_of(name) else {
            return;
        };
        if !attempts.has_shown() {
            self.refuse_launches(name, kind, failure);
            return;
        }
        let number = attempts.number();
        if shared {
            attempts.part(number);
        }
        self.process_failed(name, number, ProcessEnd::Failed, Instant::now());
        if self.owners(name).showing.is_none()
            && let Some(output) = self.state.outputs.get_mut(name)
        {
            output.last_failure = Some(failure);
        }
    }

    /// The process that shows the wanted wallpaper of `name` and is to be replaced
    /// for a command: to read changed files, or to bring the sound back.
    fn outdated_process(&self, name: &str) -> Option<Generation> {
        let (generation, worker) = self.process_of_the_wanted_picture(name)?;
        let asked =
            worker.files_changed || (worker.sound_rebuild && worker.wallpaper_sound_disabled());
        asked.then_some(generation)
    }

    /// `name` shows the wanted assignment, whatever its sound is.
    pub(super) fn shows_the_wanted_assignment(&self, name: &str) -> bool {
        self.process_of_the_wanted_picture(name).is_some()
    }

    fn process_of_the_wanted_picture(&self, name: &str) -> Option<(Generation, &super::Worker)> {
        let wanted = self.desired.get(name)?;
        match self.owners(name).showing? {
            Owner::Independent { ticket, .. } => {
                let shown = self.state.outputs.get(name)?.confirmed.as_ref();
                let worker = self.active.get(name)?;
                (shown == Some(wanted) && worker.ticket == ticket)
                    .then(|| (Generation::Active(name.to_owned()), worker))
            }
            Owner::Member { id, .. } => {
                let group = self.groups.get(id)?;
                group
                    .shown_members()
                    .any(|(output, shown)| output == name && shown == wanted)
                    .then(|| (Generation::Group(id.to_owned()), &group.worker))
            }
        }
    }

    pub(super) fn replaces_its_own_picture(&self, name: &str) -> bool {
        self.outdated_process(name).is_some()
    }

    /// Another process of the wallpaper that `names` still show came to nothing.
    /// The pictures stay, and nothing more is asked of their processes. Returns
    /// the others of `names`: no such process shows there.
    pub(super) fn keep_what_shows<'a>(&mut self, names: &'a [String]) -> Vec<&'a String> {
        // One process can show several of them: judge all before it is touched.
        let mut others = Vec::new();
        let mut kept = Vec::new();
        for name in names {
            match self.outdated_process(name) {
                Some(generation) => kept.push(generation),
                None => others.push(name),
            }
        }
        for generation in kept {
            if let Some(worker) = self.live_sound_worker_mut(&generation) {
                worker.files_changed = false;
                worker.sound_rebuild = false;
            }
        }
        others
    }

    /// The outputs that run separately until their next try.
    pub(super) fn alone(&self) -> impl Iterator<Item = &String> {
        self.attempts
            .iter()
            .filter(|(_, attempts)| attempts.runs_alone())
            .map(|(name, _)| name)
    }

    /// The wallpaper of `name` is not wanted any more.
    pub(super) fn forget_attempts(&mut self, name: &str) {
        self.attempts.remove(name);
        self.recovery.forget_tries(name);
    }

    /// The manager starts the wallpaper of `name` again by itself: its failed
    /// process is ending, or the pause runs.
    pub(super) fn restart_pending(&self, name: &str) -> bool {
        let Some(attempts) = self.attempts.get(name) else {
            return self.enabled.contains(name) && self.ending(name);
        };
        self.enabled.contains(name)
            && !matches!(attempts.state(), State::Stopped(_))
            && (attempts.resumes_at().is_some() || self.ending(name))
    }

    /// The wallpaper of `name` failed before its first frame and nothing is left
    /// to go back to: a restart would repeat it.
    pub(super) fn refuse_launches(&mut self, name: &str, kind: StopKind, failure: Problem) {
        let reason = failure.message.as_deref().unwrap_or("no reason given");
        let stop = crate::manager::problem(
            ProblemCode::RestartBlocked,
            &format!("not started again: {reason}; run `manager recover` to try once more"),
        );
        if let Some(attempts) = self.attempts_of(name) {
            attempts.halt(kind, stop);
        }
        if let Some(output) = self.state.outputs.get_mut(name) {
            output.last_failure = Some(failure);
        }
        self.store_owed = true;
    }

    /// Lets the wallpapers start whose pause is over. The outputs of a Shared process
    /// start together, at the last of their times.
    pub(super) fn resume_restarts(&mut self, now: Instant) {
        if self.launches_wait_for_display() {
            return;
        }
        let paused = |server: &Self, name: &str| {
            let until = server.attempts.get(name)?.resumes_at()?;
            server.enabled.contains(name).then_some(until)
        };
        let due: Vec<String> = self
            .attempts
            .keys()
            .filter(|name| paused(self, name).is_some_and(|until| now >= until))
            .cloned()
            .collect();
        for name in due {
            if let Some(id) = self.desired_group_of(&name) {
                let peers = self.subject_outputs(&Subject::Group(id));
                let waits = |peer: &String| paused(self, peer).is_some_and(|until| now < until);
                if peers.iter().any(waits) {
                    continue;
                }
            }
            if let Some(attempts) = self.attempts.get_mut(&name) {
                attempts.resume(now);
            }
            if let Err(error) = self.recovery.require_restart_capability()
                && !self.owners(&name).has_process()
            {
                let reason = format!("{error:#}");
                if let Err(error) = self.launch_failed(&name, &reason) {
                    eprintln!("manager output {name}: recording the failed restart: {error:#}");
                }
                self.fail_outputs(&[name], RejectedCode::ActivationFailed, &reason);
                continue;
            }
            eprintln!("manager output {name}: automatic restart");
        }
    }

    /// The process that `name` shares or has alone runs and shows its wallpaper.
    pub(super) fn output_running(&self, name: &str) -> bool {
        match self.desired_group_of(name) {
            Some(id) => self.group_running(&format!("@shared:{id}")),
            None => self
                .active
                .get(name)
                .is_some_and(|worker| worker.stage == Stage::Active),
        }
    }

    /// Whether the record of `name` lets a process start now.
    pub(super) fn may_start(&self, name: &str) -> bool {
        let ready = self
            .attempts
            .get(name)
            .is_none_or(|attempts| *attempts.state() == State::Ready);
        ready && !self.ending(name) && self.held_by_the_desktop(name).is_none()
    }

    /// How an accepted change of `name` ends that starts nothing: the wallpaper is
    /// stopped, and the change was no new try of it. It follows from the record,
    /// whatever has happened or will.
    pub(super) fn outcome_of_stop(&self, name: &str) -> Option<(RejectedCode, String)> {
        if let Some(held) = self.held_by_the_desktop(name) {
            return Some((
                RejectedCode::ActivationFailed,
                held.message.clone().unwrap_or_default(),
            ));
        }
        let State::Stopped(stop) = self.attempts.get(name)?.state() else {
            return None;
        };
        let code = if stop.kind.needs_recover() {
            RejectedCode::RecoveryRequired
        } else {
            RejectedCode::ActivationFailed
        };
        let reason = stop.problem.message.clone();
        Some((
            code,
            reason.unwrap_or_else(|| "its launches are stopped".into()),
        ))
    }

    /// The output whose restart `name` waits for, to start one Shared process
    /// with it. Nothing shows on `name`, and nothing else is the matter with it.
    pub(super) fn waited_peer(&self, name: &str) -> Option<String> {
        if !self.enabled.contains(name) || !self.may_start(name) {
            return None;
        }
        let owners = self.owners(name);
        if owners.has_process() {
            return None;
        }
        let id = self.desired_group_of(name)?;
        self.desired_outputs_of(&id)
            .into_iter()
            .find(|peer| peer != name && self.restart_pending(peer))
    }

    /// A launch is owed that no event has to come for first: its outputs are
    /// connected and a display is there.
    pub(super) fn launch_can_start_unasked(&self) -> bool {
        !self.launches_wait_for_display()
            && self.launches().iter().any(|launch| match launch {
                Launch::Output(name) => !self.output_absent(name),
                Launch::Group(id) => {
                    let names = self.desired_outputs_of(id);
                    names.iter().any(|name| !self.output_absent(name))
                }
            })
    }

    /// Nothing starts for `name` until a command: its launches are stopped, the
    /// end of its last process is in doubt, or the desktop holds all wallpapers.
    pub(super) fn launch_blocked(&self, name: &str) -> bool {
        self.output_requires_recovery(name)
            || self.held_by_the_desktop(name).is_some()
            || self
                .attempts
                .get(name)
                .is_some_and(|attempts| matches!(attempts.state(), State::Stopped(_)))
    }

    /// The user chose the wallpaper of `name` again. A process that read other
    /// files of it than there are now is replaced.
    fn reread_files(&mut self, name: &str) {
        let Some(wanted) = self.desired.get(name) else {
            return;
        };
        let now = FilesVersion::of(wanted);
        let groups = self
            .groups
            .values_mut()
            .chain(self.group_candidates.values_mut())
            .filter(|group| group.has_output(name))
            .map(|group| &mut group.worker);
        let workers = self
            .active
            .get_mut(name)
            .into_iter()
            .chain(self.candidates.get_mut(name));
        for worker in workers.chain(groups) {
            worker.files_changed |= worker
                .launched
                .files
                .as_ref()
                .is_some_and(|read| read.is_outdated(&now));
        }
    }

    /// The sound of what shows on `name` failed and was taken off. A command
    /// about the output brings it back with another process.
    fn restore_sound(&mut self, name: &str) {
        if let Some(attempts) = self.attempts.get_mut(name) {
            attempts.sound_changed();
        }
        if let Some(worker) = self
            .active
            .get_mut(name)
            .filter(|worker| worker.wallpaper_sound_disabled())
        {
            worker.sound_rebuild = true;
        }
        let group = self.live_member(name).map(|(id, _)| id);
        if let Some(id) = group
            && let Some(group) = self.groups.get_mut(&id)
            && group.worker.wallpaper_sound_disabled()
        {
            group.worker.sound_rebuild = true;
        }
    }

    /// A stable run forgives the failures in a row (decision
    /// `groups/unified-restart-backoff-policy`).
    pub(super) fn observe_running_outputs(&mut self, now: Instant) {
        let running: BTreeSet<String> = self
            .attempts
            .iter()
            .filter(|(name, _)| {
                (self.failure_is_told(name) || self.last_shown_is_open(name))
                    && self.output_running(name)
            })
            .map(|(name, _)| name.clone())
            .collect();
        for (name, attempts) in &mut self.attempts {
            attempts.observe(attempts.number(), running.contains(name), now);
            let well = attempts
                .running_since()
                .is_some_and(|since| now.saturating_duration_since(since) >= STABLE_RUN);
            if running.contains(name)
                && well
                && let Some(output) = self.state.outputs.get_mut(name)
            {
                // It has run well since, whichever process failed: that is over,
                // for the next service too.
                self.store_owed |= output.last_failure.take().is_some();
            }
        }
        self.note_last_shown(now);
    }

    /// Something of the past is still told of `name`: failures in a row, or the
    /// last failure, which can be of the process before the one that shows.
    pub(super) fn failure_is_told(&self, name: &str) -> bool {
        let counted = self
            .attempts
            .get(name)
            .map(|attempts| attempts.failures().0);
        let output = self.state.outputs.get(name);
        counted.is_some_and(|failures| failures > 0)
            || output.is_some_and(|output| output.last_failure.is_some())
    }

    /// The restart of the wallpaper of `name` for the typed status; `None` while
    /// nothing failed since the last stable run. The same for a separate process
    /// and a Shared one.
    pub(super) fn restart_status(&self, name: &str) -> Option<ProcessRestart> {
        if let Some(peer) = self.waited_peer(name) {
            // They start together: what holds the peer back holds this one.
            let mut restart = self.restart_status(&peer)?;
            let (code, why) = match restart.reason.take() {
                Some(problem) => (problem.code, problem.message.unwrap_or_default()),
                None => (ProblemCode::ProcessExited, String::new()),
            };
            let reason = format!("waits for output {peer}, which shares its process: {why}");
            restart.reason = Some(crate::manager::problem(code, &reason));
            return Some(restart);
        }
        let wanted = self.desired.get(name)?;
        let attempts = self.attempts.get(name);
        let (failures, window) = attempts.map_or((0, 0), Attempts::failures);
        let doubt = self.standing_doubt(name).map(|doubt| doubt.problem.clone());
        let last_failure = || self.state.outputs.get(name)?.last_failure.clone();
        let (state, delay, reason) = match attempts.map_or(&State::Ready, Attempts::state) {
            State::Stopped(stop) if stop.kind == StopKind::Limit => {
                (RestartState::Exhausted, None, last_failure())
            }
            State::Stopped(stop) => (
                RestartState::Blocked,
                None,
                last_failure().or_else(|| Some(stop.problem.clone())),
            ),
            State::Ready | State::Paused { .. } if doubt.is_some() => {
                (RestartState::Blocked, None, doubt)
            }
            _ if !self.enabled.contains(name) => return None,
            State::Ready | State::Paused { .. } if self.held_by_the_desktop(name).is_some() => {
                let held = self.held_by_the_desktop(name).cloned();
                (RestartState::Blocked, None, held)
            }
            State::Ready | State::Paused { .. } if self.ending(name) => {
                (RestartState::Retiring, None, last_failure())
            }
            State::Paused { .. } => (
                RestartState::Waiting,
                u64::try_from(retry_delay(failures.max(1)).as_millis()).ok(),
                last_failure(),
            ),
            State::Ready if failures == 0 => return None,
            State::Ready => (RestartState::Restarted, None, last_failure()),
        };
        Some(ProcessRestart {
            state,
            project: wanted.project.display().to_string(),
            failures: u32::from(failures),
            limit: u32::from(MAX_FAILURES),
            window_failures: u32::try_from(window).unwrap_or(u32::MAX),
            window_limit: u32::try_from(MAX_WINDOW_FAILURES).unwrap_or(u32::MAX),
            retry_delay_ms: delay,
            reason,
        })
    }
}

#[cfg(test)]
impl Attempts {
    /// Everything that happened so far happened `by` earlier.
    pub(super) fn test_age(&mut self, by: Duration) {
        let attempt = &mut self.wanted;
        for at in &mut attempt.failures.recent {
            *at -= by;
        }
        for at in [
            &mut attempt.failures.running_since,
            &mut attempt.launches.last,
            &mut attempt.gpu_lost,
        ] {
            *at = at.map(|at| at - by);
        }
    }
}

/// What tests ask by the key of an owner: an output, or `@shared:<id>`.
#[cfg(test)]
impl Server {
    fn test_outputs(&self, key: &str) -> Vec<String> {
        group_id(key).map_or_else(|| vec![key.to_owned()], |id| self.desired_outputs_of(id))
    }

    /// The pause of `key` is over at `now`, and its failed process is gone.
    pub(super) fn test_restart_due(&self, key: &str, now: Instant) -> bool {
        self.test_outputs(key).iter().any(|name| {
            let until = self.attempts.get(name).and_then(Attempts::resumes_at);
            self.enabled.contains(name)
                && !self.ending(name)
                && until.is_some_and(|until| now >= until)
        })
    }

    pub(super) fn test_restarts(&self, key: &str) -> bool {
        let names = self.test_outputs(key);
        names.iter().any(|name| self.restart_pending(name))
    }

    pub(super) fn test_exhausted(&self, key: &str) -> bool {
        let names = self.test_outputs(key);
        names.iter().any(|name| {
            self.attempts.get(name).is_some_and(|attempts| {
                attempts
                    .waits_for_recover()
                    .is_some_and(|stop| stop.kind == StopKind::Limit)
            })
        })
    }

    /// One more failure of `key`, its end proven.
    pub(super) fn test_failed(&mut self, key: &str, now: Instant) {
        let names = self.test_outputs(key);
        for name in &names {
            if let Some(number) = self.attempts_of(name).map(|attempts| attempts.number()) {
                self.process_failed(name, number, ProcessEnd::Failed, now);
            }
        }
    }

    /// One more failure of `key`, by its sound.
    pub(super) fn test_sound_failed(&mut self, key: &str, now: Instant) {
        for name in self.test_outputs(key) {
            if let Some(number) = self.attempts_of(&name).map(|attempts| attempts.number()) {
                let end = ProcessEnd::Sound("PulseAudio playback underrun".into());
                self.process_failed(&name, number, end, now);
            }
        }
    }

    /// The restarted process of `key` runs since `since`, with failures in a row
    /// still counted.
    pub(super) fn test_running_since(&mut self, key: &str, since: Instant) {
        for name in self.test_outputs(key) {
            if let Some(attempts) = self.attempts_of(&name) {
                attempts.wanted.state = State::Ready;
                let failures = &mut attempts.wanted.failures;
                failures.failures = failures.failures.max(1);
                failures.running_since = Some(since);
            }
        }
    }

    /// The restart of `key` due at `now` is taken; the test stands in for its
    /// process.
    pub(super) fn test_take_restart(&mut self, key: &str, now: Instant) -> bool {
        let mut taken = false;
        for name in self.test_outputs(key) {
            if let Some(attempts) = self.attempts.get_mut(&name) {
                taken |= attempts.resume(now);
            }
        }
        taken
    }

    /// The process for the wanted wallpaper of `name` was refused.
    pub(super) fn test_supersede(&mut self, name: &str) {
        if let Some(number) = self.attempts_of(name).map(|attempts| attempts.number()) {
            let names = [name.to_owned()];
            let requests: Vec<u64> = self.recovery.group_generations(name).collect();
            for request in requests {
                self.begin_tries(request, &names);
            }
            self.recovery.supersede_try(name, number);
        }
    }

    /// The restarts due at `now` start.
    pub(super) fn test_restart(&mut self, now: Instant) -> Result<()> {
        self.resume_restarts(now);
        self.launch_owed(false)
    }
}

#[cfg(test)]
#[path = "../tests/manager/attempt.rs"]
mod tests;
