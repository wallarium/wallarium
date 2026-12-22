//! The wallpaper and Plasma's desktop window under KWin.
//!
//! plasmashell draws the desktop (its picture, icons, widgets) in a layer
//! surface of the same layer as the wallpaper, so one of the two covers the
//! other. Which one belongs on top depends on the wallpaper type the user
//! chose in Plasma: [`WALLPAPER_PLUGIN`] (shipped with this engine) paints
//! nothing, and Plasma's window then belongs above the wallpaper with its
//! icons; every other type is opaque, and the wallpaper belongs above it and
//! hides the icons ([`crate::StackingWarning::DesktopIconsHidden`]).
//!
//! One connection to the session bus:
//! 1. a KWin script (`kwin_desktop.js`) holds the order inside KWin, where a
//!    click that raises Plasma's window can be undone before the next frame,
//!    and reports the outputs and their desktop windows;
//! 2. plasmashell answers which wallpaper type each output has
//!    (`evaluateScript`), asked again after `wallpaperChanged` (Plasma's
//!    settings), an announcement of this engine's type (any change to or from
//!    it, also by a script, which Plasma does not signal), a new plasmashell,
//!    or a report that names other outputs, desktop windows or
//!    another activity (each activity has its own desktop);
//! 3. a changed answer reloads the script with the new set of outputs: one
//!    loaded script has one set of rules.
//!
//! Only the current owner of `org.kde.KWin` may report and only the owner of
//! `org.kde.plasmashell` is asked and heard. Nothing is written to Plasma's
//! configuration.
use std::{
    collections::{BTreeMap, BTreeSet},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::Path,
    sync::{Arc, Mutex},
    task::Waker,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use serde::Deserialize;

use super::kwin_script::{self, KWIN_NAME, LoadedScript};
use super::reconnect::{self, Backoff};
use super::shell_feed::{Link, is_member, owner_change};
use super::snapshot::MAX_OUTPUTS;
use super::{DesktopError, PlasmaEndpoint};
use crate::dbus::{Connection, ERROR, METHOD_CALL, METHOD_RETURN, Message, Next, SIGNAL, strings};
use crate::desktop_stacking::{DesktopManager, DesktopStacking, StackingRule};

/// Id of the Plasma wallpaper type that lets the wallpaper through
/// (`crates/wlr-gui/data/plasma`).
const WALLPAPER_PLUGIN: &str = "io.github.wallarium";
const SHELL_NAME: &str = "org.kde.plasmashell";
const SHELL_PATH: &str = "/PlasmaShell";
const SHELL: &str = "org.kde.PlasmaShell";
/// Where the script delivers its reports.
const REPORT_PATH: &str = "/io/github/wallarium/KWinDesktop";
const REPORT_INTERFACE: &str = "io.github.wallarium.KWinDesktop1";
const REPORT: &str = "Desktop";
/// The name and the call (on the same object) by which that wallpaper type
/// announces that it came to a desktop or left it (`Announce.qml`).
const ANNOUNCE_NAME: &str = "io.github.wallarium.Desktop";
const TYPE_CHANGED: &str = "TypeChanged";
/// Largest message accepted: a report or an answer has a few short fields
/// per output.
const MAX_MESSAGE: usize = 64 << 10;
/// A started script that sends no report within this bound failed.
const FIRST_REPORT: Duration = Duration::from_secs(10);
/// plasmashell maps its desktop windows before its scripting knows them all:
/// an output with a desktop window but no answer is asked about again after
/// [`ASK_AGAIN`], at most [`MAX_ASKS`] times per question.
const ASK_AGAIN: Duration = Duration::from_secs(1);
const MAX_ASKS: u32 = 10;

/// The desktop part of the script, with `"__TRANSPARENT__"` to fill in.
const SCRIPT: &str = include_str!("kwin_desktop.js");

/// The script part for a set of transparent outputs (`None`: not known yet).
fn script(transparent: Option<&BTreeSet<String>>) -> String {
    let rules = serde_json::to_string(&transparent).expect("a set of strings serializes");
    SCRIPT.replace("\"__TRANSPARENT__\"", &rules)
}

/// What plasmashell runs: the wallpaper type of every output in `names` on
/// the current activity, `null` where it has no desktop yet.
fn question(names: &BTreeSet<&str>) -> String {
    let names = serde_json::to_string(names).expect("a set of strings serializes");
    format!(
        "print(JSON.stringify({names}.map((name) => {{ \
         const screen = screenForConnector(name); \
         const desktop = screen < 0 ? null : desktopForScreen(screen); \
         return [name, desktop ? desktop.wallpaperPlugin : null]; }})))"
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct Report {
    version: u32,
    /// Plugin name of the script that wrote it.
    script: String,
    activity: String,
    outputs: Vec<ReportedOutput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct ReportedOutput {
    name: String,
    /// Plasma has a desktop window here.
    plasma: bool,
    /// The wallpaper has a surface here.
    wallpaper: bool,
    /// The order is the one the script's rules ask for.
    held: bool,
}

impl Report {
    fn parse(text: &str) -> Result<Self, DesktopError> {
        let report: Self = serde_json::from_str(text)?;
        if report.version != 1 || report.outputs.len() > MAX_OUTPUTS {
            return Err(DesktopError::Message(
                "unsupported KWin desktop report".into(),
            ));
        }
        Ok(report)
    }

    /// The outputs with a Plasma desktop window.
    fn plasma_outputs(&self) -> BTreeSet<&str> {
        self.outputs
            .iter()
            .filter(|output| output.plasma)
            .map(|output| output.name.as_str())
            .collect()
    }

    /// Whether `other` has the same desktops, so an answer still holds.
    fn same_desktops(&self, other: &Self) -> bool {
        self.activity == other.activity && self.plasma_outputs() == other.plasma_outputs()
    }

    /// The profile of every output with a wallpaper.
    fn profiles(&self, transparent: &BTreeSet<String>) -> Profiles {
        self.outputs
            .iter()
            .filter(|output| output.wallpaper)
            .map(|output| {
                let rule = if !output.plasma {
                    StackingRule::Bottom
                } else if transparent.contains(&output.name) {
                    StackingRule::BelowManager
                } else {
                    StackingRule::AboveManager
                };
                let profile = DesktopStacking {
                    manager: output.plasma.then_some(DesktopManager::Plasma),
                    rule,
                    held: output.held,
                    // KWin takes every raise: there is no budget to spend.
                    budget_spent: false,
                };
                (output.name.clone(), profile)
            })
            .collect()
    }
}

type Profiles = BTreeMap<String, DesktopStacking>;

/// What plasmashell said about the outputs of a [`question`]: whether the
/// desktop lets the wallpaper through. An output it has no desktop for yet
/// is absent.
#[derive(Debug, Default, PartialEq, Eq)]
struct Answer(BTreeMap<String, bool>);

impl Answer {
    fn parse(text: &str) -> Result<Self, DesktopError> {
        let outputs: Vec<(String, Option<String>)> = serde_json::from_str(text)?;
        Ok(Self(
            outputs
                .into_iter()
                .filter_map(|(name, plugin)| Some((name, plugin? == WALLPAPER_PLUGIN)))
                .collect(),
        ))
    }

    fn covers(&self, names: &BTreeSet<&str>) -> bool {
        names.iter().all(|name| self.0.contains_key(*name))
    }

    /// The rules after this answer: outputs it does not name keep theirs, so
    /// a restarting plasmashell finds its desktop still above the wallpaper.
    fn applied_to(self, rules: Option<&BTreeSet<String>>) -> BTreeSet<String> {
        let mut rules = rules.cloned().unwrap_or_default();
        for (name, transparent) in self.0 {
            if transparent {
                rules.insert(name);
            } else {
                rules.remove(&name);
            }
        }
        rules
    }
}

/// The running watcher; dropping it unloads the script.
pub struct PlasmaDesktop {
    stop: UnixStream,
    join: Option<JoinHandle<()>>,
    profiles: Arc<Mutex<Profiles>>,
}

impl PlasmaDesktop {
    /// Holds the order on one thread; `wake` is woken when a profile changes.
    ///
    /// # Errors
    /// The stop socket or the thread could not be created.
    pub fn start(endpoint: PlasmaEndpoint, wake: Waker) -> Result<Self, DesktopError> {
        let (stop, read_stop) = UnixStream::pair()?;
        let profiles = Arc::new(Mutex::new(Profiles::new()));
        let shared = Arc::clone(&profiles);
        let join = thread::Builder::new()
            .name("plasma-desktop".into())
            .spawn(move || {
                let publish = |next: Profiles| {
                    let mut current = shared.lock().expect("plasma profiles poisoned");
                    if *current != next {
                        *current = next;
                        drop(current);
                        wake.wake_by_ref();
                    }
                };
                reconnect::run(
                    &read_stop,
                    Backoff::DEFAULT,
                    |_state, _epoch| publish(Profiles::new()),
                    |_epoch| {
                        session(&endpoint.bus, &endpoint.runtime, &read_stop, &publish)
                            .inspect_err(|error| eprintln!("manager: Plasma desktop: {error}"))
                    },
                );
            })?;
        Ok(Self {
            stop,
            join: Some(join),
            profiles,
        })
    }

    /// Where the wallpaper of `output` stands; `None` while it has no
    /// surface there or KWin has not reported.
    pub fn stacking(&self, output: &str) -> Option<DesktopStacking> {
        self.profiles
            .lock()
            .expect("plasma profiles poisoned")
            .get(output)
            .copied()
    }
}

impl Drop for PlasmaDesktop {
    fn drop(&mut self) {
        let _ = self.stop.shutdown(Shutdown::Both);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// One connection lifetime; `Ok(false)` once `stop` is shut down.
fn session(
    bus: &Path,
    runtime: &Path,
    stop: &UnixStream,
    publish: &dyn Fn(Profiles),
) -> Result<bool, DesktopError> {
    let stream = super::ipc::connect_owned(bus, "D-Bus session bus")?;
    let mut connection = Connection::new(stream, stop, MAX_MESSAGE);
    let Some(unique) = connection.authenticate()? else {
        return Ok(false);
    };
    let mut link = Link::new(&mut connection);
    let Some(kwin) = link.watch_owner(KWIN_NAME)? else {
        return Ok(false);
    };
    let Some(shell) = link.watch_owner(SHELL_NAME)? else {
        return Ok(false);
    };
    let changed = format!(
        "type='signal',sender='{SHELL_NAME}',path='{SHELL_PATH}',interface='{SHELL}',member='wallpaperChanged'"
    );
    if link.add_match(&changed)?.is_none() || link.own_name(ANNOUNCE_NAME)?.is_none() {
        return Ok(false);
    }
    let mut desktop = Desktop {
        runtime,
        unique,
        kwin,
        shell,
        script: None,
        loads: 0,
        transparent: None,
        report: None,
        question: Question::Asked,
    };
    let result = desktop.run(&mut link, publish);
    if let Some(script) = desktop.script.take() {
        script.unload(&mut link, desktop.kwin.as_deref().unwrap_or(KWIN_NAME));
    }
    result.map(|()| false)
}

/// Whether plasmashell still has to be asked about the reported outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Question {
    /// The last answer stands (or nothing is reported yet).
    Asked,
    /// plasmashell did not answer in time. Its late answer, or its end,
    /// opens the question again.
    Late,
    /// Ask at `at`; `asks` incomplete answers came before.
    Open { at: Instant, asks: u32 },
}

impl Question {
    fn now() -> Self {
        Self::Open {
            at: Instant::now(),
            asks: 0,
        }
    }
}

struct Desktop<'a> {
    runtime: &'a Path,
    unique: String,
    kwin: Option<String>,
    shell: Option<String>,
    script: Option<LoadedScript>,
    /// Scripts loaded so far: KWin drops an unloaded script later, so every
    /// load needs a name of its own.
    loads: u32,
    /// The rules of the loaded script.
    transparent: Option<BTreeSet<String>>,
    /// The last report of the loaded script.
    report: Option<Report>,
    question: Question,
}

impl Desktop<'_> {
    /// Runs until stopped (`Ok`) or the connection is lost.
    fn run(
        &mut self,
        link: &mut Link<'_, '_>,
        publish: &dyn Fn(Profiles),
    ) -> Result<(), DesktopError> {
        let mut first_by = None;
        loop {
            if self.script.is_none() && self.kwin.is_some() {
                if self.load(link)?.is_none() {
                    return Ok(());
                }
                first_by = Some(Instant::now() + FIRST_REPORT);
            }
            let ask_at = match self.question {
                Question::Open { at, .. } if self.report.is_some() => Some(at),
                _ => None,
            };
            if ask_at.is_some_and(|at| at <= Instant::now()) {
                if self.ask(link)?.is_none() {
                    return Ok(());
                }
                continue;
            }
            match link.next(first_by.into_iter().chain(ask_at).min())? {
                Next::Stop => return Ok(()),
                Next::Timeout if first_by.is_some_and(|by| by <= Instant::now()) => {
                    return Err(DesktopError::Message("KWin sent no desktop report".into()));
                }
                Next::Timeout => {}
                Next::Message(message) => {
                    if self.handle(link, &message)? {
                        first_by = None;
                        if let (Some(report), Some(transparent)) = (&self.report, &self.transparent)
                        {
                            publish(report.profiles(transparent));
                        }
                    }
                }
            }
        }
    }

    fn load(&mut self, link: &mut Link<'_, '_>) -> Result<Option<()>, DesktopError> {
        let owner = self.kwin.as_deref().unwrap_or(KWIN_NAME);
        self.loads += 1;
        let plugin = kwin_script::plugin_name("desktop", &self.unique)
            .map(|name| format!("{name}-{}", self.loads))
            .ok_or(DesktopError::Message("unexpected unique bus name".into()))?;
        let text = kwin_script::text(&script(self.transparent.as_ref()), &self.unique, &plugin);
        self.script = LoadedScript::load(link, owner, self.runtime, plugin, &text)?;
        Ok(self.script.is_some().then_some(()))
    }

    /// Asks plasmashell and, when the rules change, removes the script; the
    /// caller loads the next one. `None` on stop.
    fn ask(&mut self, link: &mut Link<'_, '_>) -> Result<Option<()>, DesktopError> {
        let asks = match self.question {
            Question::Open { asks, .. } => asks + 1,
            Question::Asked | Question::Late => 1,
        };
        self.question = Question::Asked;
        let names = self
            .report
            .as_ref()
            .map(Report::plasma_outputs)
            .unwrap_or_default();
        let mut answer = Answer::default();
        if let Some(shell) = self.shell.as_deref()
            && !names.is_empty()
        {
            let (signature, body) = strings(&[&question(&names)]);
            match link.request(
                shell,
                SHELL_PATH,
                SHELL,
                "evaluateScript",
                (&signature, &body),
            )? {
                Next::Stop => return Ok(None),
                Next::Timeout => self.question = Question::Late,
                Next::Message(reply) => {
                    // An error is no answer: plasmashell is still starting,
                    // or the administrator forbids scripts.
                    if reply.kind == METHOD_RETURN
                        && let [text] = reply.strings()?.as_slice()
                    {
                        answer = Answer::parse(text)?;
                    }
                    if !answer.covers(&names) && asks < MAX_ASKS {
                        self.question = Question::Open {
                            at: Instant::now() + ASK_AGAIN,
                            asks,
                        };
                    }
                }
            }
        }
        let rules = answer.applied_to(self.transparent.as_ref());
        if self.transparent.as_ref() != Some(&rules) {
            self.transparent = Some(rules);
            if let Some(script) = self.script.take()
                && script
                    .remove(link, self.kwin.as_deref().unwrap_or(KWIN_NAME))?
                    .is_none()
            {
                return Ok(None);
            }
        }
        Ok(Some(()))
    }

    /// Whether `message` was a report from KWin.
    fn handle(&mut self, link: &mut Link<'_, '_>, message: &Message) -> Result<bool, DesktopError> {
        if let Some((name, owner)) = owner_change(message)? {
            if name == SHELL_NAME {
                self.shell = owner.map(str::to_owned);
                self.question = Question::now();
            } else if name == KWIN_NAME {
                if self.kwin.is_some() && self.kwin.as_deref() != owner {
                    return Err(DesktopError::Message("KWin left the session bus".into()));
                }
                self.kwin = owner.map(str::to_owned);
            }
            return Ok(false);
        }
        let from = |owner: &Option<String>| owner.is_some() && *owner == message.sender;
        if message.kind == SIGNAL
            && from(&self.shell)
            && is_member(message, SHELL_PATH, SHELL, "wallpaperChanged")
        {
            self.question = Question::now();
            return Ok(false);
        }
        // The only reply that is not awaited is one that came late.
        if self.question == Question::Late
            && from(&self.shell)
            && matches!(message.kind, METHOD_RETURN | ERROR)
        {
            self.question = Question::now();
            return Ok(false);
        }
        if message.kind == METHOD_CALL
            && from(&self.shell)
            && is_member(message, REPORT_PATH, REPORT_INTERFACE, TYPE_CHANGED)
        {
            self.question = Question::now();
            if let Some(sender) = &message.sender {
                link.connection.reply(message.serial, sender)?;
            }
            return Ok(false);
        }
        if message.kind != METHOD_CALL
            || !is_member(message, REPORT_PATH, REPORT_INTERFACE, REPORT)
            || !from(&self.kwin)
        {
            return Ok(false);
        }
        let report = match message.strings()?.as_slice() {
            [text] => Report::parse(text)?,
            _ => {
                return Err(DesktopError::Message(
                    "KWin desktop report is not one string".into(),
                ));
            }
        };
        if let Some(sender) = &message.sender {
            link.connection.reply(message.serial, sender)?;
        }
        // A report of the script before this one can still arrive: it holds
        // other rules, and the new script's file is not read yet.
        let Some(script) = self
            .script
            .as_mut()
            .filter(|script| script.plugin() == report.script)
        else {
            return Ok(false);
        };
        script.ran();
        if !self
            .report
            .as_ref()
            .is_some_and(|last| last.same_desktops(&report))
        {
            self.question = Question::now();
        }
        self.report = Some(report);
        Ok(true)
    }
}

#[cfg(test)]
#[path = "plasma_tests.rs"]
mod tests;
