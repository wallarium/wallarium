//! What the tray shows: a summary of the manager status and the menu state.
//!
//! The tray process has no UI toolkit: its strings live here in one table
//! ([`Text`]) and go through [`tr!`](crate::tr) with the window's catalogue.

pub mod menu;
pub mod repeat;

use wlr_control::protocol::{OutputStatus, Stage, Status};

use crate::{
    catalog::{
        compat::needs_browser_package,
        project::{ProjectType, read_project},
    },
    file_trouble::FileTrouble,
    link::Offline,
    model::{Activity, failed, restarts_itself},
    problem, tr,
};
use std::path::Path;

/// Overall state behind the tray icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mood {
    /// The manager is not reachable, and why.
    Offline(Offline),
    /// Connected; no wallpaper is showing.
    Idle,
    /// At least one wallpaper is showing.
    Running,
    /// Every assigned output that could show is paused.
    Paused,
    /// Some output failed or needs recovery.
    Error,
}

impl Mood {
    /// Whether the manager is not reachable, whatever the reason.
    pub fn is_offline(self) -> bool {
        matches!(self, Self::Offline(_))
    }
}

/// Tray summary derived from the manager status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    /// Icon state.
    pub mood: Mood,
    /// What the assigned outputs do (empty while offline).
    pub activity: Activity,
    /// Outputs that failed, with what happened in the interface language.
    pub failures: Vec<(String, String)>,
    /// Monitors whose wallpaper the manager is restarting (`transition`).
    pub reconfiguring: Vec<String>,
    /// Monitors whose failed wallpaper starts again by itself ([`restarts_itself`]).
    pub restarts_itself: Vec<String>,
    /// What is wrong with the settings file while an earlier text acts.
    pub file_trouble: Option<FileTrouble>,
}

/// What a tray menu item does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    /// Open the picker on the catalog.
    OpenPicker,
    /// Open the picker on the settings page.
    OpenSettings,
    /// `pause` every output.
    Pause,
    /// `resume` every output.
    Resume,
    /// `start` every saved assignment (nothing runs now).
    Start,
    /// `start` the stopped assignments while others run.
    StartStopped,
    /// `stop` every assignment.
    Stop,
    /// Remove the tray icon.
    Quit,
}

impl Action {
    /// Menu label.
    pub fn label(self) -> &'static str {
        match self {
            Self::OpenPicker => Text::OpenPicker.get(),
            Self::OpenSettings => Text::Settings.get(),
            Self::Pause => Text::Pause.get(),
            Self::Resume => Text::Resume.get(),
            Self::Start => Text::Start.get(),
            Self::StartStopped => Text::StartStopped.get(),
            Self::Stop => Text::Stop.get(),
            Self::Quit => Text::Quit.get(),
        }
    }

    /// Freedesktop icon name.
    pub fn icon(self) -> &'static str {
        match self {
            Self::OpenPicker => "preferences-desktop-wallpaper",
            Self::OpenSettings => "preferences-system",
            Self::Pause => "media-playback-pause",
            Self::Resume | Self::Start | Self::StartStopped => "media-playback-start",
            Self::Stop => "media-playback-stop",
            Self::Quit => "application-exit",
        }
    }
}

/// One line of the tray menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MenuEntry {
    /// A clickable item.
    Action(Action),
    /// An inactive line that explains why there is nothing to control.
    Note(&'static str),
    /// A separator.
    Separator,
}

impl Summary {
    /// The summary while no manager runs, also until the first answer.
    pub fn offline() -> Self {
        Self::offline_of(Offline::NotRunning)
    }

    /// The summary of a connection failure.
    pub fn offline_of(offline: Offline) -> Self {
        Self {
            mood: Mood::Offline(offline),
            activity: Activity::default(),
            failures: Vec::new(),
            reconfiguring: Vec::new(),
            restarts_itself: Vec::new(),
            file_trouble: None,
        }
    }

    /// The summary of a status snapshot.
    pub fn of(status: &Status) -> Self {
        // The assignment names the base project of a preset, so its type is the engine's.
        Self::with(status, |project| {
            read_project(project).is_ok_and(|meta| meta.kind == ProjectType::Web)
        })
    }

    /// [`Self::of`] with a way to tell a Web project. It is asked only about failed
    /// outputs while the browser package is missing.
    fn with(status: &Status, is_web: impl Fn(&Path) -> bool) -> Self {
        let no_browser = needs_browser_package(&status.installation.web);
        let activity = Activity::of(&status.outputs);
        let failures: Vec<(String, String)> = status
            .outputs
            .iter()
            .filter(|o| failed(o))
            .map(|o| {
                let code = o
                    .recovery
                    .as_ref()
                    .or(o.last_failure.as_ref())
                    .map(|p| &p.code);
                let key = match code {
                    Some(code) => problem::key(code),
                    None if o.stage == Stage::RecoveryRequired => {
                        crate::errors::ErrorKey::NeedsRecovery
                    }
                    None => crate::errors::ErrorKey::DisplayFailed,
                };
                let web = || o.desired.as_ref().is_some_and(|a| is_web(&a.project));
                let key = if no_browser && web() {
                    key.without_browser_package()
                } else {
                    key
                };
                (o.name.clone(), problem::what(key).to_owned())
            })
            .collect();
        let names = |fits: &dyn Fn(&OutputStatus) -> bool| {
            let outputs = status.outputs.iter().filter(|o| fits(o));
            outputs.map(|o| o.name.clone()).collect()
        };
        let mood = if !failures.is_empty() {
            Mood::Error
        } else if activity.all_paused {
            Mood::Paused
        } else if activity.showing > 0 {
            Mood::Running
        } else {
            Mood::Idle
        };
        Self {
            mood,
            activity,
            failures,
            reconfiguring: names(&|o| o.transition.is_some()),
            restarts_itself: names(&restarts_itself),
            file_trouble: FileTrouble::of_service(status.config.as_ref()),
        }
    }

    /// Whether a wallpaper is restarting, for a change or after a failure: the
    /// icon shows it.
    pub fn is_restarting(&self) -> bool {
        !self.reconfiguring.is_empty() || !self.restarts_itself.is_empty()
    }

    /// Whether every output that could show is paused manually.
    pub fn all_paused(&self) -> bool {
        self.activity.all_paused
    }

    /// Tooltip body.
    pub fn description(&self) -> String {
        let mut lines = vec![self.mood_description()];
        let waiting = &self.activity.waiting;
        if !self.mood.is_offline() && !waiting.is_empty() && !lines[0].is_empty() {
            lines.push(tr!("Waiting for monitor: {}", waiting.join(", ")));
        } else if !self.mood.is_offline() && !waiting.is_empty() {
            lines[0] = tr!("Waiting for monitor: {}", waiting.join(", "));
        }
        if self.is_restarting() {
            let names = [&self.reconfiguring[..], &self.restarts_itself[..]].concat();
            lines.push(tr!("Restarting: {}", names.join(", ")));
        }
        lines.extend(self.file_trouble.as_ref().map(FileTrouble::title));
        lines.retain(|line| !line.is_empty());
        lines.join("\n")
    }

    /// The first tooltip line; empty when the only news is a waiting monitor.
    fn mood_description(&self) -> String {
        let activity = &self.activity;
        match self.mood {
            Mood::Offline(offline) => Text::of_offline(offline).get().to_owned(),
            Mood::Idle if activity.assigned == 0 => Text::NoWallpaper.get().to_owned(),
            Mood::Idle if activity.starting > 0 => Text::Starting.get().to_owned(),
            Mood::Idle if activity.restarting > 0 => Text::Restarting.get().to_owned(),
            Mood::Idle if activity.live() > 0 && !activity.can_pause() => String::new(),
            Mood::Idle => Text::Stopped.get().to_owned(),
            Mood::Paused => Text::Paused.get().to_owned(),
            Mood::Running => tr!("Running: {} / {}", activity.showing, activity.present()),
            Mood::Error => {
                let mut text = String::from(Text::Failed.get());
                for (output, message) in self.failures.iter().take(3) {
                    text.push('\n');
                    text.push_str(output);
                    if !message.is_empty() {
                        text.push_str(": ");
                        text.extend(message.chars().take(120));
                    }
                }
                text
            }
        }
    }

    /// The menu for this state: what can be done with the wallpapers now
    /// (pause or resume, stop, start what is stopped), or why nothing can.
    pub fn menu(&self) -> Vec<MenuEntry> {
        let mut menu = vec![
            MenuEntry::Action(Action::OpenPicker),
            MenuEntry::Action(Action::OpenSettings),
            MenuEntry::Separator,
        ];
        let activity = &self.activity;
        if !self.reconfiguring.is_empty() {
            menu.push(MenuEntry::Note(Text::ReconfiguringNote.get()));
        }
        if !self.restarts_itself.is_empty() {
            menu.push(MenuEntry::Note(Text::RestartDueNote.get()));
        }
        if let Some(trouble) = &self.file_trouble {
            let note = if trouble.earlier_text_acts() {
                Text::EarlierSettingsNote
            } else {
                Text::EarlierWallpapersNote
            };
            menu.push(MenuEntry::Note(note.get()));
        }
        if let Mood::Offline(offline) = self.mood {
            menu.push(MenuEntry::Note(Text::of_offline(offline).get()));
        } else if activity.assigned == 0 {
            menu.push(MenuEntry::Note(Text::NoWallpaper.get()));
        } else {
            if activity.can_pause() {
                menu.push(MenuEntry::Action(if activity.all_paused {
                    Action::Resume
                } else {
                    Action::Pause
                }));
            }
            if activity.live() > 0 {
                menu.push(MenuEntry::Action(Action::Stop));
            }
            if activity.stopped > 0 {
                menu.push(MenuEntry::Action(if activity.live() > 0 {
                    Action::StartStopped
                } else {
                    Action::Start
                }));
            }
        }
        menu.push(MenuEntry::Separator);
        menu.push(MenuEntry::Action(Action::Quit));
        menu
    }
}

/// Tray strings: one table, translated with [`tr!`](crate::tr) in the current language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(missing_docs, reason = "each variant is named after its text")]
pub enum Text {
    Lost,
    OtherVersion,
    NoAddress,
    Title,
    OpenPicker,
    Settings,
    Pause,
    Resume,
    Start,
    StartStopped,
    Stop,
    Quit,
    Offline,
    NoWallpaper,
    Stopped,
    Starting,
    Restarting,
    Paused,
    Failed,
    ReconfiguringNote,
    RestartDueNote,
    EarlierSettingsNote,
    EarlierWallpapersNote,
}

impl Text {
    /// Why there is nothing to control, like the window's banner.
    pub fn of_offline(offline: Offline) -> Self {
        match offline {
            Offline::NotRunning => Self::Offline,
            Offline::Lost => Self::Lost,
            Offline::OtherVersion => Self::OtherVersion,
            Offline::NoAddress => Self::NoAddress,
        }
    }

    /// The text in the current language.
    pub fn get(self) -> &'static str {
        match self {
            Self::Title => tr!("Wallarium"),
            Self::OpenPicker => tr!("Open the wallpaper picker"),
            Self::Settings => tr!("Settings"),
            Self::Pause => tr!("Pause"),
            Self::Resume => tr!("Resume"),
            Self::Start => tr!("Start wallpapers"),
            Self::StartStopped => tr!("Start stopped wallpapers"),
            Self::Stop => tr!("Stop wallpapers"),
            Self::Quit => tr!("Remove the tray icon"),
            Self::Offline => tr!("Wallpaper service not running"),
            Self::Lost => tr!("No connection to the wallpaper service"),
            Self::OtherVersion => {
                tr!(
                    "The app and wallpaper service versions do not match. Restart the app after updating."
                )
            }
            Self::NoAddress => tr!("Cannot determine the address of the wallpaper service."),
            Self::NoWallpaper => tr!("No wallpaper chosen"),
            Self::Stopped => tr!("Wallpapers stopped"),
            Self::Starting => tr!("Wallpapers starting"),
            Self::Restarting => tr!("Wallpapers restarting"),
            Self::Paused => tr!("Paused"),
            Self::Failed => tr!("Wallpaper display failed"),
            Self::ReconfiguringNote => tr!("Restarting… the screens blanked for a moment"),
            Self::RestartDueNote => {
                tr!("The wallpaper stopped with an error and starts again by itself")
            }
            Self::EarlierSettingsNote => {
                tr!("The settings file is not in use; the earlier settings are")
            }
            Self::EarlierWallpapersNote => {
                tr!("The settings file is not in use; the earlier wallpapers stay")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use wlr_control::protocol::{Assignment, PauseState, Problem, ProblemCode};

    use super::*;

    /// A manager of another protocol version runs: the tray says «another
    /// version», like the window, not «not running».
    #[test]
    fn another_protocol_version_is_not_called_not_running() {
        let summary = Summary::offline_of(Offline::OtherVersion);
        let tip = summary.description();
        assert!(tip.contains("versions do not match"), "{tip}");
        assert!(!tip.contains("not running"), "{tip}");
        let plain = Summary::offline_of(Offline::NotRunning);
        assert!(plain.description().contains("not running"));
        // A busy service runs.
        let lost = Summary::offline_of(Offline::Lost).description();
        assert_eq!(lost, "No connection to the wallpaper service");
        let unknown = Summary::offline_of(Offline::NoAddress).description();
        assert!(
            unknown.contains("Cannot determine the address"),
            "{unknown}"
        );
    }

    fn output(name: &str, stage: Stage, manual: bool, assigned: bool) -> OutputStatus {
        OutputStatus {
            last_rejected: None,
            audio: None,
            name: name.into(),
            connected: true,
            stage,
            enabled: true,
            paused: PauseState {
                manual,
                automatic: false,
            },
            confirmed: None,
            desired: assigned.then(|| Assignment::new(name, "/w")),
            last_failure: (stage == Stage::Failed)
                .then(|| Problem::new(ProblemCode::ProcessExited, "boom")),
            recovery: None,
            generation: None,
            power: None,
            applied_interval_ms: None,
            applied_hz: None,
            transition: None,
            ..Default::default()
        }
    }

    fn status(outputs: Vec<OutputStatus>) -> Status {
        Status {
            outputs,
            ..crate::test_support::empty_status()
        }
    }

    fn actions(summary: &Summary) -> Vec<&'static str> {
        summary
            .menu()
            .into_iter()
            .filter_map(|entry| match entry {
                MenuEntry::Action(action) => Some(action.label()),
                MenuEntry::Note(note) => Some(note),
                MenuEntry::Separator => None,
            })
            .collect()
    }

    #[test]
    fn moods() {
        let running = Summary::of(&status(vec![
            output("A", Stage::Active, false, true),
            output("B", Stage::Preparing, false, true),
        ]));
        assert_eq!(running.mood, Mood::Running);
        assert_eq!(running.description(), "Running: 1 / 2");

        let paused = Summary::of(&status(vec![output("A", Stage::Active, true, true)]));
        assert_eq!(paused.mood, Mood::Paused);
        assert!(paused.all_paused());

        let failed = Summary::of(&status(vec![
            output("A", Stage::Active, true, true),
            output("B", Stage::Failed, false, true),
        ]));
        assert_eq!(failed.mood, Mood::Error);
        assert!(
            failed
                .description()
                .contains("B: The wallpaper process ended unexpectedly."),
            "the human text, not the manager's"
        );

        let empty = Summary::of(&status(vec![output("A", Stage::Stopped, false, false)]));
        assert_eq!(empty.mood, Mood::Idle);
        assert_eq!(empty.description(), Text::NoWallpaper.get());

        let starting = Summary::of(&status(vec![output("A", Stage::Preparing, false, true)]));
        assert_eq!(starting.description(), Text::Starting.get());
    }

    #[test]
    fn the_tray_shows_the_text_of_the_code_not_the_message() {
        let mut failed = output("DP-1", Stage::Failed, false, true);
        failed.last_failure = Some(Problem::new(
            ProblemCode::ScriptWorkerMissing,
            "scene property modules require an explicit --script-worker",
        ));
        let mut recovering = output("DP-2", Stage::RecoveryRequired, false, true);
        recovering.last_failure = Some(Problem::bare(ProblemCode::ProcessExited));
        recovering.recovery = Some(Problem::new(
            ProblemCode::CleanupUnconfirmed,
            "the earlier display process has not ended",
        ));
        let summary = Summary::of(&status(vec![failed, recovering]));
        let description = summary.description();
        assert!(
            description.contains(
                "DP-1: The wallpaper runs scripts, but the engine started it without the script worker."
            ),
            "{description}"
        );
        assert!(
            description.contains(
                "DP-2: The wallpaper service could not confirm that an earlier wallpaper process had ended."
            ),
            "{description}"
        );
        assert!(!description.contains("--script-worker"), "{description}");
    }

    /// The manager says only that the saved wallpaper was not restored; the window
    /// and the tray name the missing package.
    #[test]
    fn a_saved_web_wallpaper_without_the_browser_package_says_so() {
        use crate::{errors::ErrorKey, i18n};
        use wlr_control::protocol::{KindStatus, UnavailableCode};

        // As the manager reports it: stopped, still enabled, with the reason.
        let mut failed = output("DP-1", Stage::Stopped, false, true);
        failed.last_failure = Some(Problem::bare(ProblemCode::RestoreFailed));
        let mut st = status(vec![failed]);
        let mut said = |code, web| {
            st.installation.web = KindStatus {
                available: false,
                code: Some(code),
                reason: None,
            };
            Summary::with(&st, |project| {
                assert_eq!(project, Path::new("/w"));
                web
            })
            .failures[0]
                .1
                .clone()
        };
        let package = problem::what(ErrorKey::BrowserPackageMissing);
        let restore = problem::what(ErrorKey::RestoreFailed);
        assert_ne!(package, restore);
        assert_eq!(said(UnavailableCode::RuntimeMissing, true), package);
        assert_eq!(said(UnavailableCode::WrongVersion, true), package);
        assert_eq!(said(UnavailableCode::RuntimeMissing, false), restore);
        assert_eq!(said(UnavailableCode::PathMissing, true), restore);
        // The tooltip cuts a message at 120 characters; this one fits in both languages.
        let russian = i18n::translate_in(i18n::Language::Russian, package);
        assert!(package.chars().count() <= 120 && russian.chars().count() <= 120);
    }

    #[test]
    fn a_wallpaper_stopped_by_the_user_or_on_an_unplugged_monitor_is_not_a_failure() {
        let mut stopped = output("DP-1", Stage::Stopped, false, true);
        stopped.last_failure = Some(Problem::bare(ProblemCode::RestoreFailed));
        let failed = Summary::of(&status(vec![stopped.clone()]));
        assert_eq!(failed.mood, Mood::Error);
        assert!(
            actions(&failed).contains(&Text::Start.get()),
            "it can be tried again"
        );
        let mut unplugged = stopped.clone();
        unplugged.connected = false;
        let summary = Summary::of(&status(vec![
            output("eDP-1", Stage::Active, false, true),
            unplugged,
        ]));
        assert_eq!(summary.mood, Mood::Running);
        assert!(summary.failures.is_empty());
        stopped.enabled = false;
        let summary = Summary::of(&status(vec![stopped]));
        assert_eq!(summary.mood, Mood::Idle);
        assert_eq!(summary.description(), Text::Stopped.get());
    }

    #[test]
    fn a_wallpaper_running_without_sound_keeps_the_running_mood() {
        let mut active = output("DP-1", Stage::Active, false, true);
        active.last_failure = Some(Problem::bare(ProblemCode::AudioDisabledAfterFailures));
        let summary = Summary::of(&status(vec![active]));
        assert_eq!(summary.mood, Mood::Running);
        assert!(summary.failures.is_empty());
    }

    #[test]
    fn an_unplugged_monitor_waits_instead_of_counting_as_not_running() {
        // Live report: eDP-1 active, HDMI-A-1 unplugged → "Running: 1 / 2".
        let summary = Summary::of(&status(vec![
            output("eDP-1", Stage::Active, false, true),
            output("HDMI-A-1", Stage::WaitingForOutput, false, true),
        ]));
        assert_eq!(summary.mood, Mood::Running);
        assert_eq!(
            summary.description(),
            "Running: 1 / 1\nWaiting for monitor: HDMI-A-1"
        );
        let only_waiting = Summary::of(&status(vec![output(
            "HDMI-A-1",
            Stage::WaitingForOutput,
            false,
            true,
        )]));
        assert_eq!(only_waiting.mood, Mood::Idle);
        assert_eq!(only_waiting.description(), "Waiting for monitor: HDMI-A-1");
        assert_eq!(
            actions(&only_waiting)[2..],
            [Text::Stop.get(), Text::Quit.get()],
            "nothing on screen to pause, but the assignment can be ended"
        );
    }

    #[test]
    fn the_menu_follows_the_state() {
        let head = [Text::OpenPicker.get(), Text::Settings.get()];
        let menu = |summary: &Summary| actions(summary)[2..].to_vec();
        assert_eq!(actions(&Summary::offline())[..2], head);
        assert_eq!(
            menu(&Summary::offline()),
            [Text::Offline.get(), Text::Quit.get()]
        );
        assert!(
            Summary::offline()
                .menu()
                .contains(&MenuEntry::Note(Text::Offline.get())),
            "offline is an inactive note, not a disabled action"
        );

        let none = Summary::of(&status(vec![output("A", Stage::Stopped, false, false)]));
        assert_eq!(menu(&none), [Text::NoWallpaper.get(), Text::Quit.get()]);

        let running = Summary::of(&status(vec![output("A", Stage::Active, false, true)]));
        assert_eq!(
            menu(&running),
            [Text::Pause.get(), Text::Stop.get(), Text::Quit.get()]
        );

        let paused = Summary::of(&status(vec![output("A", Stage::Active, true, true)]));
        assert_eq!(
            menu(&paused),
            [Text::Resume.get(), Text::Stop.get(), Text::Quit.get()]
        );

        // After "Stop wallpapers" the tray offers to start them again.
        let stopped = Summary::of(&status(vec![
            output("A", Stage::Stopped, false, true),
            output("B", Stage::Stopped, false, true),
        ]));
        assert_eq!(stopped.description(), Text::Stopped.get());
        assert_eq!(menu(&stopped), [Text::Start.get(), Text::Quit.get()]);

        let mixed = Summary::of(&status(vec![
            output("A", Stage::Active, false, true),
            output("B", Stage::Stopped, false, true),
        ]));
        assert_eq!(
            menu(&mixed),
            [
                Text::Pause.get(),
                Text::Stop.get(),
                Text::StartStopped.get(),
                Text::Quit.get()
            ]
        );
    }

    /// A monitor whose wallpaper restarts is named in the tooltip; the menu
    /// says the screens blank and offers nothing about groups or sound.
    #[test]
    fn a_restarting_monitor_shows_in_the_tooltip_and_the_menu() {
        let mut st = status(vec![
            output("A", Stage::Retiring, false, true),
            output("B", Stage::Active, false, true),
        ]);
        st.outputs[0].transition = Some(wlr_control::protocol::Transition::Reconfiguring);
        let summary = Summary::of(&st);
        assert!(summary.is_restarting());
        assert!(
            summary.description().contains("Restarting: A"),
            "{}",
            summary.description()
        );
        let menu = summary.menu();
        assert!(menu.contains(&MenuEntry::Note(Text::ReconfiguringNote.get())));
        assert_eq!(
            actions(&summary),
            [
                Text::OpenPicker.get(),
                Text::Settings.get(),
                Text::ReconfiguringNote.get(),
                Text::Pause.get(),
                Text::Stop.get(),
                Text::Quit.get()
            ]
        );
        st.outputs[0].transition = None;
        assert!(!Summary::of(&st).is_restarting());
    }

    /// Nothing to do for the user: no failure, no red icon, and the menu says
    /// what happens. A failure of another monitor is still one.
    #[test]
    fn a_wallpaper_that_starts_again_by_itself_is_not_a_failure() {
        let mut due = output("DP-1", Stage::Failed, false, true);
        due.process = Some(crate::test_support::restarting(
            wlr_control::protocol::RestartState::Waiting,
        ));
        let alone = Summary::of(&status(vec![due.clone()]));
        assert_eq!((alone.mood, alone.failures.len()), (Mood::Idle, 0));
        assert!(alone.is_restarting());
        assert_eq!(
            alone.description(),
            "Wallpapers restarting\nRestarting: DP-1"
        );
        assert!(
            alone
                .menu()
                .contains(&MenuEntry::Note(Text::RestartDueNote.get()))
        );
        assert!(
            !alone
                .menu()
                .contains(&MenuEntry::Note(Text::ReconfiguringNote.get()))
        );

        let shown = output("DP-2", Stage::Active, false, true);
        assert_eq!(
            Summary::of(&status(vec![due.clone(), shown])).mood,
            Mood::Running
        );
        let failed = output("DP-2", Stage::Failed, false, true);
        let both = Summary::of(&status(vec![due.clone(), failed]));
        assert_eq!((both.mood, both.failures.len()), (Mood::Error, 1));

        use wlr_control::protocol::RestartState;
        for (stage, state) in [
            (Stage::RecoveryRequired, RestartState::Exhausted),
            (Stage::RecoveryRequired, RestartState::Blocked),
            (Stage::Failed, RestartState::Blocked),
            (Stage::Stopped, RestartState::Blocked),
        ] {
            due.stage = stage;
            due.process = Some(crate::test_support::restarting(state));
            let given_up = Summary::of(&status(vec![due.clone()]));
            assert_eq!(given_up.mood, Mood::Error, "{stage:?} {state:?}");
            assert!(!given_up.is_restarting());
        }
    }

    #[test]
    fn a_settings_file_that_does_not_act_is_said_in_the_tray() {
        use crate::file_trouble::tests::{config, earlier};
        use wlr_control::protocol::EarlierTextCause;

        let mut shown = status(vec![output("DP-1", Stage::Active, false, true)]);
        let fine = Summary::of(&shown);
        assert_eq!(fine.description(), "Running: 1 / 1");

        shown.config = Some(config(earlier(EarlierTextCause::Mistakes)));
        let broken = Summary::of(&shown);
        assert_eq!(broken.mood, Mood::Running, "the wallpapers are fine");
        assert_eq!(
            broken.description(),
            "Running: 1 / 1\nThere is a mistake in the settings file: line 2"
        );
        let note = MenuEntry::Note(Text::EarlierSettingsNote.get());
        assert!(broken.menu().contains(&note));
        assert!(!fine.menu().contains(&note));

        // No earlier text was found: no settings are promised.
        let config = shown.config.as_mut().expect("it");
        config.earlier_text.as_mut().expect("it").saved_at = None;
        let without = Summary::of(&shown).menu();
        assert!(!without.contains(&note));
        assert!(without.contains(&MenuEntry::Note(Text::EarlierWallpapersNote.get())));
    }
}
