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
    Change, Machine, Monitor, Planned, ReadError, Resolved, Settings, SettingsFile, Severity,
    UpdateError, edit, read, read_change, resolve,
};
use wlr_control::{
    path_watch::{PathWatch, Waited, Waker},
    protocol::{
        ConfigProblem, ConfigState, ConfigStatus, DesktopMode, ErrorBody, ErrorCode,
        SettingsChange, WallpaperAudio, WithoutEffect,
    },
};
use wlr_host_env::steam::{self, SteamLibraries};

use super::{ApplyOrigin, Assignment, ManagerCommand, Server, control::ControlConn, journal};
use crate::settings_library::SettingsLibrary;

/// How long a change waits for the one before it.
const TURN_WAIT: Duration = Duration::from_secs(5);

/// What the service is to want now, ready for the loop.
pub(super) struct Prepared {
    text: String,
    /// What is new in the text, for the file; none if it came from there.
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
    /// The text that acts: the last one without mistakes, with every accepted
    /// change in it.
    ///
    /// `None`: there was none yet, and what the service showed before stays.
    text: Option<String>,
    /// The monitors seen so far; `true`: connected now.
    monitors: Vec<(Monitor, bool)>,
    resolved: Option<Resolved>,
    taken: bool,
    /// Accepted changes that are not in the file yet.
    unwritten: Vec<Change>,
    problems: Vec<ConfigProblem>,
    failed: Option<String>,
    /// Another set of monitors is to be resolved.
    monitors_changed: bool,
    /// For the loop.
    offer: Option<Prepared>,
    ended: bool,
}

/// The right to prepare; given back when dropped.
struct Turn(Arc<Desk>);

impl Drop for Turn {
    fn drop(&mut self) {
        self.0.state().taken = false;
        self.0.freed.notify_all();
    }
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
            Err(ReadError::Missing) if state.text.is_none() => Vec::new(),
            // Moved aside by an editor: what was known holds.
            Err(ReadError::Missing | ReadError::Busy(_) | ReadError::Interrupted) => return,
            // A cut save or a full disk, no wish for the defaults.
            Ok(text) if text.is_empty() && state.text.is_some() => return,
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
            state.text = Some(String::from_utf8(text).expect("a valid text is Unicode"));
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
            let connected = state.monitors.iter().filter(|(_, connected)| *connected);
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
            let Some(text) = state.text.clone() else {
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
                let mut next = edit(&text, &changes).expect("the acting text is valid");
                for choice in &wanted.choices {
                    let now = read(next.as_bytes()).settings.unwrap_or_default();
                    let placed = choice.placed(&now, machine);
                    next = edit(&next, &placed).expect("the acting text is valid");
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
            text,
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

    /// The service wants it now, and the file is to say so.
    fn adopted(&self, prepared: Prepared) {
        let mut state = self.state();
        state.text = Some(prepared.text);
        state.resolved = Some(prepared.resolved);
        state.unwritten.extend(prepared.changes);
        drop(state);
        self.waker.wake();
    }

    /// The monitors of now; another set is resolved by the thread of the file.
    pub(super) fn set_monitors(&self, monitors: Vec<(Monitor, bool)>) {
        let mut state = self.state();
        if state.monitors != monitors {
            state.monitors = monitors;
            state.monitors_changed = true;
            drop(state);
            self.waker.wake();
        }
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
                None if state.unwritten.is_empty() => ConfigState::Saved {},
                None => ConfigState::Waiting {},
            },
            problems: state.problems.clone(),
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
            let monitors = {
                let mut state = self.state();
                if state.ended {
                    return;
                }
                std::mem::take(&mut state.monitors_changed)
            };
            if saved || monitors {
                let Some(turn) = turn.take().or_else(|| self.turn()) else {
                    self.state().monitors_changed |= monitors;
                    continue;
                };
                self.offer_current(turn, saved);
                wake();
                saved = false;
            }
            let state = self.state();
            if state.ended || state.monitors_changed || !state.unwritten.is_empty() {
                continue;
            }
            drop(state);
            saved = watch.wait(None, &self.waker) == Waited::Changed;
        }
    }

    /// Puts the accepted changes into the file.
    fn write(&self, wake: &dyn Fn()) {
        loop {
            let (changes, base, ended) = {
                let state = self.state();
                let base = state.text.clone().unwrap_or_default();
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
        let Some(text) = self.state().text.clone() else {
            return;
        };
        let resolved = self.with_machine(&text, resolve);
        let mut state = self.state();
        if state.resolved.as_ref() != Some(&resolved) {
            state.offer = Some(Prepared {
                text,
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

/// The desired document of what `resolved` asks for on `outputs`.
fn document(resolved: &Resolved, outputs: impl Fn(&str) -> bool) -> Result<Value> {
    let assignments = resolved.monitors.iter().filter_map(|(output, planned)| {
        let Planned::Show(assignment) = planned else {
            return None;
        };
        outputs(output).then(|| serde_json::to_value(assignment))
    });
    let mut sounds = serde_json::Map::new();
    for (directory, audio) in &resolved.sound {
        let key = directory
            .to_str()
            .context("a wallpaper outside of Unicode")?;
        sounds.insert(key.to_owned(), json!({ "audio": audio }));
    }
    Ok(json!({
        "version": crate::config::CURRENT_VERSION,
        "assignments": assignments.collect::<Result<Vec<_>, _>>()?,
        "wallpapers": sounds,
        "manager": resolved.manager,
    }))
}

/// One command of the service on the way to what the settings ask for.
enum Step {
    /// Assignments of these outputs, with the sound and the service settings.
    Show(BTreeSet<String>, ApplyOrigin),
    Remove(BTreeSet<String>),
    Sound(PathBuf, WallpaperAudio),
    Service,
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
        let offer = self.settings.as_ref().and_then(|desk| desk.take_offer());
        match offer {
            Some(prepared) => self.adopt(&mut ControlConn::internal(), prepared, stop),
            None => Ok(()),
        }
    }

    /// Makes the service want what the settings ask for, touching only what
    /// differs. A wallpaper that is not here now changes nothing on its monitor.
    ///
    /// # Errors
    ///
    /// The change is refused, and everything is as before.
    pub(super) fn adopt(
        &mut self,
        conn: &mut ControlConn<'_>,
        prepared: Prepared,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        let desk = self.settings.clone().context("no settings file")?;
        let resolved = &prepared.resolved;
        let mut steps = self.steps(&prepared)?.into_iter();
        let touched = self.touched(steps.as_slice());
        conn.set_change(touched, prepared.without_effect.clone());
        // The first step answers the client. It is the one that can be refused.
        let mut lost_reply = None;
        match steps.next() {
            Some(step) => match self.take_step(conn, step, resolved, stop) {
                Err(error) if error.is::<super::control::ReplyWriteFailed>() => {
                    // Accepted all the same: the client is gone, the change is not.
                    lost_reply = Some(error);
                }
                result => result?,
            },
            None => conn.finish(self)?,
        }
        for step in steps {
            self.run_accepted_work();
            let conn = &mut ControlConn::internal();
            if let Err(error) = self.take_step(conn, step, resolved, stop) {
                journal(&format!(
                    "manager: a part of the settings does not act: {error:#}"
                ));
            }
        }
        let mode = match resolved.automatic {
            DesktopMode::Off => super::desktop_policy::Mode::Off,
            DesktopMode::Auto => super::desktop_policy::Mode::Auto,
        };
        if self.desktop.mode != mode {
            self.configure_desktop(mode)?;
        }
        desk.adopted(prepared);
        lost_reply.map_or(Ok(()), Err)
    }

    fn steps(&self, prepared: &Prepared) -> Result<Vec<Step>> {
        let resolved = &prepared.resolved;
        let mut shown = BTreeSet::new();
        let mut removed = BTreeSet::new();
        let mut origin = ApplyOrigin::Requested;
        for (output, planned) in &resolved.monitors {
            let now = self.desired.get(output);
            match planned {
                Planned::Show(assignment) => {
                    let next = Assignment::from_wire(assignment)?;
                    let same_wallpaper = now.is_some_and(|now| {
                        (&now.project, &now.preset) == (&next.project, &next.preset)
                    });
                    let chosen = prepared.chosen.contains(output);
                    if chosen || !same_wallpaper {
                        origin = ApplyOrigin::Chosen;
                    }
                    if chosen || now != Some(&next) {
                        shown.insert(output.clone());
                    }
                }
                Planned::Nothing if now.is_some() => {
                    removed.insert(output.clone());
                }
                Planned::Nothing | Planned::Absent { .. } => {}
            }
        }
        let mut sounds = Vec::new();
        for (directory, audio) in &resolved.sound {
            let next = crate::config::WallpaperAudio::from_wire(audio)?;
            if next != self.wallpapers.audio(directory) {
                sounds.push(Step::Sound(directory.clone(), audio.clone()));
            }
        }
        let manager = json!({ "manager": resolved.manager });
        let service = crate::config::power::ManagerPower::from_document(&manager)?
            .is_some_and(|next| next != self.desktop.manager());

        let mut steps = Vec::new();
        if shown.is_empty() {
            steps.extend((!removed.is_empty()).then_some(Step::Remove(removed)));
            steps.extend(sounds);
            steps.extend(service.then_some(Step::Service));
        } else {
            steps.push(Step::Show(shown, origin));
            steps.extend((!removed.is_empty()).then_some(Step::Remove(removed)));
        }
        Ok(steps)
    }

    /// The outputs whose picture or sound the steps touch.
    fn touched(&self, steps: &[Step]) -> BTreeSet<String> {
        let mut touched = BTreeSet::new();
        for step in steps {
            match step {
                Step::Show(outputs, _) => touched.extend(outputs.iter().cloned()),
                Step::Sound(directory, _) => {
                    touched.extend(self.enabled_outputs_of_wallpaper(directory));
                }
                Step::Remove(_) | Step::Service => {}
            }
        }
        touched
    }

    fn take_step(
        &mut self,
        conn: &mut ControlConn<'_>,
        step: Step,
        resolved: &Resolved,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        match step {
            Step::Show(outputs, origin) => {
                let config = document(resolved, |output| outputs.contains(output))?;
                let command = ManagerCommand::Apply {
                    config,
                    outputs: Some(outputs),
                    origin,
                };
                self.request_with(conn, command, stop)
            }
            Step::Remove(outputs) => self.remove_assignments(conn, &outputs, stop),
            Step::Sound(directory, audio) => {
                self.set_wallpaper_audio(conn, directory, &audio, None, stop)
            }
            Step::Service => self.set_settings(conn, resolved.manager.clone(), stop),
        }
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
