//! The person's settings file in the service (decision
//! `architecture/one-settings-file`).
//!
//! The text of the file is what the user wants. [`resolve`] turns it into an
//! assignment for every monitor, and [`Server::adopt`] makes the service want
//! exactly that: at the start, on a `change`, and when the person saves the
//! file.
//!
//! Naming and reading wallpapers may wait for a disk that is away, so the loop
//! of the manager never does it. The thread of the connection prepares a
//! change, the thread of the file prepares what the person saved, and the loop
//! gets the finished answer. One at a time: a change is prepared on the text the
//! one before it has left ([`Desk::turn`]).

use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use wlr_config::{
    Absent, Change, Machine, Monitor, MonitorName, MonitorSetting, OneMonitor, Planned, ReadError,
    Resolved, Settings, SettingsFile, Severity, Shown, UpdateError, WallpaperName, Wanted, edit,
    overrides, read, read_change, resolve,
};
use wlr_control::{
    path_watch::{PathWatch, Waited, Waker},
    protocol::{
        AbsentCode, AbsentWallpaper, ConfigProblem, ConfigState, ConfigStatus, DesktopMode,
        EarlierText, EarlierTextCause, ErrorBody, ErrorCode, Problem, ProblemCode, RejectedCode,
        SettingsChange, Status, TransactionPhase, WithoutEffect,
    },
};
use wlr_host_env::steam::{self, SteamLibraries};

use super::{
    ApplyOrigin, Assignment, ManagerCommand, Server,
    control::{ControlConn, ReplyWriteFailed},
    journal,
};
use crate::{restart_policy::retry_delay, settings_library::SettingsLibrary};

/// The last good text of the settings file, beside the seen monitors.
pub(super) const COPY: &str = "last-good.toml";

/// The changes that the service could not write before it ended, beside the copy.
const UNWRITTEN: &str = "unwritten.json";

/// How long the end of the service waits for the last write.
const LAST_WRITE: Duration = Duration::from_secs(2);

/// Between two looks at a file that another program is writing.
const BUSY_PAUSE: Duration = Duration::from_millis(50);

/// How long the start waits for the first reading. A disk that is away does not
/// keep the service from answering.
const FIRST_READING: Duration = Duration::from_secs(5);

/// How long a change waits for the one before it.
const TURN_WAIT: Duration = Duration::from_secs(5);

/// What the service is to want now, ready for the loop.
pub(super) struct Prepared {
    /// What is new, for the file; none if it came from there.
    changes: Vec<Change>,
    /// The request the changes come from.
    request: Option<SettingsChange>,
    resolved: Resolved,
    /// See [`State::absent`].
    absent: BTreeMap<String, AbsentHere>,
    /// Outputs the changes are about. They are accepted together or not at all;
    /// every other one stands for itself.
    named: BTreeSet<String>,
    /// Outputs with a wallpaper whose properties are changed.
    properties: BTreeSet<String>,
    /// Outputs a wallpaper was chosen for, even the same one: by the client, or by
    /// the person who wrote another one into the file.
    chosen: BTreeSet<String>,
    /// See [`State::again`].
    again: BTreeSet<String>,
    /// A person asks for it: by a client, or in the file since the last offer.
    asked: bool,
    without_effect: Vec<WithoutEffect>,
    /// Nobody else prepares anything until this is adopted or dropped.
    _turn: Turn,
}

/// The settings as the threads of the service share them.
pub(super) struct Desk {
    file: SettingsFile,
    /// Where the last text without mistakes is kept for a start with a file that
    /// gives none.
    copy: Option<PathBuf>,
    home: Option<PathBuf>,
    state: Mutex<State>,
    freed: Condvar,
    /// Wakes the thread of the file.
    waker: Waker,
}

#[derive(Default)]
struct State {
    /// The last text of the file without mistakes.
    ///
    /// `None`: there was none yet, and what the service showed before stays.
    settled: Option<String>,
    /// When `settled` was saved.
    settled_at: Option<SystemTime>,
    /// Accepted changes that are not in the file yet, oldest first. They act on
    /// top of `settled`.
    pending: Vec<Pending>,
    /// Number of the next one.
    next: u64,
    /// The monitors seen so far, and whether each is connected, if that is known.
    monitors: Vec<(Monitor, Option<bool>)>,
    resolved: Option<Resolved>,
    taken: bool,
    problems: Vec<ConfigProblem>,
    /// Why the file gives no text, with more about it.
    unusable: Option<(EarlierTextCause, Option<String>)>,
    /// Why the shown changes are not in the file. They keep acting, and the next
    /// write takes them along.
    unwritten: Option<String>,
    /// The service is just taking a change.
    adopting: bool,
    /// Monitors for which the file names a wallpaper that is not here. In
    /// `resolved` they have the one they showed before, so that its sound and
    /// everything else the file says about it still acts.
    absent: BTreeMap<String, AbsentHere>,
    /// Monitors where the wallpaper of the file did not come up. Another one stands
    /// in for it, with what the file says about the monitor.
    fallen: BTreeMap<String, Fallen>,
    /// Transactions that have failed and are not judged yet ([`Desk::judge`]).
    failed: Vec<Failure>,
    /// Numbers of the changes that are being written: whoever reads the file meanwhile
    /// finds them there, and they are not the person's.
    writing: BTreeSet<u64>,
    /// The person has saved another text that the service has not taken yet.
    edited: bool,
    /// Monitors where a change was undone: what was asked before is tried even if the
    /// plan is the same.
    again: BTreeSet<String>,
    /// Monitors for which the person has written another wallpaper into the file
    /// that the service has not taken yet.
    by_hand: BTreeSet<String>,
    /// Monitors where the wallpaper of the file is on its way to the screen.
    trying: BTreeSet<String>,
    /// The wallpaper each monitor has shown last in this run.
    on_screen: BTreeMap<String, WallpaperName>,
    /// What ran on each monitor last, before this start.
    last_shown: BTreeMap<String, String>,
    /// The text or the monitors are not what was resolved last.
    stale: bool,
    /// How often in a row something did not work that is tried again by itself:
    /// an output is still busy with an earlier process, or the file cannot be
    /// written.
    retries: u8,
    /// The file was read and resolved for the first time.
    known: bool,
    /// Changes of the last run are kept beside the copy.
    kept: bool,
    /// For the loop.
    offer: Option<Prepared>,
    ended: bool,
}

/// An accepted change until it is in the file. It goes there as a whole once
/// every monitor it touches has shown it, or not at all.
struct Pending {
    number: u64,
    /// The requests it comes from, to be made again if the file cannot be written
    /// before the service ends.
    requests: Vec<SettingsChange>,
    changes: Vec<Change>,
    revision: u64,
    /// Outputs it chooses a wallpaper for.
    chosen: BTreeSet<String>,
    /// What they were to show with it.
    wallpapers: BTreeMap<String, Assignment>,
    /// Outputs that have not shown it yet.
    waits: BTreeMap<String, Wait>,
    /// What stood in for the wallpapers of the file where it chooses another one:
    /// it stands in again if the choice fails.
    fallen: BTreeMap<String, Fallen>,
}

/// A transaction of `output` that did not come to its picture.
struct Failure {
    output: String,
    revision: u64,
    why: Option<Problem>,
}

fn same_wallpaper(one: Option<&Assignment>, other: Option<&Assignment>) -> bool {
    let wallpaper = |of: &Assignment| (of.project.clone(), of.preset.clone());
    one.map(wallpaper) == other.map(wallpaper)
}

/// A change taken back: each monitor it chose a wallpaper for says so.
struct Undone {
    revision: u64,
    wallpapers: BTreeMap<String, Assignment>,
    /// The monitor that could not show it, and why.
    by: String,
    why: Option<Problem>,
}

#[derive(Default)]
struct Verdict {
    /// Outputs where the wallpaper of the file did not come up.
    by_file: Vec<(String, Option<Problem>)>,
    undone: Vec<Undone>,
}

/// What the service makes of an output at the moment.
struct Stand {
    /// It owes a picture since this revision.
    owed: Option<u64>,
    wanted: Option<Assignment>,
    progress: Progress,
}

#[derive(Clone, Copy, PartialEq)]
enum Progress {
    Shows,
    /// Its process is on its way.
    Coming,
    /// The user stopped or unplugged it: the wallpaper comes when the output is back.
    Rests,
    /// The service tries the wallpaper no more.
    Failed,
}

/// What a change waits for on one output.
#[derive(Clone, Copy)]
enum Wait {
    /// The end of a transaction of this revision or a later one.
    From(u64),
    /// A later command has taken the output over. Whether the change is shown with
    /// it, is known once that command is done.
    TakenOver,
    /// A later change was undone: what comes instead is not asked of the service yet.
    Again,
}

/// A wallpaper of the file that cannot be shown on this machine.
#[derive(Clone, PartialEq)]
struct AbsentHere {
    named: WallpaperName,
    why: Absent,
}

/// A wallpaper that stands in for the one of the file until the file names another
/// one, or a choice is shown.
#[derive(Clone)]
struct Fallen {
    /// The wallpaper of the file.
    named: WallpaperName,
    /// The one that stands in.
    shown: WallpaperName,
    /// Why the one of the file is not on screen.
    why: Option<Problem>,
}

impl Pending {
    fn waits(&self) -> bool {
        !self.waits.is_empty()
    }
}

/// The right to prepare; given back when dropped.
struct Turn(Arc<Desk>);

impl Drop for Turn {
    fn drop(&mut self) {
        self.0.state().taken = false;
        self.0.freed.notify_all();
    }
}

impl State {
    /// The text that acts; `None`: none yet.
    fn text(&self) -> Option<String> {
        Some(edited(self.settled.as_ref()?, &changes(&self.pending)))
    }

    /// The changes to write now. They go into the file in their order: one that
    /// waits holds up the ones after it.
    fn shown(&self) -> &[Pending] {
        let waits = self.pending.iter().position(Pending::waits);
        &self.pending[..waits.unwrap_or(self.pending.len())]
    }

    /// The file says `text` now. What the person has changed there since counts
    /// more than a change of the same that is not in the file yet.
    fn settle(&mut self, text: String, at: Option<SystemTime>) {
        let writing = std::mem::take(&mut self.writing);
        if !writing.is_empty() {
            if edited(&text, &self.changes_of(&writing)) == text {
                self.settle_own(&writing, text, at);
                return;
            }
            self.writing = writing;
        }
        if let Some(before) = &self.settled {
            self.edited |= *before != text;
            let monitors: Vec<_> = self.monitors.iter().map(|(one, _)| one.clone()).collect();
            let known = self.pending.len();
            self.pending
                .retain(|change| !overrides(before, &text, &change.changes, &monitors));
            self.stale |= self.pending.len() != known;
            let settings = |text: &str| read(text.as_bytes()).settings.unwrap_or_default();
            let (old, new) = (settings(before), settings(&text));
            let wallpaper = |settings: &Settings, one| settings.monitor(one).wallpaper.value;
            let other = monitors
                .iter()
                .filter(|one| wallpaper(&old, one) != wallpaper(&new, one));
            self.by_hand
                .extend(other.map(|one| one.connector().to_owned()));
        }
        self.settled = Some(text);
        self.settled_at = at;
    }

    fn changes_of(&self, numbers: &BTreeSet<u64>) -> Vec<Change> {
        let changes = self.pending.iter();
        let changes = changes.filter(|change| numbers.contains(&change.number));
        changes.flat_map(|change| change.changes.clone()).collect()
    }

    /// The service has written the changes `numbers` itself, and the file says
    /// `text` now. Only what differs from what it wrote is the person's.
    fn settle_own(&mut self, numbers: &BTreeSet<u64>, text: String, at: Option<SystemTime>) {
        self.writing.clear();
        let written = self.changes_of(numbers);
        self.pending
            .retain(|change| !numbers.contains(&change.number));
        if let Some(before) = &self.settled {
            self.settled = Some(edited(before, &written));
        }
        self.settle(text, at);
    }

    /// Forgets what stands in for a wallpaper that the text no longer names.
    fn prune_fallen(&mut self) {
        let Some(text) = self.text() else {
            return;
        };
        let settings = read(text.as_bytes()).settings.unwrap_or_default();
        let monitors = &self.monitors;
        self.fallen.retain(|output, fallen| {
            let mut known = monitors.iter();
            let monitor = known.find(|(one, _)| one.connector() == output);
            let named = monitor.map(|(one, _)| settings.monitor(one).wallpaper.value);
            named.is_none_or(|named| named == Shown::Wallpaper(fallen.named.clone()))
        });
    }

    /// Takes a change back as a whole; what was asked before it is wanted again, also
    /// where the service has gone back further than that. What waits for its
    /// wallpapers waits for the ones that come instead.
    fn undo(&mut self, index: usize, by: String, why: Option<Problem>) -> Undone {
        let change = self.pending.remove(index);
        let mut concerned = change.chosen;
        concerned.extend(change.waits.into_keys());
        let later = self.pending[index..].iter();
        let later: BTreeSet<_> = later.flat_map(|one| one.chosen.iter().cloned()).collect();
        for (at, other) in self.pending.iter_mut().enumerate() {
            if at >= index {
                // From here on the wallpaper is that of a later choice, which ends by
                // itself.
                concerned.retain(|output| !other.chosen.contains(output));
            }
            for (output, wait) in &mut other.waits {
                if concerned.contains(output) {
                    // Where a later choice stands nothing else is asked for.
                    *wait = if later.contains(output) {
                        Wait::TakenOver
                    } else {
                        Wait::Again
                    };
                }
            }
        }
        self.again.extend(concerned);
        self.fallen.extend(change.fallen);
        self.stale = true;
        // A later choice has its own end to tell of.
        let mut wallpapers = change.wallpapers;
        wallpapers.retain(|output, _| self.again.contains(output));
        Undone {
            revision: change.revision,
            wallpapers,
            by,
            why,
        }
    }

    /// What the settings plan to show on `output`.
    fn planned(&self, output: &str) -> Option<Assignment> {
        match self.resolved.as_ref()?.monitors.get(output)? {
            Planned::Show { assignment, .. } => Assignment::from_wire(assignment).ok(),
            _ => None,
        }
    }

    /// `output` shows what is planned for it.
    fn came_up(&mut self, output: &str) {
        self.trying.remove(output);
        let resolved = self.resolved.as_ref();
        let shown = resolved.and_then(|resolved| resolved.monitors.get(output));
        if let Some(name) = shown.and_then(Planned::wallpaper).cloned() {
            self.on_screen.insert(output.to_owned(), name);
        }
    }
}

fn changes(pending: &[Pending]) -> Vec<Change> {
    let changes = pending.iter().flat_map(|change| &change.changes);
    changes.cloned().collect()
}

/// The outputs that show a wallpaper whose properties `changes` are about.
fn with_properties(changes: &[Change], resolved: &Resolved) -> BTreeSet<String> {
    let of = |planned: &Planned| {
        let shown = planned.wallpaper();
        changes.iter().any(|change| match change {
            Change::Property { wallpaper, .. } => shown == Some(wallpaper),
            _ => false,
        })
    };
    let monitors = resolved.monitors.iter();
    let outputs = monitors.filter(|(_, planned)| of(planned));
    outputs.map(|(output, _)| output.clone()).collect()
}

/// `text` with these wallpapers on these monitors.
fn with_shown<'a>(
    text: &str,
    shown: impl Iterator<Item = (&'a String, &'a WallpaperName)>,
) -> String {
    let changes = shown.filter_map(|(output, wallpaper)| {
        let name = MonitorName::Named(OneMonitor::parse(output)?);
        let shown = Shown::Wallpaper(wallpaper.clone());
        Some(Change::Monitor(
            name,
            MonitorSetting::Wallpaper(Some(shown)),
        ))
    });
    edited(text, &changes.collect::<Vec<_>>())
}

fn saved_at(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

/// The errors of `text`; with one it does not act.
fn mistakes(text: &[u8]) -> Vec<ConfigProblem> {
    let problems = read(text).problems.into_iter();
    problems
        .filter(|problem| problem.severity() == Severity::Error)
        .map(|problem| ConfigProblem {
            line: problem.place.line,
            column: problem.place.column,
            code: problem.kind.code().to_owned(),
            key: problem.key,
        })
        .collect()
}

/// `text`, valid as every text that acts, with `changes`, valid by themselves.
fn edited(text: &str, changes: &[Change]) -> String {
    edit(text, changes).expect("a valid change of a valid text")
}

impl Desk {
    /// Nothing is read yet: [`Self::keep`] does it.
    ///
    /// # Errors
    ///
    /// No descriptors are left.
    pub(super) fn new(
        path: &Path,
        copy: Option<PathBuf>,
        home: Option<PathBuf>,
    ) -> Result<Arc<Self>> {
        let waker = Waker::new().context("preparing the settings file")?;
        Ok(Arc::new(Self {
            file: SettingsFile::new(path),
            copy,
            home,
            state: Mutex::default(),
            freed: Condvar::new(),
            waker,
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("nobody panics with the settings")
    }

    /// Reads the file. Its text becomes the acting one if it has no mistakes.
    fn read_file(&self) {
        let text = self.file.read(&self.waker);
        self.take_text(text);
    }

    fn take_text(&self, text: Result<Vec<u8>, ReadError>) {
        let mut state = self.state();
        let start = state.settled.is_none();
        // Without a copy nothing was ever written: everything is as by default, however
        // often the file is read.
        let never_any =
            state.settled.as_deref().is_none_or(str::is_empty) && self.copied().is_none();
        let text = match text {
            Err(ReadError::Busy(_) | ReadError::Interrupted) => return,
            Err(ReadError::Missing) if never_any => {
                state.problems.clear();
                state.unusable = None;
                Some(Vec::new())
            }
            Ok(text) if text.is_empty() && never_any => {
                state.problems.clear();
                state.unusable = None;
                Some(text)
            }
            Ok(text) if !text.is_empty() => {
                state.problems = mistakes(&text);
                let valid = state.problems.is_empty();
                state.unusable = (!valid).then_some((EarlierTextCause::Mistakes, None));
                valid.then_some(text)
            }
            unusable => {
                state.problems.clear();
                state.unusable = Some(match unusable {
                    // A cut save or a full disk, no wish for the defaults.
                    Ok(_) => (EarlierTextCause::Empty, None),
                    Err(ReadError::Missing) => (EarlierTextCause::Missing, None),
                    Err(error) => (EarlierTextCause::Unreadable, Some(error.to_string())),
                });
                None
            }
        };
        let settled = |text| String::from_utf8(text).expect("a valid text is Unicode");
        if let Some(text) = text {
            state.settle(settled(text), saved_at(self.file.path()));
        } else if start && let Some(text) = self.copied() {
            // Only at the start: later the text of before acts.
            state.settle(settled(text), self.copy.as_deref().and_then(saved_at));
        }
    }

    /// The copy of the last good text, if there is one without mistakes.
    fn copied(&self) -> Option<Vec<u8>> {
        let text = std::fs::read(self.copy.as_ref()?).ok()?;
        (!text.is_empty() && mistakes(&text).is_empty()).then_some(text)
    }

    /// Keeps the text for the next start.
    fn copy(&self, text: &str) {
        let Some(path) = &self.copy else {
            return;
        };
        if std::fs::read(path).is_ok_and(|copied| copied == text.as_bytes()) {
            return;
        }
        let written = replace_private(path, text.as_bytes());
        if let Err(error) = written {
            journal(&format!("manager: keeping a copy of the settings: {error}"));
        }
    }

    /// Waits for the turn; `None`: the others need too long, or the service ends.
    fn turn(self: &Arc<Self>) -> Option<Turn> {
        let deadline = Instant::now() + TURN_WAIT;
        let mut state = self.state();
        while state.taken {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || state.ended {
                return None;
            }
            (state, _) = self
                .freed
                .wait_timeout(state, left)
                .expect("nobody panics with the settings");
        }
        state.taken = true;
        drop(state);
        Some(Turn(Arc::clone(self)))
    }

    /// [`Self::turn`] for a client. What the file offered and the loop has not taken yet
    /// is no reason to wait: the change is resolved on the same text and brings it
    /// along, and if the service refuses the change, it is offered again.
    fn turn_of_client(self: &Arc<Self>) -> Option<Turn> {
        let offer = self.state().offer.take();
        if offer.is_some() {
            // Outside of the lock: it gives the turn back.
            drop(offer);
            self.state().stale = true;
            self.waker.wake();
        }
        self.turn()
    }

    /// `text` with the wallpapers that stand in for those of the file, but not on the
    /// monitors `chosen`: there the one of `text` is tried.
    fn with_fallen(&self, text: &str, chosen: &BTreeSet<String>) -> String {
        let settings = read(text.as_bytes()).settings.unwrap_or_default();
        let state = self.state();
        let shown = state.fallen.iter().filter(|(output, fallen)| {
            let mut known = state.monitors.iter();
            let monitor = known.find(|(one, _)| one.connector() == *output);
            let named = monitor.map(|(one, _)| settings.monitor(one).wallpaper.value);
            !chosen.contains(*output) && named == Some(Shown::Wallpaper(fallen.named.clone()))
        });
        with_shown(text, shown.map(|(output, fallen)| (output, &fallen.shown)))
    }

    /// What `text` asks for here, with the wallpapers that stand in for those that
    /// did not start or are not here.
    fn resolve_here(
        &self,
        text: &str,
        chosen: &BTreeSet<String>,
    ) -> (Resolved, BTreeMap<String, AbsentHere>) {
        let text = self.with_fallen(text, chosen);
        let resolved = self.with_machine(&text, resolve);
        let mut absent = BTreeMap::new();
        let mut stand_in = BTreeMap::new();
        {
            let state = self.state();
            for (output, planned) in &resolved.monitors {
                let Planned::Absent { wallpaper, why } = planned else {
                    continue;
                };
                let before = state.resolved.as_ref().and_then(|before| {
                    match before.monitors.get(output)? {
                        Planned::Show { wallpaper, .. } => Some(wallpaper.clone()),
                        _ => None,
                    }
                });
                let last = state.last_shown.get(output);
                let shown = before.or_else(|| WallpaperName::parse(last?));
                if let Some(shown) = shown.filter(|shown| shown != wallpaper) {
                    stand_in.insert(output.clone(), shown);
                    let named = wallpaper.clone();
                    let why = why.clone();
                    absent.insert(output.clone(), AbsentHere { named, why });
                }
            }
        }
        if absent.is_empty() {
            return (resolved, absent);
        }
        let mut with = self.with_machine(&with_shown(&text, stand_in.iter()), resolve);
        absent.retain(|output, _| {
            let here = matches!(with.monitors.get(output), Some(Planned::Show { .. }));
            if !here {
                // Gone as well: the one of the file is the one to tell of.
                let planned = resolved.monitors[output].clone();
                with.monitors.insert(output.clone(), planned);
            }
            here
        });
        (with, absent)
    }

    /// The wallpaper of the file does not come up on `output`, and nothing is there:
    /// what ran there last stands in.
    fn fall_back_to_last(&self, output: &str, why: Option<Problem>) {
        let shown = {
            let state = self.state();
            let planned = state.resolved.as_ref();
            let planned = planned.and_then(|resolved| resolved.monitors.get(output)?.wallpaper());
            let here = state.on_screen.get(output);
            let here = here.filter(|shown| Some(*shown) != planned);
            let before = || state.last_shown.get(output).cloned();
            here.map(ToString::to_string).or_else(before)
        };
        if let Some(shown) = shown {
            self.fall_back(output, &shown, why);
        }
    }

    /// The wallpaper of the file does not come up on `output`: `shown` stands in.
    fn fall_back(&self, output: &str, shown: &str, why: Option<Problem>) {
        let Some(shown) = WallpaperName::parse(shown) else {
            return;
        };
        let mut state = self.state();
        let planned = state.resolved.as_ref();
        let planned = planned.and_then(|resolved| resolved.monitors.get(output)?.wallpaper());
        let Some(named) = planned.filter(|named| **named != shown).cloned() else {
            return;
        };
        if state.fallen.contains_key(output) {
            return;
        }
        state
            .fallen
            .insert(output.to_owned(), Fallen { named, shown, why });
        state.stale = true;
        drop(state);
        self.waker.wake();
    }

    /// The name of the wallpaper `output` shows by its plan `assignment`.
    fn name_of(&self, output: &str, assignment: &Assignment) -> Option<String> {
        let state = self.state();
        match state.resolved.as_ref()?.monitors.get(output)? {
            Planned::Show {
                wallpaper,
                assignment: planned,
            } if (&planned.project, &planned.preset)
                == (&assignment.project, &assignment.preset) =>
            {
                Some(wallpaper.to_string())
            }
            _ => None,
        }
    }

    /// Reads the disk: only for the threads around the loop.
    fn with_machine<T>(&self, text: &str, ask: impl FnOnce(&Settings, &Machine<'_>) -> T) -> T {
        let settings = read(text.as_bytes()).settings.unwrap_or_default();
        let (known, connected) = {
            let state = self.state();
            let known: Vec<_> = state.monitors.iter().map(|(one, _)| one.clone()).collect();
            let connected = state.monitors.iter();
            let connected = connected.filter(|(_, connected)| *connected == Some(true));
            let connected: Vec<_> = connected.map(|(one, _)| one.clone()).collect();
            (known, connected)
        };
        let home = self.home.as_deref();
        let libraries: SteamLibraries =
            steam::discover(&home.map(steam::steam_roots).unwrap_or_default());
        let library = SettingsLibrary::new(&settings.library, &libraries, home);
        let machine = Machine {
            connected: &connected,
            known: &known,
            library: &library,
        };
        ask(&settings, &machine)
    }

    /// Where `change` goes in `text`: what it asks for, the edits, and the text with
    /// them.
    fn place(
        &self,
        text: &str,
        change: &SettingsChange,
    ) -> Result<(Wanted, Vec<Change>, String), Vec<wlr_config::Refusal>> {
        self.with_machine(text, |settings, machine| {
            let wanted = read_change(change, settings, machine)?;
            let mut changes = wanted.changes.clone();
            let mut next = edited(text, &changes);
            for choice in &wanted.choices {
                let now = read(next.as_bytes()).settings.unwrap_or_default();
                let placed = choice.placed(&now, machine);
                next = edited(&next, &placed);
                changes.extend(placed);
            }
            Ok((wanted, changes, next))
        })
    }

    /// Reads a client's request on the text of now.
    pub(super) fn prepare(
        self: &Arc<Self>,
        change: &SettingsChange,
    ) -> Result<Prepared, ErrorBody> {
        let turn = self.turn_of_client().ok_or_else(|| {
            ErrorBody::new(
                ErrorCode::Busy,
                "another change of the settings is on its way",
            )
        })?;
        // What the person has saved up to now is older than this change.
        self.read_file();
        let text = {
            let state = self.state();
            if let Some(problem) = state.problems.first() {
                let message = format!(
                    "line {} of {} has a mistake; `wallarium config check` explains it",
                    problem.line,
                    self.file.path().display()
                );
                return Err(ErrorBody::new(ErrorCode::ConfigInvalid, message));
            }
            let Some(text) = state.text() else {
                let reason = match &state.unusable {
                    Some((EarlierTextCause::Empty, _)) => "it is empty",
                    Some((EarlierTextCause::Missing, _)) => "it is gone",
                    Some((_, Some(reason))) => reason,
                    _ => "not read yet",
                };
                let message = format!("{}: {reason}", self.file.path().display());
                return Err(ErrorBody::new(ErrorCode::ConfigInvalid, message));
            };
            text
        };
        if self.file.is_read_only() {
            let message = format!("{} is read-only", self.file.path().display());
            return Err(ErrorBody::new(ErrorCode::ConfigReadOnly, message));
        }
        let (wanted, changes, next) = self.place(&text, change).map_err(|refusals| {
            let refused: Box<[_]> = refusals.iter().map(wlr_config::Refusal::wire).collect();
            let keys: Vec<_> = refused.iter().map(|refused| refused.key.as_str()).collect();
            let message = format!("these keys do not fit: {}", keys.join(", "));
            let mut body = ErrorBody::new(ErrorCode::ChangeRefused, message);
            body.refused = refused;
            body
        })?;
        let mut named: BTreeSet<String> =
            wanted.wallpaper_chosen_for().map(str::to_owned).collect();
        let mut chosen = self.state().by_hand.clone();
        let (before, _) = self.resolve_here(&text, &chosen);
        chosen.extend(named.iter().cloned());
        let (resolved, absent) = self.resolve_here(&next, &chosen);
        let plans = resolved.monitors.iter();
        named.extend(
            plans
                .filter(|(output, planned)| before.monitors.get(*output) != Some(planned))
                .map(|(output, _)| output.clone()),
        );
        Ok(Prepared {
            properties: with_properties(&changes, &resolved),
            resolved,
            absent,
            named,
            changes,
            request: Some(change.clone()),
            chosen,
            again: self.state().again.clone(),
            asked: true,
            without_effect: wanted
                .without_effect
                .into_iter()
                .map(|(key, kind)| WithoutEffect { key, kind })
                .collect(),
            _turn: turn,
        })
    }

    /// The service wants it since `revision`. It goes into the file once all of
    /// `outputs` have shown it. `owing`: every output that owes a picture.
    fn adopted(
        &self,
        prepared: Prepared,
        revision: u64,
        outputs: &BTreeSet<String>,
        owing: &BTreeSet<String>,
    ) {
        let mut state = self.state();
        state.resolved = Some(prepared.resolved);
        state.absent = prepared.absent;
        state.adopting = false;
        // It takes along what could not be written before.
        state.unwritten = None;
        state.retries = 0;
        let mut fallen = BTreeMap::new();
        for output in &prepared.chosen {
            if let Some((output, stood_in)) = state.fallen.remove_entry(output) {
                fallen.insert(output, stood_in);
            }
        }
        // What the person has written since it was prepared comes with the next offer.
        let (by_hand, later) = std::mem::take(&mut state.by_hand)
            .into_iter()
            .partition::<BTreeSet<_>, _>(|output| prepared.chosen.contains(output));
        state.by_hand = later;
        state.edited = false;
        state
            .again
            .retain(|output| !prepared.again.contains(output));
        for change in &mut state.pending {
            for (output, wait) in &mut change.waits {
                if matches!(wait, Wait::Again) && prepared.again.contains(output) {
                    *wait = Wait::TakenOver;
                }
            }
        }
        for output in owing {
            let resolved = state.resolved.as_ref();
            let planned = resolved.and_then(|resolved| resolved.monitors.get(output));
            let shows = planned.and_then(Planned::wallpaper).is_some();
            let new = by_hand.contains(output)
                || prepared.again.contains(output)
                || !state.on_screen.contains_key(output);
            if shows && new {
                state.trying.insert(output.clone());
            }
        }
        if let Some(request) = prepared.request {
            let number = state.next;
            state.next += 1;
            let wallpapers = prepared.chosen.iter();
            let wallpapers = wallpapers
                .filter_map(|output| Some((output.clone(), state.planned(output)?)))
                .collect();
            let waits = outputs.iter();
            state.pending.push(Pending {
                number,
                requests: vec![request],
                changes: prepared.changes,
                revision,
                wallpapers,
                chosen: prepared.chosen,
                waits: waits
                    .map(|output| (output.clone(), Wait::From(revision)))
                    .collect(),
                fallen,
            });
        }
        state.prune_fallen();
        drop(state);
        self.waker.wake();
    }

    /// The service is taking `prepared`: the reply already tells of it. Returns what
    /// was absent before.
    fn taking(&self, prepared: &Prepared) -> BTreeMap<String, AbsentHere> {
        let mut state = self.state();
        state.adopting = !prepared.changes.is_empty();
        state.resolved = Some(prepared.resolved.clone());
        std::mem::replace(&mut state.absent, prepared.absent.clone())
    }

    /// The service has refused it, and `before` acts.
    fn refused(&self, before: Option<Resolved>, absent: BTreeMap<String, AbsentHere>) {
        let mut state = self.state();
        state.adopting = false;
        state.resolved = before;
        state.absent = absent;
    }

    /// The service could not take all of what the file asks for now.
    fn try_again(&self) {
        let mut state = self.state();
        state.retries = state.retries.saturating_add(1);
        drop(state);
        self.waker.wake();
    }

    /// What acted last; `None`: nothing yet in this run.
    pub(super) fn before(&self) -> Option<Resolved> {
        self.state().resolved.clone()
    }

    /// The change of `output` accepted at `revision` or before has ended. What a
    /// failure means is seen by what the service then does ([`Self::judge`]).
    pub(super) fn ended(
        &self,
        output: &str,
        revision: u64,
        phase: TransactionPhase,
        message: Option<&str>,
        code: Option<RejectedCode>,
    ) {
        let mut state = self.state();
        let waits = |change: &Pending| {
            let wait = change.waits.get(output);
            matches!(wait, Some(Wait::From(from)) if *from <= revision)
        };
        match (phase, code) {
            (TransactionPhase::Failed, Some(RejectedCode::Superseded)) => {
                for change in &mut state.pending {
                    if waits(change) {
                        change.waits.insert(output.to_owned(), Wait::TakenOver);
                    }
                }
            }
            // The change itself did not fail: a wallpaper stopped before it waits
            // for `recover`, and will show with it.
            (TransactionPhase::Failed, Some(RejectedCode::RecoveryRequired)) => {
                for change in &mut state.pending {
                    if waits(change) {
                        change.waits.remove(output);
                    }
                }
            }
            (TransactionPhase::Failed, _) => {
                let why = message.map(|message| Problem {
                    code: ProblemCode::ActivationFailed,
                    message: Some(message.to_owned()),
                });
                state.failed.push(Failure {
                    output: output.to_owned(),
                    revision,
                    why,
                });
            }
            _ => {
                for change in &mut state.pending {
                    if waits(change) {
                        change.waits.remove(output);
                    }
                }
                state.came_up(output);
            }
        }
        drop(state);
        self.waker.wake();
    }

    /// What the failed transactions mean, now that the service has done what it does
    /// after one. A wallpaper that it still wants and does not hold back has not
    /// failed, only the process that was to show it. Else exactly one change is undone
    /// as a whole, also on its other monitors. If it was the wallpaper of the file
    /// that did not come up, the file stays.
    fn judge(&self, now: impl Fn(&str) -> Stand) -> Verdict {
        let mut verdict = Verdict::default();
        let mut state = self.state();
        if state.failed.is_empty() {
            return verdict;
        }
        for failure in std::mem::take(&mut state.failed) {
            let output = &failure.output;
            let waits = |change: &Pending| match change.waits.get(output) {
                Some(Wait::From(from)) => *from <= failure.revision,
                Some(Wait::TakenOver) => true,
                Some(Wait::Again) | None => false,
            };
            let stand = now(output);
            let wanted = stand.wanted.as_ref();
            let planned = state.planned(output);
            let held = planned.is_some()
                && matches!(stand.progress, Progress::Shows | Progress::Coming)
                && same_wallpaper(planned.as_ref(), wanted);
            // Nobody waits for it, and it is another one than the service went back to:
            // a wallpaper of the file that was stopped until now, say.
            let other = planned.is_some() && !same_wallpaper(planned.as_ref(), wanted);
            let by_file = state.trying.contains(output) || other;
            let last = state.pending.iter().rposition(waits);
            let blamed = if held {
                // Only a setting beside the wallpaper can have failed.
                last.filter(|_| planned.as_ref() != wanted)
            } else {
                let mut choices = state.pending.iter();
                let choice =
                    choices.rposition(|change| waits(change) && change.chosen.contains(output));
                choice.or(last.filter(|_| !by_file))
            };
            if let Some(index) = blamed {
                let undone = state.undo(index, output.clone(), failure.why.clone());
                verdict.undone.push(undone);
            } else if !held && by_file {
                state.trying.remove(output);
                verdict.by_file.push((output.clone(), failure.why.clone()));
            }
            // The others go on with what comes instead.
            for change in &mut state.pending {
                if waits(change) {
                    change.waits.insert(output.clone(), Wait::TakenOver);
                }
            }
        }
        drop(state);
        self.waker.wake();
        verdict
    }

    /// What has become of the outputs that later commands took over from a change.
    /// One that owes no picture holds nothing up if the service wants the wallpaper of
    /// the change: it shows it, or rests, and what it is to show once it runs is
    /// another wish than that it runs. If the service wants another one or has given
    /// the wallpaper up, the change came to nothing.
    fn follow_taken_over(&self, now: impl Fn(&str) -> Stand) -> Option<Undone> {
        let mut state = self.state();
        // Something is still on its way to the service: it may owe another picture
        // after that.
        if state.stale || state.offer.is_some() || state.taken || !state.failed.is_empty() {
            return None;
        }
        let mut changed = false;
        for index in (0..state.pending.len()).rev() {
            let change = &state.pending[index];
            let taken_over = change.waits.iter();
            let taken_over = taken_over.filter(|(_, wait)| matches!(wait, Wait::TakenOver));
            let taken_over: Vec<_> = taken_over.map(|(output, _)| output.clone()).collect();
            for output in taken_over {
                let stand = now(&output);
                let change = &state.pending[index];
                if let Some(revision) = stand.owed {
                    let waits = &mut state.pending[index].waits;
                    waits.insert(output, Wait::From(revision));
                } else if change.chosen.contains(&output)
                    && let Some(planned) = state.planned(&output)
                    && (stand.progress == Progress::Failed
                        || !same_wallpaper(Some(&planned), stand.wanted.as_ref()))
                {
                    // One at a time: the plan without it comes first.
                    let undone = state.undo(index, output, None);
                    drop(state);
                    self.waker.wake();
                    return Some(undone);
                } else if stand.progress != Progress::Coming {
                    state.pending[index].waits.remove(&output);
                    changed = true;
                }
            }
        }
        drop(state);
        if changed {
            self.waker.wake();
        }
        None
    }

    /// There will be no picture in this session: the accepted changes are
    /// written as they are.
    pub(super) fn wait_no_more(&self) {
        let mut state = self.state();
        for change in &mut state.pending {
            change.waits.clear();
        }
        drop(state);
        self.waker.wake();
    }

    /// The monitors of now; another set is resolved by the thread of the file. A
    /// change does not wait for a monitor that has gone.
    pub(super) fn set_monitors(&self, monitors: Vec<(Monitor, Option<bool>)>) {
        let mut state = self.state();
        if state.monitors == monitors {
            return;
        }
        for (monitor, connected) in &monitors {
            if *connected == Some(false) {
                for change in &mut state.pending {
                    change.waits.remove(monitor.connector());
                }
            }
        }
        state.monitors = monitors;
        state.stale = true;
        drop(state);
        self.waker.wake();
    }

    pub(super) fn take_offer(&self) -> Option<Prepared> {
        self.state().offer.take()
    }

    /// What `status` tells of the file.
    pub(super) fn status(&self) -> ConfigStatus {
        let state = self.state();
        ConfigStatus {
            path: self.file.path().to_owned(),
            state: match &state.unwritten {
                Some(reason) => ConfigState::Failed {
                    reason: reason.clone(),
                },
                None if state.pending.is_empty() && !state.adopting => ConfigState::Saved {},
                None => ConfigState::Waiting {},
            },
            problems: state.problems.clone(),
            earlier_text: state.unusable.clone().map(|(because, reason)| EarlierText {
                because,
                saved_at: state
                    .settled_at
                    .and_then(|at| at.duration_since(SystemTime::UNIX_EPOCH).ok())
                    .map(|at| at.as_secs()),
                reason,
            }),
        }
    }

    fn wait_until_known(&self, deadline: Instant) {
        let mut state = self.state();
        while !state.known {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                journal("manager: starting before the settings file is read");
                return;
            }
            (state, _) = self
                .freed
                .wait_timeout(state, left)
                .expect("nobody panics with the settings");
        }
    }

    /// Puts the names of the file into a `status`, and what of them is not here.
    pub(super) fn name_wallpapers(&self, status: &mut Status) {
        let state = self.state();
        let Some(resolved) = &state.resolved else {
            return;
        };
        for output in &mut status.outputs {
            let planned = resolved.monitors.get(&output.name);
            let fallen = state.fallen.get(&output.name);
            let gone = state.absent.get(&output.name);
            let name = gone
                .map(|gone| &gone.named)
                .or_else(|| fallen.map(|fallen| &fallen.named))
                .or_else(|| planned.and_then(Planned::wallpaper));
            output.wallpaper = name.map(ToString::to_string);
            if output.last_failure.is_none() {
                output.last_failure = fallen.and_then(|fallen| fallen.why.clone());
            }
            let why = match planned {
                Some(Planned::Absent { why, .. }) => Some(why),
                _ => gone.map(|gone| &gone.why),
            };
            output.absent = why.map(absent);
        }
        for wallpaper in &mut status.wallpapers {
            let sound = resolved.sound.get(&wallpaper.key);
            wallpaper.name = sound.map(|sound| sound.wallpaper.to_string());
        }
    }

    /// Reads the file, writes accepted changes into it and brings the loop what
    /// the person saves, until [`Self::end`]. Requests wait for the first
    /// reading.
    ///
    /// # Errors
    ///
    /// The thread does not start.
    pub(super) fn keep(self: &Arc<Self>, wake: impl Fn() + Send + 'static) -> Result<()> {
        let first = self.turn();
        let desk = Arc::clone(self);
        std::thread::Builder::new()
            .name("wallarium-settings".into())
            .spawn(move || desk.run(first, &wake))
            .context("starting the thread of the settings file")?;
        Ok(())
    }

    fn run(self: &Arc<Self>, first: Option<Turn>, wake: &dyn Fn()) {
        let mut watch = PathWatch::of_contents(self.file.path());
        // Whether the file has something that is not read yet.
        let mut saved = true;
        let mut first = first;
        loop {
            // The first change waits until the file is read.
            if first.is_none() {
                saved |= self.write(wake);
                self.forget_unwritten();
            }
            let stale = {
                let mut state = self.state();
                if state.ended {
                    return;
                }
                std::mem::take(&mut state.stale)
            };
            if saved || stale {
                let Some(turn) = first.take().or_else(|| self.turn()) else {
                    self.state().stale |= stale;
                    continue;
                };
                if !self.state().known {
                    self.read_file();
                    self.make_unwritten();
                }
                self.offer_current(turn, saved);
                self.state().known = true;
                self.freed.notify_all();
                saved = false;
                let text = self.state().settled.clone();
                if let Some(text) = text {
                    self.copy(&text);
                }
                wake();
            }
            let state = self.state();
            let to_write = state.unwritten.is_none() && !state.shown().is_empty();
            if state.ended || state.stale || to_write {
                continue;
            }
            let again = (state.retries > 0).then(|| retry_delay(state.retries));
            drop(state);
            let until = again.map(|delay| Instant::now() + delay);
            let changed = watch.wait(again, &self.waker) == Waited::Changed;
            saved |= changed;
            if changed {
                self.state().unwritten = None;
            }
            if until.is_some_and(|until| Instant::now() >= until) {
                let mut state = self.state();
                state.stale = true;
                state.unwritten = None;
            }
        }
    }

    /// Puts the shown changes into the file; what cannot be written stays in
    /// force. Whether the person has saved something meanwhile.
    fn write(&self, wake: &dyn Fn()) -> bool {
        let mut saved = false;
        loop {
            if self.state().shown().is_empty() || self.state().unwritten.is_some() {
                return saved;
            }
            // The person may have changed the same after the choice.
            let before = self.state().settled.clone();
            self.read_file();
            let (writing, changes, base, ended) = {
                let mut state = self.state();
                saved |= state.settled != before;
                let shown = state.shown();
                let writing: BTreeSet<_> = shown.iter().map(|change| change.number).collect();
                let changes = changes(shown);
                let base = state.settled.clone().unwrap_or_default();
                state.writing.clone_from(&writing);
                (writing, changes, base, state.ended)
            };
            if changes.is_empty() {
                continue;
            }
            // It does not wait inside: before each attempt the file is read again.
            let file = self.file.within(Duration::ZERO);
            let updated = file.update(&base, &changes, &self.waker);
            if updated.is_err() {
                self.state().writing.clear();
            }
            match updated {
                Ok(text) => {
                    let mut state = self.state();
                    state.settle_own(&writing, text, saved_at(self.file.path()));
                    state.retries = 0;
                }
                // Woken by the next change, or an editor is at work: the file is
                // read again first.
                Err(UpdateError::Read(ReadError::Interrupted)) => continue,
                Err(UpdateError::Read(ReadError::Busy(_))) if !ended => {
                    self.waker.wait(BUSY_PAUSE);
                    continue;
                }
                Err(error) => {
                    journal(&format!("manager: the settings are not saved: {error}"));
                    let mut state = self.state();
                    state.unwritten = Some(error.to_string());
                    state.retries = state.retries.saturating_add(1);
                }
            }
            self.freed.notify_all();
            wake();
        }
    }

    /// Resolves the text, first read again if the person `saved` it, and leaves
    /// it to the loop if it asks for something else than before.
    fn offer_current(&self, turn: Turn, saved: bool) {
        if saved {
            self.read_file();
        }
        let Some(text) = self.state().text() else {
            return;
        };
        let chosen = self.state().by_hand.clone();
        let (resolved, absent) = self.resolve_here(&text, &chosen);
        let mut state = self.state();
        let again = state.again.clone();
        if state.resolved.as_ref() != Some(&resolved)
            || state.absent != absent
            || !chosen.is_empty()
            || !again.is_empty()
        {
            state.offer = Some(Prepared {
                changes: Vec::new(),
                request: None,
                resolved,
                absent,
                named: BTreeSet::new(),
                properties: BTreeSet::new(),
                chosen,
                again,
                asked: state.edited,
                without_effect: Vec::new(),
                _turn: turn,
            });
        }
    }

    /// Ends the thread once the accepted changes are in the file. What cannot be
    /// written until `deadline`, also after a last attempt, is kept for the next
    /// start.
    pub(super) fn end(&self, deadline: Instant) {
        let deadline = deadline.min(Instant::now() + LAST_WRITE);
        self.wait_no_more();
        let mut state = self.state();
        state.ended = true;
        state.unwritten = None;
        let offer = state.offer.take();
        drop(state);
        // Outside of the lock: it gives the turn back.
        drop(offer);
        self.freed.notify_all();
        self.waker.wake();
        let mut state = self.state();
        while !state.shown().is_empty() && state.unwritten.is_none() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            (state, _) = self
                .freed
                .wait_timeout(state, left)
                .expect("nobody panics with the settings");
        }
        if state.pending.is_empty() {
            drop(state);
            self.forget_unwritten();
            return;
        }
        let requests = state.pending.iter();
        let kept = Unwritten {
            base: state.settled.clone().unwrap_or_default(),
            requests: requests
                .flat_map(|change| change.requests.clone())
                .collect(),
        };
        drop(state);
        journal(
            "manager: the last changes of the settings are not in the file; the next start makes them",
        );
        if let Some(path) = self.beside(UNWRITTEN) {
            let bytes = serde_json::to_vec(&kept).expect("a request is JSON");
            if let Err(error) = replace_private(&path, &bytes) {
                journal(&format!("manager: keeping them: {error}"));
            }
        }
    }

    /// Makes the changes again that the last run could not write. What the person
    /// has changed since counts more.
    fn make_unwritten(&self) {
        let Some(path) = self.beside(UNWRITTEN) else {
            return;
        };
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        self.state().kept = true;
        let kept = serde_json::from_slice::<Unwritten>(&bytes);
        let Unwritten { base, requests } = kept.unwrap_or_else(|error| {
            journal(&format!(
                "manager: the changes kept by the last run: {error}"
            ));
            Unwritten::default()
        });
        for request in requests {
            let Some(text) = self.state().text() else {
                return;
            };
            let (wanted, changes, _) = match self.place(&text, &request) {
                Ok(placed) => placed,
                Err(refusals) => {
                    let keys = refusals.iter().map(|refusal| refusal.wire().key);
                    let keys: Vec<_> = keys.collect();
                    journal(&format!(
                        "manager: a change kept by the last run does not fit any more: {}",
                        keys.join(", ")
                    ));
                    continue;
                }
            };
            let mut state = self.state();
            let monitors: Vec<_> = state.monitors.iter().map(|(one, _)| one.clone()).collect();
            let settled = state.settled.clone().unwrap_or_default();
            if overrides(&base, &settled, &changes, &monitors) {
                continue;
            }
            let number = state.next;
            state.next += 1;
            state.pending.push(Pending {
                number,
                requests: vec![request],
                changes,
                chosen: wanted.wallpaper_chosen_for().map(str::to_owned).collect(),
                waits: BTreeMap::new(),
                revision: 0,
                wallpapers: BTreeMap::new(),
                fallen: BTreeMap::new(),
            });
        }
    }

    /// Nothing waits any more: each change is in the file, or the person has changed
    /// the same since. None may come back at a later start.
    fn forget_unwritten(&self) {
        {
            let mut state = self.state();
            if !state.kept || !state.pending.is_empty() {
                return;
            }
            state.kept = false;
        }
        let Some(path) = self.beside(UNWRITTEN) else {
            return;
        };
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                journal(&format!(
                    "manager: the changes kept by the last run: {error}"
                ));
            }
            _ => {}
        }
    }

    /// A file beside the copy of the text.
    fn beside(&self, name: &str) -> Option<PathBuf> {
        Some(self.copy.as_ref()?.with_file_name(name))
    }
}

/// The changes that were not in the file when the service ended.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Unwritten {
    /// What the file said then.
    base: String,
    requests: Vec<SettingsChange>,
}

/// Replaces a file of the service for its user only.
fn replace_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let fresh = path.with_extension("new");
    match std::fs::remove_file(&fresh) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&fresh)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&fresh, path)
}

fn absent(why: &Absent) -> AbsentWallpaper {
    let (code, base, reason) = match why {
        Absent::NotFound => (AbsentCode::NotFound, None, None),
        Absent::BaseNotFound(base) => (AbsentCode::BaseNotFound, Some(base.to_string()), None),
        Absent::Unsupported(reason) => (AbsentCode::Unsupported, None, Some(reason.clone())),
        Absent::Broken(reason) => (AbsentCode::Broken, None, Some(reason.clone())),
    };
    AbsentWallpaper { code, base, reason }
}

/// The desired document of what `resolved` asks for on `outputs`, with the sound of
/// the wallpapers in `sounds`.
fn document(
    resolved: &Resolved,
    outputs: &BTreeSet<String>,
    sounds: &BTreeSet<PathBuf>,
) -> Result<Value> {
    let assignments = outputs.iter().filter_map(|output| {
        let Planned::Show { assignment, .. } = resolved.monitors.get(output)? else {
            return None;
        };
        Some(serde_json::to_value(assignment))
    });
    let mut records = serde_json::Map::new();
    for directory in sounds {
        let key = directory
            .to_str()
            .context("a wallpaper outside of Unicode")?;
        let audio = &resolved.sound[directory].audio;
        records.insert(key.to_owned(), json!({ "audio": audio }));
    }
    Ok(json!({
        "version": crate::config::CURRENT_VERSION,
        "assignments": assignments.collect::<Result<Vec<_>, _>>()?,
        "wallpapers": records,
        "manager": resolved.manager,
    }))
}

/// What the settings change on the monitors.
#[derive(Default)]
pub(super) struct Plan {
    /// Outputs with a new assignment.
    shown: BTreeSet<String>,
    /// Those of them that are to run; the others stay stopped.
    pub(super) started: BTreeSet<String>,
    /// Those of them a person chose the wallpaper for: they try it anew, with
    /// nothing held against it.
    pub(super) chosen: BTreeSet<String>,
    /// Outputs that lose their wallpaper.
    removed: BTreeSet<String>,
    /// Outputs that cannot take their plan now, but will.
    postponed: BTreeSet<String>,
    /// Outputs that cannot take it at all, and why.
    refused: BTreeMap<String, String>,
}

impl Server {
    /// Reads the settings file from now on, and follows it.
    pub(super) fn follow_settings(&mut self, desk: Arc<Desk>) -> Result<()> {
        let last_shown = self.seen_outputs.last_shown();
        desk.state().last_shown = last_shown
            .map(|(output, shown)| (output.clone(), shown.clone()))
            .collect();
        desk.set_monitors(self.seen_outputs.monitors());
        let waker = self.waker.clone();
        desk.keep(move || waker.wake())?;
        self.settings = Some(desk);
        Ok(())
    }

    /// Waits for the first reading and wants what it asks for: a command that comes
    /// right after the start finds the monitors as the file has them.
    pub(super) fn begin_with_settings(&mut self, stop: &wlr_platform::StopToken) -> Result<()> {
        let Some(desk) = self.settings.clone() else {
            return Ok(());
        };
        // The monitors of the first round of the watch.
        self.poll_outputs()?;
        desk.wait_until_known(Instant::now() + FIRST_READING);
        self.poll_settings(stop)
    }

    /// Takes what the thread of the file has prepared.
    pub(super) fn poll_settings(&mut self, stop: &wlr_platform::StopToken) -> Result<()> {
        let Some(desk) = self.settings.clone() else {
            return Ok(());
        };
        // Until the processes of the previous manager have ended, nothing starts.
        if self.previous.is_some() {
            return Ok(());
        }
        self.judge_failures(&desk);
        if let Some(undone) = desk.follow_taken_over(|output| self.stand(output)) {
            self.tell_undone(undone);
        }
        self.fall_back_to_last_shown(&desk);
        match desk.take_offer() {
            Some(prepared) => self
                .adopt(&mut ControlConn::internal(), prepared, stop)
                .inspect_err(|_| desk.try_again()),
            None => Ok(()),
        }
    }

    /// Makes the service want what the settings ask for, in one revision.
    ///
    /// A monitor is touched when its plan is another one than before, or when a
    /// wallpaper was chosen for it: what the service made of the last plan (it went
    /// back from a wallpaper that failed) stays. The monitors a client's change is
    /// about are accepted together; any other one that cannot take its plan keeps
    /// what it has, says why, and holds up nobody.
    ///
    /// # Errors
    ///
    /// The change is refused, and everything is as before; or the client is gone
    /// ([`ReplyWriteFailed`]), which undoes nothing.
    pub(super) fn adopt(
        &mut self,
        conn: &mut ControlConn<'_>,
        prepared: Prepared,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        let desk = self.settings.clone().context("no settings file")?;
        let before = desk.before();
        let absent = desk.taking(&prepared);
        let result = self.adopt_on(&desk, before.as_ref(), conn, prepared, stop);
        if let Err(error) = &result
            && !error.is::<ReplyWriteFailed>()
        {
            desk.refused(before, absent);
        }
        result
    }

    fn adopt_on(
        &mut self,
        desk: &Desk,
        before: Option<&Resolved>,
        conn: &mut ControlConn<'_>,
        mut prepared: Prepared,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        let mut previewed = self.preview_keys(&prepared.properties);
        let plan = self.plan(before, &prepared)?;
        for (output, why) in &plan.refused {
            self.refuse_output(output, why)?;
        }
        let mut touched = plan.started.clone();
        let mut sounds = BTreeSet::new();
        let mut sound_changes = false;
        for (directory, sound) in &prepared.resolved.sound {
            // By the assignments of after the command: one it takes the last monitor
            // from has no sound to set.
            let given = |output: &String| match prepared.resolved.monitors.get(output) {
                Some(Planned::Show { assignment, .. }) => assignment.project == *directory,
                _ => false,
            };
            let kept = |output: &String| {
                !plan.shown.contains(output)
                    && !plan.removed.contains(output)
                    && self.wallpaper_key_of(output) == Some(directory.as_path())
            };
            if !plan.shown.iter().any(given) && !self.desired.keys().any(kept) {
                continue;
            }
            sounds.insert(directory.clone());
            let next = crate::config::WallpaperAudio::from_wire(&sound.audio)?;
            if next != self.wallpapers.audio(directory) {
                sound_changes = true;
                touched.extend(self.enabled_outputs_of_wallpaper(directory));
            }
        }
        touched.retain(|output| !plan.removed.contains(output));
        if prepared.asked {
            let asked = plan.started.iter();
            for output in asked
                .filter(|output| prepared.request.is_none() || prepared.named.contains(*output))
            {
                if let Some(attempts) = self.attempts.get_mut(output) {
                    attempts.asked_anew();
                }
            }
        }
        let document = document(&prepared.resolved, &plan.shown, &sounds)?;
        let service_changes = crate::config::power::ManagerPower::from_document(&document)?
            .is_some_and(|next| next != self.desktop.manager());
        let mode = match prepared.resolved.automatic {
            DesktopMode::Off => super::desktop_policy::Mode::Off,
            DesktopMode::Auto => super::desktop_policy::Mode::Auto,
        };
        conn.set_change(touched.clone(), prepared.without_effect.clone());

        let same =
            plan.shown.is_empty() && plan.removed.is_empty() && !sound_changes && !service_changes;
        let live = if plan.removed.is_empty() && !sound_changes && !service_changes {
            self.live_properties(&prepared.resolved, &plan)?
        } else {
            None
        };
        let result = if same {
            conn.finish(self)
        } else if let Some(changes) = live {
            // The running wallpaper takes them: no transaction to wait for.
            conn.set_change(BTreeSet::new(), prepared.without_effect.clone());
            self.offer_next_revision(conn, stop)?;
            self.commit_live(changes)?;
            conn.finish(self)
        } else {
            let by_file = plan.started.difference(&prepared.named);
            self.named_by_file = by_file.cloned().collect();
            let command = ManagerCommand::Apply {
                config: document,
                outputs: Some(touched.clone()),
                origin: ApplyOrigin::Settings,
                removed: plan.removed,
                chosen: plan.chosen,
            };
            self.request_with(conn, command, stop)
        };
        // Accepted all the same if the client is gone.
        let lost_reply = match result {
            Err(error) if !error.is::<ReplyWriteFailed>() => return Err(error),
            result => result,
        };
        for output in &prepared.chosen {
            self.answer_rejection(output);
        }
        if service_changes {
            // The parked processes stay as far as the new settings keep them
            // (`Server::keep_parked`).
            self.recovery.close_spare_window("manager settings changed");
        }
        if self.desktop.mode != mode {
            self.configure_desktop(mode)?;
        }
        // What waits for an earlier process keeps its old plan, so that the next
        // attempt finds it changed.
        for output in &plan.postponed {
            let old = before.and_then(|before| before.monitors.get(output));
            match old.cloned() {
                Some(old) => prepared.resolved.monitors.insert(output.clone(), old),
                None => prepared.resolved.monitors.remove(output),
            };
        }
        previewed.extend(self.preview_keys(&prepared.properties));
        self.end_previews(previewed);
        // Also what was on its way before: after a start the service goes on with what it
        // wanted, and the file asks for the same.
        let monitors = prepared.resolved.monitors.keys();
        let owing = monitors.filter(|output| self.rejections.owes(output));
        let owing: BTreeSet<_> = owing.cloned().collect();
        touched.retain(|output| owing.contains(output));
        desk.adopted(prepared, self.revision, &touched, &owing);
        if !plan.postponed.is_empty() {
            desk.try_again();
        }
        lost_reply
    }

    /// The property changes that are all of `plan`, if the running separate
    /// processes take them as they are. A Shared process gets them by its own plan.
    fn live_properties(
        &self,
        resolved: &Resolved,
        plan: &Plan,
    ) -> Result<Option<super::properties::LiveChanges>> {
        if !plan.chosen.is_empty() || plan.shown != plan.started {
            return Ok(None);
        }
        let mut changes = BTreeMap::new();
        for output in &plan.shown {
            let (Some(now), Some(Planned::Show { assignment, .. })) =
                (self.desired.get(output), resolved.monitors.get(output))
            else {
                return Ok(None);
            };
            let next = Assignment::from_wire(assignment)?;
            let mut rest = next.clone();
            rest.properties.clone_from(&now.properties);
            // A process that is just coming up is prepared with its values.
            if rest != *now
                || self.desired_group_of(output).is_some()
                || self.candidates.contains_key(output)
            {
                return Ok(None);
            }
            let live = super::group_runtime::transitions::live_property_changes(now, &next)?;
            let Some(values) = live else {
                return Ok(None);
            };
            changes.insert(output.clone(), (next.properties, values));
        }
        Ok((!changes.is_empty()).then_some(changes))
    }

    /// The processes that show a wallpaper on `outputs`, by the key of their
    /// previews.
    fn preview_keys(&self, outputs: &BTreeSet<String>) -> BTreeSet<String> {
        let keys = outputs.iter().map(|output| {
            let group = self.desired_group_of(output);
            group.map_or_else(|| output.clone(), |group| format!("@shared:{group}"))
        });
        keys.collect()
    }

    /// What a client has only shown of the properties it now changes gives way to
    /// what is saved, also where the change leaves the value as it was, and on the
    /// monitors that shared the process.
    fn end_previews(&mut self, keys: BTreeSet<String>) {
        for key in keys {
            let output = match key.strip_prefix("@shared:") {
                Some(id) => self
                    .desired_edit()
                    .group(id)
                    .and_then(|group| group.members.first().cloned()),
                None => Some(key.clone()),
            };
            // A process that is gone has taken its previews along.
            let Some(output) = output.filter(|output| self.desired.contains_key(output)) else {
                continue;
            };
            let revisions = &mut BTreeMap::new();
            if let Err(error) = self.restore_previewed(&key, &output, revisions) {
                eprintln!("manager output {output}: taking a preview back: {error:#}");
            }
        }
    }

    /// What `prepared` means for each monitor. Touches nothing.
    ///
    /// # Errors
    ///
    /// A monitor the change is about cannot take it.
    pub(super) fn plan(&self, before: Option<&Resolved>, prepared: &Prepared) -> Result<Plan> {
        let mut plan = Plan::default();
        for (output, planned) in &prepared.resolved.monitors {
            let old = before.and_then(|before| before.monitors.get(output));
            let asked = prepared.chosen.contains(output);
            let now = self.desired.get(output);
            // What the service made of the last plan stays, except after an undo.
            let again = prepared.again.contains(output);
            if !asked && !again && old == Some(planned) {
                continue;
            }
            let step = match planned {
                Planned::Nothing if now.is_some() => {
                    let names = BTreeSet::from([output.clone()]);
                    self.check_removal(&names).map(|()| {
                        plan.removed.extend(names);
                    })
                }
                Planned::Nothing | Planned::Absent { .. } => Ok(()),
                Planned::Show { assignment, .. } => {
                    let next = Assignment::from_wire(assignment)?;
                    if !asked && now == Some(&next) {
                        continue;
                    }
                    let stopped = match now {
                        Some(_) => !self.enabled.contains(output),
                        None => self.seen_outputs.stopped.contains(output),
                    };
                    self.check_content(&next).map(|_| {
                        plan.shown.insert(output.clone());
                        // Only a choice of a wallpaper starts what the user
                        // has stopped.
                        if asked || !stopped {
                            plan.started.insert(output.clone());
                            // What the service does by itself (its start, an undo,
                            // a wallpaper that stands in) is nobody's choice.
                            // The choice before an undone one is the person's again.
                            if asked || again {
                                plan.chosen.insert(output.clone());
                            }
                        }
                    })
                }
            };
            match step {
                Ok(()) => {}
                Err(error) if prepared.named.contains(output) => return Err(error),
                Err(error) => match super::control::error_code(&error, false) {
                    ErrorCode::RecoveryRequired => {
                        plan.postponed.insert(output.clone());
                    }
                    _ => {
                        plan.refused.insert(output.clone(), super::bounded(&error));
                    }
                },
            }
        }
        Ok(plan)
    }

    fn judge_failures(&mut self, desk: &Desk) {
        let verdict = desk.judge(|output| self.stand(output));
        for (output, why) in verdict.by_file {
            self.stand_in(desk, &output, why);
        }
        for undone in verdict.undone {
            self.tell_undone(undone);
        }
    }

    /// Each monitor of a change that was undone says that it does not show what was
    /// chosen, also one that could have, or whose own transaction a later change ended.
    fn tell_undone(&mut self, undone: Undone) {
        let why = undone.why.and_then(|why| why.message);
        let why = why.or_else(|| {
            let output = self.state.outputs.get(&undone.by)?;
            output.last_failure.as_ref()?.message.clone()
        });
        let why = why.unwrap_or_else(|| "it did not come up".into());
        for (output, assignment) in undone.wallpapers {
            let message = if output == undone.by {
                why.clone()
            } else {
                format!("undone together with {}: {why}", undone.by)
            };
            self.note_rejected(&output, &assignment, undone.revision, &message);
        }
    }

    fn stand(&self, output: &str) -> Stand {
        let rests = !self.enabled.contains(output)
            // An output whose process only starts counts as absent in the topology.
            || self.seen_outputs.connected(output) == Some(false);
        Stand {
            owed: self.rejections.owed(output),
            wanted: self.desired.get(output).cloned(),
            progress: if self.output_shows_its_wallpaper(output) {
                Progress::Shows
            } else if rests {
                Progress::Rests
            } else if self.launch_stop(output).is_some() {
                Progress::Failed
            } else {
                Progress::Coming
            },
        }
    }

    /// The wallpaper of the file did not come up on `output`. In a running service it
    /// has gone back to the one before, and that one stands in from now on.
    fn stand_in(&self, desk: &Desk, output: &str, why: Option<Problem>) {
        let Some(now) = self.desired.get(output) else {
            return;
        };
        if desk.name_of(output, now).is_some() {
            // Nothing to go back to: it waits for `recover`.
            return;
        }
        let place = now.preset.as_ref().unwrap_or(&now.project).to_str();
        let known = desk.state().on_screen.get(output).map(ToString::to_string);
        if let Some(shown) = known.or_else(|| place.map(str::to_owned)) {
            desk.fall_back(output, &shown, why);
        }
    }

    /// A monitor whose wallpaper did not come up, with nothing to go back to, gets the
    /// one that ran there last: in this run, else before it.
    fn fall_back_to_last_shown(&self, desk: &Desk) {
        let monitors = desk.state().monitors.clone();
        for (monitor, _) in &monitors {
            let output = monitor.connector();
            let state = self.state.outputs.get(output);
            // It was tried and never came up, or could not even be tried.
            let failed = self.launch_stop(output).is_some()
                && !self.owners(output).has_process()
                && state.is_some_and(|state| {
                    !same_wallpaper(state.confirmed.as_ref(), self.desired.get(output))
                });
            let empty = failed || !self.desired.contains_key(output);
            let stopped = match self.desired.get(output) {
                Some(_) => !self.enabled.contains(output),
                None => self.seen_outputs.stopped.contains(output),
            };
            if empty && !stopped && !self.rejections.owes(output) {
                let why = state.and_then(|state| state.last_failure.clone());
                desk.fall_back_to_last(output, why);
            }
        }
    }

    /// Remembers the wallpapers that have run for a minute. A shorter time does not
    /// count: one that shows and then takes the desktop down is nothing to go back
    /// to.
    pub(super) fn note_last_shown(&mut self, now: Instant) {
        let Some(desk) = self.settings.clone() else {
            return;
        };
        let mut changed = false;
        for (output, attempts) in &self.attempts {
            let since = attempts.running_since();
            let stable = since.is_some_and(|since| {
                now.saturating_duration_since(since) >= crate::restart_policy::STABLE_RUN
            });
            if !stable || !self.output_shows_wanted_assignment(output) {
                continue;
            }
            let assignment = self.desired.get(output);
            let name = assignment.and_then(|assignment| desk.name_of(output, assignment));
            if let Some(name) = name {
                changed |= self.seen_outputs.set_last_shown(output, name);
            }
        }
        if changed && let Err(error) = self.save_output_registry() {
            eprintln!("manager: saving the wallpapers shown last: {error:#}");
        }
    }

    /// Whether the minute of `output` still matters ([`Self::note_last_shown`]).
    pub(super) fn last_shown_is_open(&self, output: &str) -> bool {
        let Some(desk) = &self.settings else {
            return false;
        };
        let assignment = self.desired.get(output);
        let name = assignment.and_then(|assignment| desk.name_of(output, assignment));
        name.is_some_and(|name| !self.seen_outputs.was_last_shown(output, &name))
    }

    /// `output` does not get what the file asks for; its status says `why`.
    fn refuse_output(&mut self, output: &str, why: &str) -> Result<()> {
        eprintln!("manager output {output}: the settings do not act: {why}");
        self.state.outputs.entry(output.to_owned()).or_default();
        self.state.failed(output, ProblemCode::LaunchFailed, why)
    }

    /// The accepted changes reach the file before the service leaves.
    pub(super) fn finish_settings(&mut self, deadline: Instant) {
        if let Some(desk) = self.settings.take() {
            self.judge_failures(&desk);
            desk.end(deadline);
        }
    }
}

#[cfg(test)]
impl Desk {
    /// The service wants what `text` of the file says.
    pub(super) fn has_read(&self, text: &str) -> bool {
        let state = self.state();
        let read = state.settled.as_deref() == Some(text);
        read && !state.stale && !state.taken && state.offer.is_none()
    }

    /// The wallpaper the text that acts, with everything that waits to be written,
    /// means for `output`; `None` while that is still being worked out.
    pub(super) fn wish(&self, output: &str) -> Option<Option<Assignment>> {
        let state = self.state();
        let at_work = state.stale || state.taken || state.offer.is_some() || state.adopting;
        let settled = !at_work && state.failed.is_empty() && state.again.is_empty();
        settled.then(|| state.planned(output))
    }

    /// The desk of `path` with the plan of its text acting, without its thread.
    pub(super) fn acting(path: &Path, monitors: &[&str]) -> (Arc<Self>, Vec<Assignment>) {
        let desk = Self::new(path, None, None).unwrap();
        let named = monitors.iter().map(|name| {
            let name = OneMonitor::parse(name).unwrap();
            (Monitor::new(name, None), Some(true))
        });
        desk.set_monitors(named.collect());
        desk.read_file();
        let text = desk.state().text().unwrap();
        let resolved = desk.with_machine(&text, resolve);
        let shown = resolved.monitors.values().filter_map(|planned| {
            let Planned::Show { assignment, .. } = planned else {
                return None;
            };
            Some(Assignment::from_wire(assignment).unwrap())
        });
        let shown = shown.collect();
        desk.state().resolved = Some(resolved);
        (desk, shown)
    }
}

#[cfg(test)]
#[path = "../tests/manager/settings.rs"]
pub(super) mod tests;
