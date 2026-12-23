//! How the wallpaper service of this host is started: what the CLI and the
//! picker advise, and the launchd job behind it, which the picker also drives
//! itself. Nothing is run here.

use crate::{InstallCandidates, InstallError, InstallRecord, LoadedInstall, ServiceNaming};

/// How the wallpaper service is started, from the installation file.
#[derive(Debug)]
pub enum ServiceStart {
    /// This shell command starts it.
    Command(String),
    /// Wallarium is not installed as a service: there is nothing to start.
    NotInstalled,
    /// The installation file does not tell; the error names it and the reason.
    Unknown(InstallError),
}

impl ServiceStart {
    /// The service of this process's user.
    pub fn of_this_host() -> Self {
        Self::of(
            InstallCandidates::from_env().load(),
            ServiceNaming::HOST,
            user_id(),
        )
    }

    fn of(install: Result<LoadedInstall, InstallError>, naming: ServiceNaming, uid: u32) -> Self {
        match install {
            Ok(install) => match install.record.service_unit() {
                Some(unit) => Self::Command(command(&install.record, unit, naming, uid)),
                None => Self::NotInstalled,
            },
            Err(InstallError::NotFound { .. }) => Self::NotInstalled,
            Err(error) => Self::Unknown(error),
        }
    }
}

/// The user in a launchd domain; no other platform asks for it.
#[cfg(unix)]
fn user_id() -> u32 {
    rustix::process::getuid().as_raw()
}

#[cfg(not(unix))]
fn user_id() -> u32 {
    0
}

/// The job of a LaunchAgent in the user's `gui` domain, as `launchctl` names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchAgent {
    domain: String,
    target: String,
    plist: String,
}

impl LaunchAgent {
    /// The agent `label` (admitted by [`crate::ServiceNaming::LaunchdLabel`])
    /// of user `uid`, its property list under `home`.
    pub fn new(label: &str, uid: u32, home: &str) -> Self {
        Self {
            domain: format!("gui/{uid}"),
            target: format!("gui/{uid}/{label}"),
            plist: format!(
                "{}/Library/LaunchAgents/{label}.plist",
                home.trim_end_matches('/')
            ),
        }
    }

    /// `gui/<uid>/<label>`.
    pub fn target(&self) -> &str {
        &self.target
    }

    /// The `launchctl` arguments that load the agent; they fail when it is loaded.
    pub fn bootstrap(&self) -> [&str; 3] {
        ["bootstrap", &self.domain, &self.plist]
    }

    /// The `launchctl` arguments that start the loaded agent; without `-k` a
    /// running one is left alone.
    pub fn kickstart(&self) -> [&str; 2] {
        ["kickstart", &self.target]
    }
}

fn command(install: &InstallRecord, unit: &str, naming: ServiceNaming, uid: u32) -> String {
    match (naming, install.launcher()) {
        // The launcher also passes the session's display to the service.
        (ServiceNaming::SystemdUnit, Some(launcher)) => {
            format!("{} start", shell_word(&launcher.to_string_lossy()))
        }
        (ServiceNaming::SystemdUnit, None) => format!("systemctl --user start {unit}"),
        (ServiceNaming::LaunchdLabel, _) => {
            // The shell expands `~`; a label has no character it would touch.
            let agent = LaunchAgent::new(unit, uid, "~");
            format!(
                "launchctl {}; launchctl {}",
                agent.bootstrap().join(" "),
                agent.kickstart().join(" ")
            )
        }
    }
}

/// `text` as one word of a POSIX shell, quoted only when it has to be.
fn shell_word(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+,:@%=".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{InstallSource, RecordError, SelectedInstall};

    fn installed(
        unit: Option<&str>,
        launcher: Option<&str>,
    ) -> Result<LoadedInstall, InstallError> {
        let json = serde_json::json!({"version":crate::INSTALL_SCHEMA,
            "service_unit":unit,"launcher":launcher});
        Ok(LoadedInstall {
            selected: SelectedInstall {
                source: InstallSource::User,
                path: PathBuf::from("/i/install.json"),
            },
            record: InstallRecord::from_json(json.to_string().as_bytes()).unwrap(),
        })
    }

    /// The command of an installation whose service has a name both systemd
    /// and launchd admit.
    fn command(launcher: Option<&str>, naming: ServiceNaming) -> String {
        match ServiceStart::of(installed(Some("wallpaper.service"), launcher), naming, 501) {
            ServiceStart::Command(command) => command,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_start_command_follows_the_installation() {
        let launcher = Some("/opt/w/wallarium-session");
        assert_eq!(
            command(launcher, ServiceNaming::SystemdUnit),
            "/opt/w/wallarium-session start"
        );
        assert_eq!(
            command(None, ServiceNaming::SystemdUnit),
            "systemctl --user start wallpaper.service"
        );
        for launcher in [launcher, None] {
            assert_eq!(
                command(launcher, ServiceNaming::LaunchdLabel),
                "launchctl bootstrap gui/501 ~/Library/LaunchAgents/wallpaper.service.plist; \
                 launchctl kickstart gui/501/wallpaper.service"
            );
        }
    }

    /// Nothing to start and not knowing it are different answers: a broken
    /// installation file is named with its reason.
    #[test]
    fn a_missing_service_and_an_unreadable_file_are_told_apart() {
        let of = |install| ServiceStart::of(install, ServiceNaming::HOST, 501);
        assert!(matches!(
            of(installed(None, Some("/opt/w/s"))),
            ServiceStart::NotInstalled
        ));
        assert!(matches!(
            of(Err(InstallError::NotFound {
                searched: Vec::new()
            })),
            ServiceStart::NotInstalled
        ));
        let broken = of(Err(InstallError::Record {
            path: PathBuf::from("/i/install.json"),
            source: RecordError::Malformed("not JSON".into()),
        }));
        let ServiceStart::Unknown(error) = broken else {
            panic!("{broken:?}");
        };
        assert_eq!(error.to_string(), "/i/install.json: not JSON");
    }

    /// One word whatever the path holds; a shell runs such a command in the
    /// CLI's tests.
    #[test]
    fn a_launcher_path_stays_one_word_in_the_shell() {
        for (path, word) in [
            ("/plain/s-1.sh", "/plain/s-1.sh"),
            ("/home/a b/s", "'/home/a b/s'"),
            ("/$(x)/`y`;s", "'/$(x)/`y`;s'"),
            ("/it's/s", r"'/it'\''s/s'"),
        ] {
            assert_eq!(
                command(Some(path), ServiceNaming::SystemdUnit),
                format!("{word} start")
            );
        }
    }
}
