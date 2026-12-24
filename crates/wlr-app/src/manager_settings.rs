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
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use wlr_config::{
    Absent, Change, Machine, Monitor, Planned, ReadError, Resolved, Settings, SettingsFile,
    Severity, UpdateError, edit, read, read_change, resolve,
};
use wlr_control::{
    path_watch::{PathWatch, Waited, Waker},
    protocol::{
        AbsentCode, AbsentWallpaper, ConfigProblem, ConfigState, ConfigStatus, DesktopMode,
        ErrorBody, ErrorCode, RejectedCode, SettingsChange, Status, TransactionPhase,
        WithoutEffect,
    },
};
use wlr_host_env::steam::{self, SteamLibraries};

use super::{
    ApplyOrigin, Assignment, ManagerCommand, Server,
    control::{ControlConn, ReplyWriteFailed},
    journal,
};
use crate::{restart_policy::retry_delay, settings_library::SettingsLibrary};

/// How long a change waits for the one before it.
const TURN_WAIT: Duration = Duration::from_secs(5);

/// What the service is to want now, ready for the loop.
pub(super) struct Prepared {
    /// What is new, for the file; none if it came from there.
    changes: Vec<Change>,
    resolved: Resolved,
    /// Outputs a wallpaper was chosen for, even the same one.
    chosen: BTreeSet<String>,
    without_effect: Vec<WithoutEffect>,
    /// Nobody else prepares anything until this is adopted or dropped.
    _turn: Turn,
}

/// The settings as the threads of the service share them.
pub(super) struct Desk {
    file: SettingsFile,
    home: Option<PathBuf>,
    state: Mutex<State>,
    freed: Condvar,
    /// Wakes the thread of the file.
    waker: Waker,
}

#[derive(Default)]
struct State {
    /// The last text of the file without mistakes, with every change that is on
    /// its way there.
    ///
    /// `None`: there was none yet, and what the service showed before stays.
    settled: Option<String>,
    /// Accepted changes that wait for their picture, oldest first. They act on
    /// top of `settled`.
    waiting: Vec<Waiting>,
    /// Shown changes that are not in the file yet.
    unwritten: Vec<Change>,
    /// The monitors seen so far, and whether each is connected, if that is known.
    monitors: Vec<(Monitor, Option<bool>)>,
    resolved: Option<Resolved>,
    taken: bool,
    problems: Vec<ConfigProblem>,
    failed: Option<String>,
    /// The text or the monitors are not what was resolved last.
    stale: bool,
    /// How often in a row the service has refused what the file asks for (an
    /// output is still busy with an earlier process). It is offered again.
    refusals: u8,
    /// For the loop.
    offer: Option<Prepared>,
    ended: bool,
}

/// An accepted change until every monitor it touches has shown it. It goes into
/// the file as a whole, or not at all.
struct Waiting {
    revision: u64,
    outputs: BTreeSet<String>,
    /// Outputs that another command took over before they showed it.
    superseded: BTreeSet<String>,
    /// One of its monitors has shown it.
    shown: bool,
    changes: Vec<Change>,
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
        let changes = self.waiting.iter().flat_map(|change| &change.changes);
        let changes: Vec<_> = changes.cloned().collect();
        Some(edited(self.settled.as_ref()?, &changes))
    }

    /// Changes go into the file in their order: one that waits holds up the
    /// ones after it.
    fn write_shown(&mut self) {
        let done = |change: &&Waiting| change.outputs.is_empty() && change.superseded.is_empty();
        let shown = self.waiting.iter().take_while(done).count();
        for change in self.waiting.drain(..shown) {
            let settled = self.settled.as_deref().unwrap_or_default();
            self.settled = Some(edited(settled, &change.changes));
            self.unwritten.extend(change.changes);
        }
    }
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
    pub(super) fn new(path: &Path) -> Result<Arc<Self>> {
        let waker = Waker::new().context("preparing the settings file")?;
        Ok(Arc::new(Self {
            file: SettingsFile::new(path),
            home: wlr_host_env::user_dirs::home(wlr_host_env::user_dirs::Os::CURRENT, &|name| {
                std::env::var_os(name)
            }),
            state: Mutex::default(),
            freed: Condvar::new(),
            waker,
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("nobody panics with the settings")
    }

    /// The text becomes the acting one if it has no mistakes.
    fn take_text(&self, text: Result<Vec<u8>, ReadError>) {
        let mut state = self.state();
        let text = match text {
            // No file at the start: everything is as by default.
            Err(ReadError::Missing) if state.settled.is_none() => Vec::new(),
            // Moved aside by an editor: what was known holds.
            Err(ReadError::Missing | ReadError::Busy(_) | ReadError::Interrupted) => return,
            // A cut save or a full disk, no wish for the defaults.
            Ok(text) if text.is_empty() && state.settled.is_some() => return,
            Ok(text) => text,
            Err(error) => {
                state.failed = Some(error.to_string());
                return;
            }
        };
        state.problems = read(&text)
            .problems
            .iter()
            .filter(|problem| problem.severity() == Severity::Error)
            .map(|problem| ConfigProblem {
                line: problem.place.line,
                column: problem.place.column,
                key: problem.key.clone(),
                code: problem.kind.code().to_owned(),
            })
            .collect();
        if state.problems.is_empty() {
            state.failed = None;
            state.settled = Some(String::from_utf8(text).expect("a valid text is Unicode"));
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

    /// Reads a client's request on the text of now.
    pub(super) fn prepare(
        self: &Arc<Self>,
        change: &SettingsChange,
    ) -> Result<Prepared, ErrorBody> {
        let turn = self.turn().ok_or_else(|| {
            ErrorBody::new(
                ErrorCode::Busy,
                "another change of the settings is on its way",
            )
        })?;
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
                let reason = state.failed.as_deref().unwrap_or("not read yet");
                let message = format!("{}: {reason}", self.file.path().display());
                return Err(ErrorBody::new(ErrorCode::ConfigInvalid, message));
            };
            text
        };
        if self.file.is_read_only() {
            let message = format!("{} is read-only", self.file.path().display());
            return Err(ErrorBody::new(ErrorCode::ConfigReadOnly, message));
        }
        let wanted = self
            .with_machine(&text, |settings, machine| {
                let wanted = read_change(change, settings, machine)?;
                let mut changes = wanted.changes.clone();
                let mut next = edited(&text, &changes);
                for choice in &wanted.choices {
                    let now = read(next.as_bytes()).settings.unwrap_or_default();
                    let placed = choice.placed(&now, machine);
                    next = edited(&next, &placed);
                    changes.extend(placed);
                }
                Ok((wanted, changes, next))
            })
            .map_err(|refusals: Vec<wlr_config::Refusal>| {
                let refused: Box<[_]> = refusals.iter().map(wlr_config::Refusal::wire).collect();
                let keys: Vec<_> = refused.iter().map(|refused| refused.key.as_str()).collect();
                let message = format!("these keys do not fit: {}", keys.join(", "));
                let mut body = ErrorBody::new(ErrorCode::ChangeRefused, message);
                body.refused = refused;
                body
            })?;
        let (wanted, changes, text) = wanted;
        Ok(Prepared {
            resolved: self.with_machine(&text, resolve),
            changes,
            chosen: wanted.wallpaper_chosen_for().map(str::to_owned).collect(),
            without_effect: wanted
                .without_effect
                .into_iter()
                .map(|(key, kind)| WithoutEffect { key, kind })
                .collect(),
            _turn: turn,
        })
    }

    /// The service wants it since `revision`. It goes into the file once all of
    /// `outputs` have shown it.
    fn adopted(&self, prepared: Prepared, revision: u64, outputs: BTreeSet<String>) {
        let mut state = self.state();
        state.resolved = Some(prepared.resolved);
        state.refusals = 0;
        if !prepared.changes.is_empty() {
            let mut changes = Vec::new();
            // Nobody has seen the choice this one replaces: they are one, also
            // when the new one fails.
            state.waiting.retain_mut(|older| {
                let replaced = !older.shown
                    && older.outputs.is_empty()
                    && !older.superseded.is_empty()
                    && older.superseded.is_subset(&outputs);
                if replaced {
                    changes.append(&mut older.changes);
                }
                !replaced
            });
            changes.extend(prepared.changes);
            state.waiting.push(Waiting {
                revision,
                outputs,
                superseded: BTreeSet::new(),
                shown: false,
                changes,
            });
        }
        state.write_shown();
        drop(state);
        self.waker.wake();
    }

    /// The service could not take what the file asks for.
    fn refused(&self) {
        let mut state = self.state();
        state.refusals = state.refusals.saturating_add(1);
        drop(state);
        self.waker.wake();
    }

    /// The change of `output` accepted at `revision` or before has ended. One
    /// that did not come to a picture is undone as a whole: the text acts
    /// without it, also on the other monitors.
    pub(super) fn ended(
        &self,
        output: &str,
        revision: u64,
        phase: TransactionPhase,
        code: Option<RejectedCode>,
    ) {
        let mut state = self.state();
        let Some(index) = state
            .waiting
            .iter()
            .position(|change| change.revision <= revision && change.outputs.contains(output))
        else {
            return;
        };
        let change = &mut state.waiting[index];
        match phase {
            TransactionPhase::Failed if code == Some(RejectedCode::Superseded) => {
                change.outputs.remove(output);
                change.superseded.insert(output.to_owned());
            }
            // The change itself did not fail: a wallpaper stopped before it waits
            // for `recover`, and will show with it.
            TransactionPhase::Failed if code == Some(RejectedCode::RecoveryRequired) => {
                change.outputs.remove(output);
            }
            TransactionPhase::Failed => {
                state.waiting.remove(index);
                state.stale = true;
            }
            _ => {
                change.outputs.remove(output);
                change.shown = true;
            }
        }
        state.write_shown();
        drop(state);
        self.waker.wake();
    }

    /// What a finished command took over from a change and did not choose anew
    /// (a stop, a `recover`) does not hold it up.
    fn let_superseded_go(&self) {
        let mut state = self.state();
        if state
            .waiting
            .iter()
            .all(|change| change.superseded.is_empty())
        {
            return;
        }
        for change in &mut state.waiting {
            change.superseded.clear();
        }
        state.write_shown();
        drop(state);
        self.waker.wake();
    }

    /// There will be no picture in this session: the accepted changes are
    /// written as they are.
    pub(super) fn wait_no_more(&self) {
        let mut state = self.state();
        for change in &mut state.waiting {
            change.outputs.clear();
            change.superseded.clear();
        }
        state.write_shown();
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
                for change in &mut state.waiting {
                    change.outputs.remove(monitor.connector());
                }
            }
        }
        state.write_shown();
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
            state: match &state.failed {
                Some(reason) => ConfigState::Failed {
                    reason: reason.clone(),
                },
                None if state.unwritten.is_empty() && state.waiting.is_empty() => {
                    ConfigState::Saved {}
                }
                None => ConfigState::Waiting {},
            },
            problems: state.problems.clone(),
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
            let name = planned.and_then(Planned::wallpaper);
            output.wallpaper = name.map(ToString::to_string);
            output.absent = match planned {
                Some(Planned::Absent { why, .. }) => Some(absent(why)),
                _ => None,
            };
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
        let mut saved = true;
        let mut turn = first;
        loop {
            self.write(wake);
            let stale = {
                let mut state = self.state();
                if state.ended {
                    return;
                }
                std::mem::take(&mut state.stale)
            };
            if saved || stale {
                let Some(turn) = turn.take().or_else(|| self.turn()) else {
                    self.state().stale |= stale;
                    continue;
                };
                self.offer_current(turn, saved);
                wake();
                saved = false;
            }
            let state = self.state();
            if state.ended || state.stale || !state.unwritten.is_empty() {
                continue;
            }
            let again = (state.refusals > 0).then(|| retry_delay(state.refusals));
            drop(state);
            let until = again.map(|delay| Instant::now() + delay);
            saved = watch.wait(again, &self.waker) == Waited::Changed;
            if until.is_some_and(|until| Instant::now() >= until) {
                self.state().stale = true;
            }
        }
    }

    /// Puts the accepted changes into the file.
    fn write(&self, wake: &dyn Fn()) {
        loop {
            let (changes, base, ended) = {
                let state = self.state();
                let base = state.settled.clone().unwrap_or_default();
                (state.unwritten.clone(), base, state.ended)
            };
            if changes.is_empty() {
                return;
            }
            let failed = match self.file.update(&base, &changes, &self.waker) {
                Ok(_) => None,
                // Woken by the next change or by the end: once more, at once.
                Err(UpdateError::Read(ReadError::Interrupted)) => continue,
                Err(UpdateError::Read(ReadError::Busy(_))) if !ended => continue,
                Err(error) => {
                    journal(&format!("manager: the settings are not saved: {error}"));
                    Some(error.to_string())
                }
            };
            let mut state = self.state();
            state.unwritten.drain(..changes.len());
            state.failed = failed;
            drop(state);
            self.freed.notify_all();
            wake();
        }
    }

    /// Resolves the text, first read again if the person `saved` it, and leaves
    /// it to the loop if it asks for something else than before.
    fn offer_current(&self, turn: Turn, saved: bool) {
        // Before the turn came, another change may have been accepted: the file
        // is read once that is in it, and its own write is seen by the watch.
        if !self.state().unwritten.is_empty() {
            return;
        }
        if saved {
            let text = self.file.read(&self.waker);
            self.take_text(text);
        }
        let Some(text) = self.state().text() else {
            return;
        };
        let resolved = self.with_machine(&text, resolve);
        let mut state = self.state();
        if state.resolved.as_ref() != Some(&resolved) {
            state.offer = Some(Prepared {
                changes: Vec::new(),
                resolved,
                chosen: BTreeSet::new(),
                without_effect: Vec::new(),
                _turn: turn,
            });
        }
    }

    /// Ends the thread once the accepted changes are in the file, or at
    /// `deadline`.
    pub(super) fn end(&self, deadline: Instant) {
        self.wait_no_more();
        let mut state = self.state();
        state.ended = true;
        let offer = state.offer.take();
        drop(state);
        // Outside of the lock: it gives the turn back.
        drop(offer);
        self.freed.notify_all();
        self.waker.wake();
        let mut state = self.state();
        while !state.unwritten.is_empty() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                journal("manager: the last change of the settings is not in the file");
                return;
            }
            (state, _) = self
                .freed
                .wait_timeout(state, left)
                .expect("nobody panics with the settings");
        }
    }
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

/// The desired document of what `resolved` asks for on `outputs`.
fn document(resolved: &Resolved, outputs: impl Fn(&str) -> bool) -> Result<Value> {
    let assignments = resolved.monitors.iter().filter_map(|(output, planned)| {
        let Planned::Show { assignment, .. } = planned else {
            return None;
        };
        outputs(output).then(|| serde_json::to_value(assignment))
    });
    let mut sounds = serde_json::Map::new();
    for (directory, sound) in &resolved.sound {
        let key = directory
            .to_str()
            .context("a wallpaper outside of Unicode")?;
        sounds.insert(key.to_owned(), json!({ "audio": sound.audio }));
    }
    Ok(json!({
        "version": crate::config::CURRENT_VERSION,
        "assignments": assignments.collect::<Result<Vec<_>, _>>()?,
        "wallpapers": sounds,
        "manager": resolved.manager,
    }))
}

impl Server {
    /// Reads the settings file from now on, and follows it.
    pub(super) fn follow_settings(&mut self, path: &Path) -> Result<()> {
        let desk = Desk::new(path)?;
        desk.set_monitors(self.seen_outputs.monitors());
        let waker = self.waker.clone();
        desk.keep(move || waker.wake())?;
        self.settings = Some(desk);
        Ok(())
    }

    /// Takes what the thread of the file has prepared.
    pub(super) fn poll_settings(&mut self, stop: &wlr_platform::StopToken) -> Result<()> {
        let Some(desk) = self.settings.clone() else {
            return Ok(());
        };
        desk.let_superseded_go();
        match desk.take_offer() {
            Some(prepared) => self
                .adopt(&mut ControlConn::internal(), prepared, stop)
                .inspect_err(|_| desk.refused()),
            None => Ok(()),
        }
    }

    /// Makes the service want what the settings ask for, in one revision and
    /// touching only what differs. A wallpaper that is not here now changes
    /// nothing on its monitor.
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
        let resolved = &prepared.resolved;
        let mut shown = BTreeSet::new();
        let mut removed = BTreeSet::new();
        let mut chosen = BTreeSet::new();
        for (output, planned) in &resolved.monitors {
            let now = self.desired.get(output);
            match planned {
                Planned::Show { assignment, .. } => {
                    let next = Assignment::from_wire(assignment)?;
                    let same_wallpaper = now.is_some_and(|now| {
                        (&now.project, &now.preset) == (&next.project, &next.preset)
                    });
                    if prepared.chosen.contains(output) || !same_wallpaper {
                        chosen.insert(output.clone());
                    }
                    if chosen.contains(output) || now != Some(&next) {
                        shown.insert(output.clone());
                    }
                }
                Planned::Nothing if now.is_some() => {
                    removed.insert(output.clone());
                }
                Planned::Nothing | Planned::Absent { .. } => {}
            }
        }
        let mut touched = shown.clone();
        let mut sound_changes = false;
        for (directory, sound) in &resolved.sound {
            let next = crate::config::WallpaperAudio::from_wire(&sound.audio)?;
            if next != self.wallpapers.audio(directory) {
                sound_changes = true;
                touched.extend(self.enabled_outputs_of_wallpaper(directory));
            }
        }
        touched.retain(|output| !removed.contains(output));
        let document = document(resolved, |output| shown.contains(output))?;
        let service_changes = crate::config::power::ManagerPower::from_document(&document)?
            .is_some_and(|next| next != self.desktop.manager());
        let mode = match resolved.automatic {
            DesktopMode::Off => super::desktop_policy::Mode::Off,
            DesktopMode::Auto => super::desktop_policy::Mode::Auto,
        };
        conn.set_change(touched.clone(), prepared.without_effect.clone());

        let same = shown.is_empty() && removed.is_empty() && !sound_changes && !service_changes;
        let result = if same {
            conn.finish(self)
        } else {
            let command = ManagerCommand::Apply {
                config: document,
                outputs: None,
                origin: ApplyOrigin::Requested,
                removed,
                chosen,
            };
            self.request_with(conn, command, stop)
        };
        // Accepted all the same if the client is gone.
        let lost_reply = match result {
            Err(error) if !error.is::<ReplyWriteFailed>() => return Err(error),
            result => result,
        };
        if service_changes {
            // The parked processes stay as far as the new settings keep them
            // (`Server::keep_parked`).
            self.recovery.close_spare_window("manager settings changed");
        }
        if self.desktop.mode != mode {
            self.configure_desktop(mode)?;
        }
        touched.retain(|output| self.rejections.owes(output));
        desk.adopted(prepared, self.revision, touched);
        lost_reply
    }

    /// The accepted changes reach the file before the service leaves.
    pub(super) fn finish_settings(&mut self, deadline: Instant) {
        if let Some(desk) = self.settings.take() {
            desk.end(deadline);
        }
    }
}

#[cfg(test)]
#[path = "../tests/manager/settings.rs"]
mod tests;
