//! Linux: the systemd user unit named in `install.json`, driven with
//! `systemctl --user --no-ask-password stop|is-active -- <unit>`, and started by
//! the launcher of the same file, as at login: it hands the display of this
//! session to the service (decision `packaging/one-login-command`).

use std::{
    path::PathBuf,
    process::Command,
    time::{Duration, Instant},
};

use wlr_host_env::{InstallCandidates, TrustedExecutable};

use super::{
    Action, Outcome, SYSTEMCTL_SETTING, ServiceCapability, ServiceError, UnitState,
    common::{self, Found},
};
use crate::tr;

/// The capability of this process: its installation files and the trusted `systemctl`.
pub(super) fn capability() -> Found<Systemd> {
    capability_at(&InstallCandidates::from_env(), || {
        TrustedExecutable::resolve(
            "systemctl",
            SYSTEMCTL_SETTING,
            wlr_host_env::Visibility::Host,
        )
        .map(|exe| exe.path().to_owned())
        .map_err(|error| error.to_string())
    })
}

/// [`capability`] for explicit installation file candidates and `systemctl` resolver.
fn capability_at(
    candidates: &InstallCandidates,
    systemctl: impl FnOnce() -> Result<PathBuf, String>,
) -> Found<Systemd> {
    let (unit, install) = common::installed_unit(candidates)?;
    let launcher = install.record.launcher().map(Into::into);
    let systemctl = systemctl().map_err(|reason| {
        ServiceCapability::unavailable(tr!("systemctl unavailable: {}", reason))
    })?;
    let systemd = Systemd {
        systemctl,
        unit,
        launcher,
    };
    Ok((systemd, install.selected))
}

/// The resolved `systemctl`, the unit and what starts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Systemd {
    systemctl: PathBuf,
    unit: String,
    /// Without one `systemctl` starts the unit with the environment it has.
    launcher: Option<PathBuf>,
}

impl Systemd {
    /// The unit name.
    pub(super) fn unit(&self) -> &str {
        &self.unit
    }

    /// Carries out `action` within `timeout`.
    pub(super) fn run(&self, action: Action, timeout: Duration) -> Result<Outcome, ServiceError> {
        let deadline = Instant::now() + timeout;
        match action {
            Action::Query => self.state(deadline, timeout).map(Outcome::State),
            Action::Stop => {
                self.call(self.systemctl("stop"), "stop", deadline, timeout)?;
                Ok(Outcome::Done)
            }
            Action::Start => {
                self.call(self.start_command()?, "start", deadline, timeout)?;
                // The start waits until the service answers. One that is not
                // there now had no display to live for.
                match self.state(deadline, timeout)? {
                    UnitState::Inactive | UnitState::Deactivating => Err(ServiceError::NoDisplay {
                        unit: self.unit.clone(),
                    }),
                    state => Ok(Outcome::State(state)),
                }
            }
        }
    }

    fn systemctl(&self, verb: &str) -> Command {
        let mut command = Command::new(&self.systemctl);
        command.args(["--user", "--no-ask-password", verb, "--", &self.unit]);
        command
    }

    fn start_command(&self) -> Result<Command, ServiceError> {
        let Some(launcher) = &self.launcher else {
            return Ok(self.systemctl("start"));
        };
        // Now and not once at the start of the window: an update replaces it.
        let user = rustix::process::geteuid().as_raw();
        let launcher = TrustedExecutable::verify_owned(launcher, user).map_err(|error| {
            ServiceError::Failed {
                verb: "start",
                unit: self.unit.clone(),
                detail: error.to_string(),
            }
        })?;
        let mut command = Command::new(launcher.path());
        command.arg("start");
        // The launcher calls the admitted systemctl.
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        let first = self.systemctl.parent().map(PathBuf::from);
        let path = first
            .into_iter()
            .chain(std::env::split_paths(&inherited).filter(|path| !path.as_os_str().is_empty()));
        if let Ok(path) = std::env::join_paths(path) {
            command.env("PATH", path);
        }
        Ok(command)
    }

    fn call(
        &self,
        command: Command,
        verb: &'static str,
        deadline: Instant,
        timeout: Duration,
    ) -> Result<(), ServiceError> {
        let finished = common::run_tool(command, verb, deadline, timeout)?;
        if finished.status.success() {
            Ok(())
        } else {
            Err(finished.failure(verb, &self.unit))
        }
    }

    fn state(&self, deadline: Instant, timeout: Duration) -> Result<UnitState, ServiceError> {
        let verb = "is-active";
        let finished = common::run_tool(self.systemctl(verb), verb, deadline, timeout)?;
        // It exits non-zero for every state but `active`; the word decides.
        let word = finished.stdout.lines().next().unwrap_or_default().trim();
        if word.is_empty() {
            Err(finished.failure(verb, &self.unit))
        } else {
            Ok(parse_state(word))
        }
    }
}

/// The word of `systemctl is-active`.
fn parse_state(word: &str) -> UnitState {
    match word {
        "active" => UnitState::Active,
        "activating" | "reloading" | "refreshing" => UnitState::Activating,
        "deactivating" => UnitState::Deactivating,
        "inactive" => UnitState::Inactive,
        "failed" => UnitState::Failed,
        other => UnitState::Other(other.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use wlr_host_env::InstallSource;

    use super::*;
    use crate::{errors::ErrorKey, service::Service, test_support::TempDir};

    /// A stand-in `systemctl` running `body`, and the log of its calls.
    fn mock(dir: &TempDir, body: &str) -> (Service, PathBuf) {
        let (script, log) = common::mock_tool(dir.path(), "systemctl", body);
        (with_systemctl(script, "wlr-test.service"), log)
    }

    fn with_systemctl(systemctl: PathBuf, unit: &str) -> Service {
        Service {
            backend: Systemd {
                systemctl,
                unit: unit.to_owned(),
                launcher: None,
            },
            source: InstallSource::User,
            install: PathBuf::from("/test/install.json"),
        }
    }

    fn calls(log: &Path) -> String {
        std::fs::read_to_string(log).unwrap_or_default()
    }

    /// The reason and its key of an unavailable capability.
    fn unavailable(found: Found<Systemd>) -> (ErrorKey, String) {
        match ServiceCapability::of(found) {
            ServiceCapability::Unavailable { key, reason, .. } => (key, reason),
            ServiceCapability::Available(service) => panic!("unexpectedly available: {service:?}"),
        }
    }

    fn systemctl() -> Result<PathBuf, String> {
        Ok("/usr/bin/systemctl".into())
    }

    /// Installation files inside `dir` only: the per-user one where
    /// `XDG_DATA_HOME=<dir>/data` puts it (a substituted environment, never the
    /// process's own), the system one under the root `<dir>/root`. Both
    /// directories exist; a file is written only when its text is given.
    struct Files {
        candidates: InstallCandidates,
        user: PathBuf,
        system: PathBuf,
    }

    fn files(dir: &TempDir, user: Option<&str>, system: Option<&str>) -> Files {
        let data = dir.path().join("data");
        let user_path = wlr_host_env::user_install_file(&|name| {
            (name == "XDG_DATA_HOME").then(|| data.clone().into_os_string())
        })
        .expect("absolute XDG_DATA_HOME");
        assert!(user_path.starts_with(dir.path()), "{}", user_path.display());
        let candidates = InstallCandidates::new(Some(user_path.clone()), &dir.path().join("root"));
        let system_path = candidates.system().to_owned();
        assert!(
            system_path.starts_with(dir.path()),
            "{}",
            system_path.display()
        );
        for (path, text) in [(&user_path, user), (&system_path, system)] {
            std::fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
            if let Some(text) = text {
                std::fs::write(path, text).expect("write install file");
            }
        }
        Files {
            candidates,
            user: user_path,
            system: system_path,
        }
    }

    const USER_JSON: &str = r#"{"version":2,"service_unit":"user.service","engine":"/u/e"}"#;
    const SYSTEM_JSON: &str =
        r#"{"version":2,"service_unit":"system.service","launcher":"/usr/bin/l"}"#;

    fn available(found: Found<Systemd>) -> Service {
        match ServiceCapability::of(found) {
            ServiceCapability::Available(service) => service,
            ServiceCapability::Unavailable { reason, .. } => panic!("{reason}"),
        }
    }

    #[test]
    fn no_file_keeps_the_old_message_listing_every_place() {
        let dir = TempDir::new();
        let f = files(&dir, None, None);
        let (key, reason) = unavailable(capability_at(&f.candidates, systemctl));
        assert_eq!(key, ErrorKey::None, "the reason alone is the text");
        assert!(
            reason.starts_with("no installation file (looked for: "),
            "{reason}"
        );
        for path in [&f.user, &f.system] {
            assert!(reason.contains(&path.display().to_string()), "{reason}");
        }
    }

    #[test]
    fn only_user_file_is_used() {
        let dir = TempDir::new();
        let f = files(&dir, Some(USER_JSON), None);
        let service = available(capability_at(&f.candidates, systemctl));
        assert_eq!(service.unit(), "user.service");
        assert_eq!(service.install_source(), InstallSource::User);
        assert_eq!(service.install_path(), f.user);
    }

    #[test]
    fn only_system_file_is_the_fallback() {
        let dir = TempDir::new();
        let f = files(&dir, None, Some(SYSTEM_JSON));
        let service = available(capability_at(&f.candidates, systemctl));
        assert_eq!(service.unit(), "system.service");
        assert_eq!(service.install_source(), InstallSource::System);
        assert_eq!(service.install_path(), f.system);
    }

    #[test]
    fn user_file_wins_whole_without_merging() {
        let dir = TempDir::new();
        let f = files(&dir, Some(USER_JSON), Some(SYSTEM_JSON));
        let service = available(capability_at(&f.candidates, systemctl));
        assert_eq!(service.unit(), "user.service");
        assert_eq!(service.install_source(), InstallSource::User);
    }

    #[test]
    fn broken_user_file_does_not_fall_through_to_system() {
        let dir = TempDir::new();
        let f = files(&dir, Some("{not json"), Some(SYSTEM_JSON));
        let (key, reason) = unavailable(capability_at(&f.candidates, systemctl));
        assert_eq!(key, ErrorKey::InstallMalformed);
        assert!(reason.contains(&f.user.display().to_string()), "{reason}");
        assert!(!reason.contains("system.service"), "{reason}");
    }

    /// Regression: the old reader followed the link, took the dangling one for
    /// "no file" and silently drove the package's unit instead.
    #[test]
    fn dangling_user_link_is_an_error_not_the_system_file() {
        let dir = TempDir::new();
        let f = files(&dir, None, Some(SYSTEM_JSON));
        std::os::unix::fs::symlink(dir.path().join("gone.json"), &f.user).expect("symlink");
        let (key, reason) = unavailable(capability_at(&f.candidates, systemctl));
        assert_eq!(key, ErrorKey::InstallNotRegular, "{reason}");
        assert!(reason.contains(&f.user.display().to_string()), "{reason}");
        assert!(
            !reason.contains(&f.system.display().to_string()),
            "{reason}"
        );
    }

    /// Regression: unknown fields were ignored; now the file is refused with its
    /// own text ("different builds", not "damaged") and the field taken from the
    /// error, at the top level and inside `workers`.
    #[test]
    fn unknown_field_is_a_clear_error() {
        for (text, name) in [
            (
                r#"{"version":2,"service_unit":"a.service","future":1}"#,
                "future",
            ),
            (
                r#"{"version":2,"service_unit":"a.service","workers":{"extra":"/x"}}"#,
                "workers.extra",
            ),
        ] {
            let dir = TempDir::new();
            let f = files(&dir, Some(text), Some(SYSTEM_JSON));
            match ServiceCapability::of(capability_at(&f.candidates, systemctl)) {
                ServiceCapability::Unavailable { key, reason, field } => {
                    assert_eq!(key, ErrorKey::InstallUnknownField, "{text}: {reason}");
                    assert_eq!(field.as_deref(), Some(name), "{text}: {reason}");
                    assert!(reason.contains(&f.user.display().to_string()), "{reason}");
                }
                ServiceCapability::Available(service) => panic!("{text}: available {service:?}"),
            }
        }
    }

    #[test]
    fn each_install_error_gets_its_own_text() {
        let dir = TempDir::new();
        let key_of = |name: &str, user: &str| {
            let sub = TempDir::new();
            let f = files(&sub, Some(user), None);
            let (key, reason) = unavailable(capability_at(&f.candidates, systemctl));
            assert!(
                reason.contains(&f.user.display().to_string()),
                "{name}: {reason}"
            );
            key
        };
        let mut keys = vec![
            (
                key_of("version", r#"{"version":1,"service_unit":"a.service"}"#),
                ErrorKey::InstallVersion,
            ),
            (
                key_of("malformed", r#"{"version":2}"#),
                ErrorKey::InstallMalformed,
            ),
            (
                key_of("unit", r#"{"version":2,"service_unit":"a.timer"}"#),
                ErrorKey::InstallInvalidField,
            ),
            (
                key_of(
                    "worker",
                    r#"{"version":2,"service_unit":"a.service","workers":{"shader":"rel"}}"#,
                ),
                ErrorKey::InstallInvalidField,
            ),
            (
                key_of("large", &" ".repeat(70 << 10)),
                ErrorKey::InstallTooLarge,
            ),
        ];
        // A directory in place of the file.
        let f = files(&dir, None, None);
        std::fs::create_dir(&f.user).expect("dir");
        keys.push((
            unavailable(capability_at(&f.candidates, systemctl)).0,
            ErrorKey::InstallNotRegular,
        ));
        // An unreadable file (skipped when the tests run with rights to read it anyway).
        let sub = TempDir::new();
        let f = files(&sub, Some(USER_JSON), None);
        std::fs::set_permissions(&f.user, std::os::unix::fs::PermissionsExt::from_mode(0o000))
            .expect("chmod");
        if std::fs::read(&f.user).is_err() {
            keys.push((
                unavailable(capability_at(&f.candidates, systemctl)).0,
                ErrorKey::InstallUnreadable,
            ));
        }
        for (got, want) in keys {
            assert_eq!(got, want);
        }
    }

    #[test]
    fn null_unit_and_untrusted_systemctl_are_unavailable() {
        let dir = TempDir::new();
        let f = files(&dir, Some(r#"{"version":2,"service_unit":null}"#), None);
        let (key, reason) = unavailable(capability_at(&f.candidates, systemctl));
        assert_eq!(key, ErrorKey::None);
        assert!(reason.contains("service_unit: null"), "{reason}");

        let dir = TempDir::new();
        let f = files(
            &dir,
            Some(r#"{"version":2,"service_unit":"a.service"}"#),
            None,
        );
        let (key, reason) =
            unavailable(capability_at(
                &f.candidates,
                || Err("not root-owned".into()),
            ));
        assert_eq!(key, ErrorKey::None);
        assert!(reason.contains("not root-owned"), "{reason}");
    }

    #[test]
    fn actions_call_systemctl_user_with_the_unit() {
        let dir = TempDir::new();
        let (service, log) = mock(&dir, "echo active");
        service.start().expect("start");
        service.stop().expect("stop");
        assert_eq!(
            calls(&log),
            "--user --no-ask-password start -- wlr-test.service\n\
             --user --no-ask-password is-active -- wlr-test.service\n\
             --user --no-ask-password stop -- wlr-test.service\n"
        );
    }

    /// The launcher of the installation starts the service, and the systemctl it
    /// finds is the admitted one.
    #[test]
    fn the_launcher_starts_the_service() {
        let dir = TempDir::new();
        let (mut service, log) = mock(&dir, "echo active");
        let (launcher, started) =
            common::mock_tool(dir.path(), "launcher", "systemctl by-the-launcher");
        service.backend.launcher = Some(launcher.clone());
        service.start().expect("start");
        assert_eq!(calls(&started), "start\n");
        assert_eq!(
            calls(&log),
            "by-the-launcher\n--user --no-ask-password is-active -- wlr-test.service\n"
        );

        let everybody = std::os::unix::fs::PermissionsExt::from_mode(0o777);
        std::fs::set_permissions(&launcher, everybody).expect("chmod");
        let error = service.start().expect_err("anybody can write it");
        assert!(matches!(error, ServiceError::Failed { .. }), "{error}");
        assert_eq!(calls(&started), "start\n", "it is not run");
    }

    #[test]
    fn a_service_that_ended_after_its_start_had_no_display() {
        for word in ["inactive", "deactivating"] {
            let dir = TempDir::new();
            let (service, _) = mock(&dir, &format!("echo {word}"));
            let error = service.start().expect_err(word);
            assert!(matches!(error, ServiceError::NoDisplay { .. }), "{error}");
        }
    }

    #[test]
    fn is_active_reads_the_word_whatever_the_exit_code() {
        let dir = TempDir::new();
        for (body, state) in [
            ("echo active; exit 0", UnitState::Active),
            ("echo inactive; exit 3", UnitState::Inactive),
            ("echo failed; exit 3", UnitState::Failed),
            ("echo activating; exit 3", UnitState::Activating),
            (
                "echo maintenance; exit 3",
                UnitState::Other("maintenance".into()),
            ),
        ] {
            let (service, _) = mock(&dir, body);
            assert_eq!(service.is_active().expect(body), state);
        }
        assert!(UnitState::Activating.is_running());
        assert!(!UnitState::Failed.is_running());
    }

    #[test]
    fn failure_carries_the_systemctl_message() {
        let dir = TempDir::new();
        let (service, _) = mock(
            &dir,
            "echo 'Job for wlr-test.service failed because the start limit was hit.' >&2; exit 1",
        );
        let error = service.start().expect_err("start fails").to_string();
        assert!(error.contains("start limit was hit"), "{error}");
        assert!(error.contains("code 1"), "{error}");

        let (silent, _) = mock(&dir, "exit 1");
        let error = silent.is_active().expect_err("no word").to_string();
        assert!(
            error.contains("is-active wlr-test.service: code 1"),
            "{error}"
        );
    }

    #[test]
    fn deadline_stops_our_systemctl() {
        let dir = TempDir::new();
        let (service, _) = mock(&dir, "exec sleep 30");
        let begun = Instant::now();
        let error = service
            .run(Action::Stop, Duration::from_millis(300))
            .expect_err("times out");
        assert!(
            matches!(error, ServiceError::Timeout { verb: "stop", .. }),
            "{error}"
        );
        assert!(begun.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn missing_executable_is_a_spawn_error() {
        let service = with_systemctl("/nonexistent/systemctl".into(), "a.service");
        assert!(matches!(service.start(), Err(ServiceError::Spawn { .. })));
    }

    #[test]
    fn spawn_runs_off_the_calling_thread() {
        let dir = TempDir::new();
        let (service, _) = mock(&dir, "echo active");
        let (tx, rx) = std::sync::mpsc::channel();
        let caller = std::thread::current().id();
        service
            .spawn(Action::Query, move |result| {
                let _ = tx.send((std::thread::current().id(), result.ok()));
            })
            .expect("spawn");
        let (thread, outcome) = rx.recv_timeout(Duration::from_secs(10)).expect("result");
        assert_ne!(thread, caller);
        assert_eq!(outcome, Some(Outcome::State(UnitState::Active)));
    }
}
