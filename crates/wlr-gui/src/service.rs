//! The OS service that runs the manager (`ServiceIntegration`, decisions `gui/service-cfg-module`, `gui/unit-name-from-install-json`, `gui/service-items-only-when-available`, `gui/stopped-state-not-persisted`, `platform/macos-launchd-service`).
//!
//! The control protocol starts and stops *wallpapers*; this module starts and
//! stops the *manager itself* when it runs as a service. One implementation per
//! OS behind `cfg` on the module declarations and the factory, no trait
//! (decision `platform/cfg-module-boundary`):
//!
//! - Linux ([`systemd`]): the systemd user unit named in the installation file
//!   `install.json`, started by the launcher of the same file and driven with
//!   `systemctl --user stop|is-active -- <unit>`;
//! - macOS ([`launchd`]): the LaunchAgent whose label `install.json` names,
//!   driven with `launchctl print|bootstrap|kickstart|bootout` in the user's
//!   `gui/<uid>` domain;
//! - elsewhere the capability is [`ServiceCapability::Unavailable`] with a reason.
//!
//! The tool is a trusted executable (decision `platform/trusted-external-tool`): `WLR_TOOL_SYSTEMCTL` /
//! `WLR_TOOL_LAUNCHCTL` or the fixed system directories, root-owned, never
//! `PATH`. It is resolved once, in [`capability`], and kept in the [`Service`]
//! handle. Every call has a deadline, and [`Service::spawn`] runs it on a
//! background thread so a UI never blocks.
//!
//! The service name is never guessed: no installation file, no `service_unit` in it
//! or a malformed one — the capability is unavailable and the reason says why.
//! The file is found and admitted by [`wlr_host_env::InstallCandidates`], the one
//! reader shared with the manager (decisions `packaging/install-record-shared-reader`,
//! `gui/install-errors-human-text`).

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use wlr_host_env::InstallSource;

use crate::{errors::ErrorKey, tr};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod common;
// Built on Linux too for its tests: the adapter is plain std, its `launchctl`
// is a stand-in script there.
#[cfg(any(target_os = "macos", all(test, target_os = "linux")))]
#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "macOS adapter, only its tests run on Linux")
)]
mod launchd;
#[cfg(target_os = "linux")]
mod systemd;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod unsupported;

/// The adapter of this OS: `unit()` and `run(action, timeout)`.
#[cfg(target_os = "linux")]
type Backend = systemd::Systemd;
#[cfg(target_os = "macos")]
type Backend = launchd::Launchd;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
type Backend = unsupported::Never;

/// Environment setting with an absolute path of `systemctl` (decision `platform/trusted-external-tool`).
pub const SYSTEMCTL_SETTING: &str = "WLR_TOOL_SYSTEMCTL";
/// Environment setting with an absolute path of `launchctl` (decision `platform/trusted-external-tool`).
pub const LAUNCHCTL_SETTING: &str = "WLR_TOOL_LAUNCHCTL";

/// Whether the manager's service can be driven from here.
#[derive(Debug, Clone)]
pub enum ServiceCapability {
    /// Start, stop and query are possible through the handle.
    Available(Service),
    /// Not possible on this system.
    Unavailable {
        /// The human "what happened / what to do" pair; [`ErrorKey::None`] when
        /// `reason` alone is the text (no installation file, no unit, no `systemctl`).
        key: ErrorKey,
        /// For the log, and under "Details" when `key` is set.
        reason: String,
        /// The field the error is about, taken from the error itself (not
        /// parsed from `reason`), for the human text; `None` when it names none.
        field: Option<String>,
    },
}

#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    allow(dead_code, reason = "used with an adapter only")
)]
impl ServiceCapability {
    fn unavailable(reason: String) -> Self {
        Self::Unavailable {
            key: ErrorKey::None,
            reason,
            field: None,
        }
    }

    /// The capability of what this OS's adapter found: its handle and the
    /// installation file that named the service, or why there is none.
    fn of(found: Result<(Backend, wlr_host_env::SelectedInstall), Self>) -> Self {
        match found {
            Ok((backend, install)) => Self::Available(Service {
                backend,
                source: install.source,
                install: install.path,
            }),
            Err(unavailable) => unavailable,
        }
    }
}

/// Probes the capability: OS support, the installation file and the tool.
///
/// Reads one small file and inspects the tool's path; runs nothing.
pub fn capability() -> ServiceCapability {
    #[cfg(target_os = "linux")]
    {
        ServiceCapability::of(systemd::capability())
    }
    #[cfg(target_os = "macos")]
    {
        ServiceCapability::of(launchd::capability())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        ServiceCapability::unavailable(
            tr!("wallpaper service control exists only for systemd on Linux and launchd on macOS so far")
                .into(),
        )
    }
}

/// `TimeoutStartSec=` and `TimeoutStopSec=` of the release unit (a test compares
/// them with the file): systemd itself ends a start or a stop there.
const UNIT_START: Duration = Duration::from_secs(45);
const UNIT_STOP: Duration = Duration::from_secs(30);
/// What the tool may take on top of that.
const ANSWER: Duration = Duration::from_secs(5);

/// Whether the manager was named by a path: then it need not be the service of
/// the installation file, and nothing may be started or stopped for it.
pub fn manager_is_named(socket: Option<&Path>) -> bool {
    socket.is_some()
        || std::env::var_os(wlr_control::discovery::SOCKET_ENV).is_some_and(|path| !path.is_empty())
}

/// An action on the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Linux: the launcher hands this session over and waits until the service
    /// answers. macOS: loads the LaunchAgent if needed and kicks it.
    Start,
    /// Linux `systemctl --user stop`: the manager quiesces and exits; nothing
    /// restarts it. macOS: `launchctl bootout`, which `KeepAlive` cannot undo.
    Stop,
    /// The current state, read-only (`systemctl --user is-active`, `launchctl print`).
    Query,
}

impl Action {
    /// A short name for the background thread.
    fn name(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Query => "query",
        }
    }

    /// Deadline of the call. A start can first wait for the service of an
    /// ended session to stop.
    pub fn timeout(self) -> Duration {
        match self {
            Self::Start => UNIT_STOP + UNIT_START + ANSWER,
            Self::Stop => UNIT_STOP + ANSWER,
            Self::Query => ANSWER,
        }
    }
}

/// State of the service as `systemctl is-active` reports it (launchd's answer
/// is mapped onto the same words).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnitState {
    /// Running.
    Active,
    /// Starting or reloading.
    Activating,
    /// Stopping.
    Deactivating,
    /// Not running (also what systemd says about an unknown unit).
    Inactive,
    /// Stopped after a failure (for example the start limit was hit).
    Failed,
    /// Another word from a newer systemd.
    Other(String),
}

impl UnitState {
    /// Whether stopping makes sense: the unit runs or is on its way up.
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Active | Self::Activating)
    }
}

/// What a finished action returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// `start` or `stop` succeeded.
    Done,
    /// `is-active` answered; after a start too, where it tells more.
    State(UnitState),
}

/// Why an action failed.
///
/// The text says which action on the wallpaper service failed; the tool's
/// own command (`systemctl start`, `launchctl kickstart`) only follows it as
/// the detail (decision `gui/service-texts-neutral`).
#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    /// The tool could not be started.
    #[error("{}", tr!("could not run {}: {}", program.display(), source))]
    Spawn {
        /// The executable.
        program: PathBuf,
        /// Underlying error.
        source: std::io::Error,
    },
    /// No answer before the deadline; the tool was stopped, the job may still run.
    #[error(
        "{}",
        action_failed(
            verb,
            &tr!(
                "{} gave no answer in {} s — the service state is unknown",
                command(verb),
                timeout.as_secs()
            )
        )
    )]
    Timeout {
        /// The tool's verb.
        verb: &'static str,
        /// The deadline.
        timeout: Duration,
    },
    /// The tool reported a failure.
    #[error("{}", action_failed(verb, &format!("{} {unit}: {detail}", command(verb))))]
    Failed {
        /// The tool's verb.
        verb: &'static str,
        /// The service name.
        unit: String,
        /// Exit status and the first lines of its error output.
        detail: String,
    },
    /// The start worked, and the service has ended by itself.
    #[error(
        "{}",
        action_failed(
            "start",
            &tr!(
                "the display of this session does not answer (see: journalctl --user -u {})",
                unit
            )
        )
    )]
    NoDisplay {
        /// The service name.
        unit: String,
    },
    /// The unit has stopped, and yet the manager answers: another one runs.
    #[error("{}", tr!("the wallpaper service still answers: it was not started as {}", unit))]
    StillAnswers {
        /// The service name.
        unit: String,
    },
    /// The background thread could not be created.
    #[error("{}", tr!("could not create a thread to control the wallpaper service: {}", .0))]
    Thread(std::io::Error),
}

/// The action and the tool a verb of an adapter belongs to, for the text
/// only: the verbs of `systemd` and `launchd` are disjoint. `None` for a verb
/// no adapter uses — then no action or tool is guessed.
fn verb_origin(verb: &str) -> Option<(Action, &'static str)> {
    match verb {
        "start" => Some((Action::Start, "systemctl")),
        "stop" => Some((Action::Stop, "systemctl")),
        "is-active" => Some((Action::Query, "systemctl")),
        "bootstrap" | "kickstart" => Some((Action::Start, "launchctl")),
        "bootout" => Some((Action::Stop, "launchctl")),
        "print" => Some((Action::Query, "launchctl")),
        _ => None,
    }
}

/// `verb` with its tool in front when it is known: `launchctl kickstart`.
fn command(verb: &str) -> String {
    match verb_origin(verb) {
        Some((_, tool)) => format!("{tool} {verb}"),
        None => verb.to_owned(),
    }
}

/// "Could not <action> the wallpaper service: `detail`" for the action of `verb`.
fn action_failed(verb: &str, detail: &str) -> String {
    match verb_origin(verb).map(|(action, _)| action) {
        Some(Action::Start) => tr!("could not start the wallpaper service: {}", detail),
        Some(Action::Stop) => tr!("could not stop the wallpaper service: {}", detail),
        Some(Action::Query) => {
            tr!(
                "could not read the state of the wallpaper service: {}",
                detail
            )
        }
        None => tr!("could not control the wallpaper service: {}", detail),
    }
}

/// Handle to the manager's service: the adapter with its resolved tool and
/// service name, and the installation file that named the service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    backend: Backend,
    source: InstallSource,
    install: PathBuf,
}

impl Service {
    /// Which installation file the unit name came from: the user's or the package's.
    pub fn install_source(&self) -> InstallSource {
        self.source
    }

    /// The path of that installation file.
    pub fn install_path(&self) -> &Path {
        &self.install
    }

    /// The service name from the installation file: the systemd unit (Linux)
    /// or the launchd label (macOS).
    pub fn unit(&self) -> &str {
        self.backend.unit()
    }

    /// Starts the unit and waits for it (blocking; see [`Self::spawn`]).
    ///
    /// # Errors
    /// See [`ServiceError`].
    pub fn start(&self) -> Result<(), ServiceError> {
        self.run(Action::Start, Action::Start.timeout()).map(drop)
    }

    /// Stops the unit and waits for it (blocking).
    ///
    /// # Errors
    /// See [`ServiceError`].
    pub fn stop(&self) -> Result<(), ServiceError> {
        self.run(Action::Stop, Action::Stop.timeout()).map(drop)
    }

    /// Reads the unit state (blocking).
    ///
    /// # Errors
    /// See [`ServiceError`].
    pub fn is_active(&self) -> Result<UnitState, ServiceError> {
        match self.run(Action::Query, Action::Query.timeout())? {
            Outcome::State(state) => Ok(state),
            Outcome::Done => unreachable!("a query always answers with a state"),
        }
    }

    /// Runs `action` on a background thread and hands the result to `done` there.
    ///
    /// # Errors
    /// Only when the thread cannot be created (the action did not run).
    pub fn spawn(
        &self,
        action: Action,
        done: impl FnOnce(Result<Outcome, ServiceError>) + Send + 'static,
    ) -> Result<(), ServiceError> {
        let service = self.clone();
        std::thread::Builder::new()
            .name(format!("service-{}", action.name()))
            .spawn(move || done(service.run(action, action.timeout())))
            .map(drop)
            .map_err(ServiceError::Thread)
    }

    fn run(&self, action: Action, timeout: Duration) -> Result<Outcome, ServiceError> {
        self.backend.run(action, timeout)
    }
}

/// What the tray and the window know about the service, without polling (decision `gui/service-items-only-when-available`).
///
/// The state comes from facts only: a live connection to the manager socket
/// means the service runs; a finished stop says that it does not, a finished
/// start only that the service manager launched it; an
/// `is-active` answer is asked for only on a user action (menu or page opened).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceView {
    /// The action in flight, if any.
    pub busy: Option<Action>,
    /// Last known unit state; `None` — not known.
    pub state: Option<UnitState>,
    /// The last stop did not work: the service may still run.
    pub stop_failed: bool,
}

impl ServiceView {
    /// "Start the service": offered while the manager cannot be reached and the
    /// unit is not known to be running.
    pub fn can_start(&self, connected: bool) -> bool {
        self.busy.is_none() && !connected && !self.state.as_ref().is_some_and(UnitState::is_running)
    }

    /// Whether an `is-active` query should run now (nothing else in flight).
    pub fn may_query(&self) -> bool {
        self.busy.is_none()
    }

    /// A connection to the manager is a fact that the unit runs; losing it says
    /// nothing certain (a restart, a crash, a stop), so the state becomes unknown
    /// unless the last thing we did was stopping it.
    pub fn connection(&mut self, connected: bool) {
        if connected {
            self.state = Some(UnitState::Active);
        } else if self.state == Some(UnitState::Active) {
            self.state = None;
        }
    }

    /// Records the start of `action`.
    pub fn begin(&mut self, action: Action) {
        self.stop_failed = false;
        self.busy = Some(action);
    }

    /// Records a finished action; returns the error text to show, if any.
    pub fn finish(
        &mut self,
        action: Action,
        result: Result<Outcome, ServiceError>,
    ) -> Option<String> {
        if self.busy == Some(action) {
            self.busy = None;
        }
        match (action, result) {
            (_, Ok(Outcome::State(state))) => {
                self.state = Some(state);
                None
            }
            // The start was accepted; that the manager came up is told by the
            // connection. Until then it can be started again.
            (Action::Start, Ok(Outcome::Done)) => {
                self.state = None;
                None
            }
            (Action::Stop, Ok(Outcome::Done)) => {
                self.state = Some(UnitState::Inactive);
                None
            }
            (Action::Query, Ok(Outcome::Done)) => None,
            (_, Err(error)) => {
                self.state = None;
                self.stop_failed |= action == Action::Stop;
                Some(error.to_string())
            }
        }
    }
}

/// Strings of the service items in the tray (the window keeps its own in `.slint`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(missing_docs, reason = "each variant is named after its text")]
pub enum ServiceText {
    Start,
    Starting,
}

impl ServiceText {
    /// The text in the current language.
    pub fn get(self) -> &'static str {
        match self {
            Self::Start => tr!("Start the service"),
            Self::Starting => tr!("Starting the service…"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_follows_facts_without_polling() {
        let mut view = ServiceView::default();
        // Nothing known, manager offline: start offered.
        assert!(view.can_start(false));
        // Connected: the unit runs.
        view.connection(true);
        assert_eq!(view.state, Some(UnitState::Active));
        assert!(!view.can_start(true));
        // Lost connection: unknown again, both decided by the next query.
        view.connection(false);
        assert_eq!(view.state, None);
        // A stop in flight blocks everything.
        view.begin(Action::Stop);
        assert!(!view.can_start(false) && !view.may_query());
        assert_eq!(view.finish(Action::Stop, Ok(Outcome::Done)), None);
        assert_eq!(view.state, Some(UnitState::Inactive));
        // Losing the connection after our stop keeps "inactive".
        view.connection(false);
        assert_eq!(view.state, Some(UnitState::Inactive));
        assert!(view.can_start(false));
        // is-active says it runs while the socket is not up yet: no second start.
        view.finish(Action::Query, Ok(Outcome::State(UnitState::Activating)));
        assert!(!view.can_start(false));
        // launchd only launches: a service that ends at once must not look like
        // one that runs.
        view.begin(Action::Start);
        assert_eq!(view.finish(Action::Start, Ok(Outcome::Done)), None);
        assert_eq!(view.state, None);
        assert!(view.can_start(false));
        // systemd knows when the service answers.
        view.begin(Action::Start);
        let running = Ok(Outcome::State(UnitState::Active));
        assert_eq!(view.finish(Action::Start, running), None);
        assert!(!view.can_start(false));
        // A failed start reports and forgets the state.
        view.begin(Action::Start);
        let error = view.finish(
            Action::Start,
            Err(ServiceError::Timeout {
                verb: "start",
                timeout: Duration::from_secs(60),
            }),
        );
        assert!(error.is_some_and(|e| e.contains("60 s")));
        assert_eq!(view.state, None);
        assert!(view.busy.is_none());
    }

    #[test]
    fn deadlines_follow_the_release_unit() {
        let unit = include_str!("../../../dist/systemd/wallarium.service");
        for (key, expected) in [
            ("TimeoutStartSec=", UNIT_START),
            ("TimeoutStopSec=", UNIT_STOP),
        ] {
            let value = unit.lines().find_map(|line| line.strip_prefix(key));
            let seconds = value.expect(key).parse().expect("plain seconds");
            assert_eq!(Duration::from_secs(seconds), expected, "{key}");
        }
    }

    /// The texts of `ServiceError` built from what an adapter would return.
    fn error_texts(verbs: &[&'static str]) -> Vec<String> {
        crate::i18n::set_language(crate::i18n::Language::English);
        let mut texts = Vec::new();
        for &verb in verbs {
            texts.push(
                ServiceError::Failed {
                    verb,
                    unit: "local.wallarium.manager".into(),
                    detail: "code 5".into(),
                }
                .to_string(),
            );
            texts.push(
                ServiceError::Timeout {
                    verb,
                    timeout: Duration::from_secs(60),
                }
                .to_string(),
            );
        }
        texts.push(ServiceError::Thread(std::io::Error::other("no memory")).to_string());
        texts
    }

    /// The person reads which action failed on the wallpaper service; the
    /// tool, with its own verb, only in the details and the right one for
    /// the OS (decision `gui/service-texts-neutral`).
    #[test]
    fn service_errors_name_the_action_and_the_tool_of_their_os() {
        for text in error_texts(&["print", "bootstrap", "kickstart", "bootout"]) {
            assert!(!text.contains("systemctl"), "{text}");
            assert!(text.contains("wallpaper service"), "{text}");
        }
        for text in error_texts(&["is-active", "start", "stop"]) {
            assert!(!text.contains("launchctl"), "{text}");
            assert!(text.contains("wallpaper service"), "{text}");
        }
        let texts = error_texts(&["kickstart", "bootout", "print", "start", "is-active"]);
        assert!(
            texts[0].starts_with("could not start the wallpaper service: launchctl kickstart local.wallarium.manager: code 5"),
            "{}",
            texts[0]
        );
        assert!(
            texts[1].starts_with("could not start the wallpaper service: launchctl kickstart"),
            "{}",
            texts[1]
        );
        assert!(texts[1].contains("60 s"), "{}", texts[1]);
        assert!(
            texts[2].starts_with("could not stop the wallpaper service: launchctl bootout"),
            "{}",
            texts[2]
        );
        assert!(
            texts[4]
                .starts_with("could not read the state of the wallpaper service: launchctl print"),
            "{}",
            texts[4]
        );
        assert!(
            texts[6].starts_with("could not start the wallpaper service: systemctl start"),
            "{}",
            texts[6]
        );
        assert!(
            texts[8].starts_with(
                "could not read the state of the wallpaper service: systemctl is-active"
            ),
            "{}",
            texts[8]
        );
        // A verb no adapter has: neutral, and no tool is guessed.
        let unknown = error_texts(&["reload"]);
        assert!(
            unknown[0].starts_with(
                "could not control the wallpaper service: reload local.wallarium.manager"
            ),
            "{}",
            unknown[0]
        );
        assert!(
            !unknown
                .iter()
                .any(|t| t.contains("systemctl") || t.contains("launchctl")),
            "{unknown:?}"
        );
    }
}
