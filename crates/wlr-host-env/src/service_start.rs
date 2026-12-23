//! How the installed wallpaper service is started: the shell command the CLI
//! and the picker advise, and the launchd job behind it, which the picker also
//! drives itself. Nothing is run here.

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

/// Starts a manager by hand where no service is installed: it needs a private
/// directory of its own, and clients find it through its link.
const BY_HAND: &str = r#"wallarium manager serve --state-dir "$(mktemp -d)""#;

/// The shell command that starts the service of this installation, or a
/// manager by hand when no service is installed.
#[cfg(unix)]
pub fn service_start_command() -> String {
    // Without a readable installation file no service is known.
    let install = crate::InstallCandidates::from_env().load().ok();
    start_command(
        install.as_ref().map(|install| &install.record),
        crate::ServiceNaming::HOST,
        rustix::process::getuid().as_raw(),
    )
}

/// The shell command that starts a manager by hand: no service exists here.
#[cfg(not(unix))]
pub fn service_start_command() -> String {
    BY_HAND.to_owned()
}

#[cfg(unix)]
fn start_command(
    install: Option<&crate::InstallRecord>,
    naming: crate::ServiceNaming,
    uid: u32,
) -> String {
    use crate::ServiceNaming;

    let Some((install, unit)) =
        install.and_then(|install| Some((install, install.service_unit()?)))
    else {
        return BY_HAND.to_owned();
    };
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
#[cfg(unix)]
fn shell_word(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+,:@%=".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{InstallRecord, ServiceNaming};

    fn record(launcher: Option<&str>) -> InstallRecord {
        // A name both systemd and launchd admit.
        let json = serde_json::json!({"version":crate::INSTALL_SCHEMA,
            "service_unit":"wallpaper.service","launcher":launcher});
        InstallRecord::from_json(json.to_string().as_bytes()).unwrap()
    }

    #[test]
    fn the_start_command_follows_the_installation() {
        let launcher = record(Some("/opt/w/wallarium-session"));
        let unit = record(None);
        let command = |record, naming| start_command(record, naming, 501);
        assert_eq!(
            command(Some(&launcher), ServiceNaming::SystemdUnit),
            "/opt/w/wallarium-session start"
        );
        assert_eq!(
            command(Some(&unit), ServiceNaming::SystemdUnit),
            "systemctl --user start wallpaper.service"
        );
        for record in [&launcher, &unit] {
            assert_eq!(
                command(Some(record), ServiceNaming::LaunchdLabel),
                "launchctl bootstrap gui/501 ~/Library/LaunchAgents/wallpaper.service.plist; \
                 launchctl kickstart gui/501/wallpaper.service"
            );
        }
        for naming in [ServiceNaming::SystemdUnit, ServiceNaming::LaunchdLabel] {
            assert_eq!(command(None, naming), BY_HAND);
        }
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
                start_command(Some(&record(Some(path))), ServiceNaming::SystemdUnit, 1),
                format!("{word} start")
            );
        }
    }
}
