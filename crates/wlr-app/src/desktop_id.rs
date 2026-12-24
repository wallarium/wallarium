//! Which desktop session this is, as a value to save and to compare after the
//! service was started again (decision `platform/desktop-id-is-the-display-server`).

use serde::{Deserialize, Serialize};

use crate::service_supervisor::Lifetime;

/// One session: the boot and the process that listens on its display. There is
/// no `==`: two sessions that nothing is known about would look the same.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DesktopId {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    server: Option<Lifetime>,
}

/// How a saved session relates to this one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sameness {
    Same,
    /// Another session of the same boot.
    Another,
    /// The machine was started again since.
    AnotherBoot,
    /// Within one boot, or without a known one, nothing tells.
    Unknown,
}

impl DesktopId {
    /// The session of this process. What cannot be found out stays unknown.
    pub(crate) fn current() -> Self {
        Self {
            boot: wlr_host_env::boot_id().ok(),
            server: display_server(),
        }
    }

    /// Another reading could tell more: the display may not have been there yet.
    pub(crate) fn is_partial(&self) -> bool {
        self.boot.is_none() || self.server.is_none()
    }

    /// One session that every test service runs in.
    #[cfg(test)]
    pub(crate) fn for_test(server: u32) -> Self {
        Self {
            boot: Some("test".into()),
            server: Some(Lifetime {
                pid: server,
                starttime: 1,
            }),
        }
    }

    pub(crate) fn compare(&self, other: &Self) -> Sameness {
        match (&self.boot, &other.boot) {
            (Some(one), Some(two)) if one == two => {}
            (Some(_), Some(_)) => return Sameness::AnotherBoot,
            _ => return Sameness::Unknown,
        }
        match (&self.server, &other.server) {
            (Some(one), Some(two)) if one == two => Sameness::Same,
            (Some(_), Some(_)) => Sameness::Another,
            _ => Sameness::Unknown,
        }
    }
}

#[cfg(target_os = "linux")]
fn display_server() -> Option<Lifetime> {
    let pid = wlr_platform::display_server()?;
    let pinned = crate::service_supervisor::PinnedProcess::pin(pid).ok()??;
    // The PID is of the one that listens, and not of a later process.
    pinned.unchanged().ok()?.then(|| pinned.lifetime())
}

/// Nothing else here outlives the service and names its session.
#[cfg(not(target_os = "linux"))]
fn display_server() -> Option<Lifetime> {
    None
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn id(boot: Option<&str>, server: Option<(u32, u64)>) -> DesktopId {
        DesktopId {
            boot: boot.map(str::to_owned),
            server: server.map(|(pid, starttime)| Lifetime { pid, starttime }),
        }
    }

    fn compare(one: &DesktopId, two: &DesktopId) -> Sameness {
        let result = one.compare(two);
        assert_eq!(two.compare(one), result, "either way");
        result
    }

    #[test]
    fn a_session_is_told_by_its_boot_and_the_run_of_its_display_server() {
        let this = id(Some("a"), Some((10, 500)));
        let saved = serde_json::to_vec(&this).unwrap();
        let saved: DesktopId = serde_json::from_slice(&saved).unwrap();
        assert_eq!(compare(&saved, &this), Sameness::Same);
        for other in [(11, 500), (10, 501)] {
            assert_eq!(
                compare(&this, &id(Some("a"), Some(other))),
                Sameness::Another
            );
        }
        // PIDs and start times repeat from boot to boot.
        for server in [Some((10, 500)), None] {
            assert_eq!(
                compare(&this, &id(Some("b"), server)),
                Sameness::AnotherBoot
            );
        }
    }

    #[test]
    fn what_is_not_known_is_never_the_same() {
        let known = id(Some("a"), Some((10, 500)));
        let no_server = id(Some("a"), None);
        let nothing = id(None, None);
        for (one, two) in [
            (&known, &no_server),
            (&no_server, &no_server),
            (&known, &nothing),
            (&nothing, &nothing),
            (&known, &id(None, Some((10, 500)))),
        ] {
            assert_eq!(compare(one, two), Sameness::Unknown, "{one:?} {two:?}");
        }
        assert_eq!(serde_json::to_value(&nothing).unwrap(), json!({}));
    }

    #[test]
    fn a_foreign_document_is_refused() {
        for document in [
            json!({"boot":"a","server":{"pid":1}}),
            json!({"boot":"a","more":1}),
        ] {
            assert!(serde_json::from_value::<DesktopId>(document).is_err());
        }
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn elsewhere_no_session_is_known() {
        let this = DesktopId::current();
        assert_eq!(this.compare(&this), Sameness::Unknown);
    }

    /// The display is named by the environment, so each case is a child process.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_same_display_gives_the_same_id_to_another_process() {
        const CHILD: &str = "WLR_TEST_DESKTOP_ID";
        const NAME: &str =
            "desktop_id::tests::the_same_display_gives_the_same_id_to_another_process";
        if std::env::var_os(CHILD).is_some() {
            println!(
                "id={}",
                serde_json::to_string(&DesktopId::current()).unwrap()
            );
            return;
        }
        let dir = std::env::temp_dir().join(format!("wlr-di-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let display = dir.join("d");
        let ask = || -> DesktopId {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([NAME, "--exact", "--nocapture"])
                .env(CHILD, "1")
                .env_remove("WAYLAND_SOCKET")
                .env("WAYLAND_DISPLAY", &display)
                .output()
                .unwrap();
            let text = String::from_utf8(output.stdout).unwrap();
            let line = text
                .lines()
                .find_map(|line| line.split_once("id="))
                .unwrap();
            serde_json::from_str(line.1).unwrap()
        };
        let listener = std::os::unix::net::UnixListener::bind(&display).unwrap();
        let first = ask();
        assert_eq!(first.compare(&ask()), Sameness::Same);
        assert_eq!(first.server.unwrap().pid, std::process::id());
        drop(listener);
        assert_eq!(first.compare(&ask()), Sameness::Unknown, "nobody listens");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
