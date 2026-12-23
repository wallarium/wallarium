//! KDE Plasma's desktop icons above the wallpaper: switches Plasma's desktops
//! to the Wallarium wallpaper type and back (decision
//! `gui/plasma-icons-switch`).
//!
//! plasmashell runs a short script per question (`evaluateScript`). A desktop
//! keeps the type it had before in its own Plasma configuration, so each one
//! gets its own back, also after Plasma or the picker was restarted. Plasma
//! takes any type name without complaint, even of a type it cannot load, so
//! its answer proves nothing: the switch is confirmed by the wallpaper
//! service. The service learns of a scripted change only from the type itself
//! once it is on a desktop, and then reports the wallpaper below the icons
//! ([`Icons::Shown`]).

use std::{ffi::OsString, path::PathBuf};

use serde::Deserialize;
use wlr_control::protocol::{DesktopManager, StackingRule, Status};

use crate::desktop_warning::DesktopView;

/// Id of the wallpaper type (`data/plasma`).
pub const WALLPAPER_TYPE: &str = "io.github.wallarium";

/// Plasma's desktops: one per monitor and activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct Desktops {
    pub total: u32,
    /// Those with the Wallarium type.
    pub ours: u32,
}

/// Why the switch did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The wallpaper type is in none of the data directories.
    NotInstalled,
    /// plasmashell is not there or did not answer in time.
    NoAnswer(String),
    /// plasmashell refused the script (locked settings, for example).
    Refused(String),
    /// Plasma took the type, but no desktop showed it; the previous types are
    /// back.
    NotShown,
    /// The previous types could not be given back.
    NotRestored(String),
}

impl Refusal {
    /// Code for `PlasmaBackend.refusal` (`ui/plasma.slint`); 0 is none.
    pub fn code(&self) -> i32 {
        match self {
            Self::NotInstalled => 1,
            Self::NoAnswer(_) => 2,
            Self::Refused(_) => 3,
            Self::NotShown => 4,
            Self::NotRestored(_) => 5,
        }
    }

    /// What Plasma or the bus said.
    pub fn detail(&self) -> &str {
        match self {
            Self::NotInstalled | Self::NotShown => "",
            Self::NoAnswer(detail) | Self::Refused(detail) | Self::NotRestored(detail) => detail,
        }
    }
}

/// What the service sees of Plasma's icons on the monitors with a wallpaper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icons {
    /// No wallpaper stands next to a Plasma desktop.
    NoWallpaper,
    /// On some monitor the wallpaper covers them.
    Covered,
    /// They are above the wallpaper on every such monitor.
    Shown,
}

impl Icons {
    /// Reads the desktop profiles of `status`.
    pub fn of(status: &Status) -> Self {
        let mut icons = Self::NoWallpaper;
        for output in &status.outputs {
            // The view leaves out profiles of monitors that show nothing.
            if DesktopView::of_output(Some(output))
                .is_none_or(|view| view.manager != Some(DesktopManager::Plasma))
            {
                continue;
            }
            let shown = output
                .desktop
                .as_ref()
                .is_some_and(|desktop| desktop.rule == StackingRule::BelowManager && desktop.held);
            if !shown {
                return Self::Covered;
            }
            icons = Self::Shown;
        }
        icons
    }
}

/// Whether the wallpaper type is in a data directory of the session, where
/// plasmashell looks for it (`$XDG_DATA_HOME`, then `$XDG_DATA_DIRS`).
pub fn is_installed(env: &dyn Fn(&str) -> Option<OsString>) -> bool {
    let set = |name: &str| env(name).filter(|value| !value.is_empty());
    let own = set("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| set("HOME").map(|home| PathBuf::from(home).join(".local/share")));
    let shared = set("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    own.into_iter()
        .chain(std::env::split_paths(&shared))
        .filter(|dir| dir.is_absolute())
        .any(|dir| {
            dir.join("plasma/wallpapers")
                .join(WALLPAPER_TYPE)
                .join("metadata.json")
                .is_file()
        })
}

/// Counts the desktops.
#[cfg(any(test, target_os = "linux"))]
fn count_script() -> String {
    format!(
        "const all = desktops(); print(JSON.stringify({{total: all.length, \
         ours: all.filter((d) => d.wallpaperPlugin === \"{WALLPAPER_TYPE}\").length}}))"
    )
}

/// The configuration of the type on a desktop `d`, where the switch notes what
/// it needs to go back.
#[cfg(any(test, target_os = "linux"))]
fn open_notes() -> String {
    format!("d.currentConfigGroup = [\"Wallpaper\", \"{WALLPAPER_TYPE}\", \"General\"];")
}

/// Gives every other desktop the type. `attempt` marks the ones changed now.
#[cfg(any(test, target_os = "linux"))]
fn enable_script(attempt: &str) -> String {
    let notes = open_notes();
    format!(
        "for (const d of desktops()) {{ const before = d.wallpaperPlugin; \
         if (before === \"{WALLPAPER_TYPE}\") continue; {notes} \
         d.writeConfig(\"PreviousPlugin\", before); d.writeConfig(\"Attempt\", \"{attempt}\"); \
         d.wallpaperPlugin = \"{WALLPAPER_TYPE}\"; }}"
    )
}

/// Gives the desktops with the type their previous one: all of them, or those
/// of one `attempt`. A desktop whose type the user chose in Plasma itself has
/// no note and gets Plasma's own default.
#[cfg(any(test, target_os = "linux"))]
fn restore_script(attempt: Option<&str>) -> String {
    let notes = open_notes();
    let only = attempt.map_or_else(String::new, |attempt| {
        format!("if (d.readConfig(\"Attempt\", \"\") !== \"{attempt}\") continue;")
    });
    format!(
        "for (const d of desktops()) {{ if (d.wallpaperPlugin !== \"{WALLPAPER_TYPE}\") continue; \
         {notes} {only} const before = d.readConfig(\"PreviousPlugin\", \"\"); \
         d.writeConfig(\"PreviousPlugin\", \"\"); d.writeConfig(\"Attempt\", \"\"); \
         d.wallpaperPlugin = before || \"org.kde.image\"; }}"
    )
}

#[cfg(target_os = "linux")]
pub use linux::{count, enable, is_present, restore};

#[cfg(target_os = "linux")]
mod linux {
    use std::time::Duration;

    use zbus::{
        blocking::{Connection, connection, fdo::DBusProxy},
        names::BusName,
    };

    use super::{Desktops, Refusal, count_script, enable_script, is_installed, restore_script};

    const SHELL: &str = "org.kde.plasmashell";
    /// plasmashell loads the type inside the call.
    const ANSWER: Duration = Duration::from_secs(10);

    fn session() -> Result<Connection, zbus::Error> {
        connection::Builder::session()?
            .method_timeout(ANSWER)
            .build()
    }

    /// Whether plasmashell runs in this session. Blocks for a round trip, as
    /// every call here.
    ///
    /// # Errors
    /// The session bus did not answer.
    pub fn is_present() -> Result<bool, zbus::Error> {
        Ok(DBusProxy::new(&session()?)?.name_has_owner(BusName::try_from(SHELL)?)?)
    }

    fn evaluate(script: &str) -> Result<String, Refusal> {
        let answer = session().and_then(|bus| {
            bus.call_method(
                Some(SHELL),
                "/PlasmaShell",
                Some("org.kde.PlasmaShell"),
                "evaluateScript",
                &script,
            )?
            .body()
            .deserialize::<String>()
        });
        answer.map_err(|error| match &error {
            zbus::Error::MethodError(name, _, _)
                if !matches!(
                    name.as_str(),
                    "org.freedesktop.DBus.Error.ServiceUnknown"
                        | "org.freedesktop.DBus.Error.NameHasNoOwner"
                        | "org.freedesktop.DBus.Error.NoReply"
                ) =>
            {
                Refusal::Refused(error.to_string())
            }
            _ => Refusal::NoAnswer(error.to_string()),
        })
    }

    /// Plasma's desktops as they are now.
    ///
    /// # Errors
    /// plasmashell did not answer.
    pub fn count() -> Result<Desktops, Refusal> {
        let answer = evaluate(&count_script())?;
        serde_json::from_str(answer.trim()).map_err(|error| Refusal::Refused(error.to_string()))
    }

    /// Gives every desktop the Wallarium type. Whether Plasma can show it is
    /// not known yet; `attempt` takes this switch back ([`restore`]).
    ///
    /// # Errors
    /// The type is not installed or Plasma refused; nothing stays changed.
    pub fn enable(attempt: &str) -> Result<(), Refusal> {
        if !is_installed(&|name| std::env::var_os(name)) {
            return Err(Refusal::NotInstalled);
        }
        let Err(refusal) = evaluate(&enable_script(attempt)) else {
            return Ok(());
        };
        // It may have run in part, or answered too late.
        match restore(Some(attempt)) {
            // Nobody there changed anything.
            Ok(()) | Err(Refusal::NoAnswer(_)) => Err(refusal),
            Err(failed) => Err(failed),
        }
    }

    /// Gives every desktop its previous type, or only those `attempt` changed.
    ///
    /// # Errors
    /// plasmashell did not answer or refused.
    pub fn restore(attempt: Option<&str>) -> Result<(), Refusal> {
        evaluate(&restore_script(attempt)).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;

    use super::*;
    use crate::test_support::TempDir;

    fn status(desktops: &[(&str, serde_json::Value)]) -> Status {
        let outputs: Vec<_> = desktops
            .iter()
            .enumerate()
            .map(|(index, (stage, desktop))| {
                json!({
                    "name": format!("DP-{index}"),
                    "stage": stage,
                    "connected": true,
                    "enabled": true,
                    "paused": {"manual": false, "automatic": false},
                    "confirmed": null,
                    "desired": null,
                    "last_failure": null,
                    "recovery": null,
                    "generation": 1,
                    "desktop": desktop,
                })
            })
            .collect();
        serde_json::from_value(json!({
            "revision": 3,
            "durability_unknown": false,
            "previous_owner_unconfirmed": false,
            "last_error": null,
            "desktop_policy": {"mode": "auto"},
            "outputs": outputs,
            "wallpapers": [],
            "settings": {},
            "installation": wlr_control::protocol::InstallationStatus::default(),
        }))
        .expect("a status with desktop profiles parses")
    }

    #[test]
    fn icons_are_shown_only_when_every_plasma_monitor_with_a_wallpaper_shows_them() {
        let below =
            json!({"manager": "plasma", "rule": "below-manager", "held": true, "warnings": []});
        let moving =
            json!({"manager": "plasma", "rule": "below-manager", "held": false, "warnings": []});
        let above = json!({"manager": "plasma", "rule": "above-manager", "held": true,
            "warnings": ["desktop-icons-hidden"]});
        let other =
            json!({"manager": "xfdesktop", "rule": "below-manager", "held": true, "warnings": []});
        let icons = |desktops: &[(&str, serde_json::Value)]| Icons::of(&status(desktops));
        assert_eq!(icons(&[]), Icons::NoWallpaper);
        assert_eq!(icons(&[("active", other)]), Icons::NoWallpaper);
        assert_eq!(icons(&[("stopped", below.clone())]), Icons::NoWallpaper);
        assert_eq!(icons(&[("active", below.clone())]), Icons::Shown);
        assert_eq!(
            icons(&[("active", below.clone()), ("active", above)]),
            Icons::Covered
        );
        assert_eq!(
            icons(&[("active", below), ("active", moving)]),
            Icons::Covered
        );
    }

    #[test]
    fn the_type_is_looked_for_where_plasma_looks() {
        let root = TempDir::new();
        let shared = root.path().join("shared");
        let env = |name: &str| -> Option<OsString> {
            match name {
                "HOME" => Some(root.path().into()),
                "XDG_DATA_DIRS" => std::env::join_paths(["/nowhere".into(), shared.clone()]).ok(),
                _ => None,
            }
        };
        assert!(!is_installed(&env));
        for data in [root.path().join(".local/share"), shared.clone()] {
            let dir = data.join("plasma/wallpapers").join(WALLPAPER_TYPE);
            fs::create_dir_all(&dir).expect("the type's directory");
            assert!(!is_installed(&env), "a directory alone is no type");
            fs::write(dir.join("metadata.json"), "{}").expect("its metadata");
            assert!(is_installed(&env), "{}", data.display());
            fs::remove_file(dir.join("metadata.json")).expect("removed");
        }
    }

    #[test]
    fn a_failed_attempt_takes_back_only_its_own_desktops() {
        assert!(enable_script("7-1").contains("d.writeConfig(\"Attempt\", \"7-1\")"));
        assert!(restore_script(Some("7-1")).contains("!== \"7-1\") continue;"));
        assert!(!restore_script(None).contains("readConfig(\"Attempt\""));
    }

    #[test]
    fn the_id_is_that_of_the_shipped_type() {
        let metadata: serde_json::Value =
            serde_json::from_str(include_str!("../data/plasma/metadata.json"))
                .expect("the type's metadata");
        assert_eq!(metadata["KPlugin"]["Id"], WALLPAPER_TYPE);
    }
}
