//! KDE Plasma's desktop icons above the wallpaper: switches Plasma's desktops
//! to the Wallarium wallpaper type and back (decision
//! `gui/plasma-icons-switch`).
//!
//! plasmashell runs a short script per question (`evaluateScript`). A desktop
//! keeps the type it had before in its own Plasma configuration, so each one
//! gets its own back, also after Plasma or the picker was restarted.
//!
//! Plasma takes any type name without complaint, even of a type it cannot
//! load, so its answer proves nothing. A switch is an *attempt* with a name of
//! its own, noted on every desktop it changes. The type copies that name once
//! it is on a desktop (`data/plasma/main.qml`); then the wallpaper service has
//! to report the wallpaper below the icons ([`Icons::Shown`]). An attempt that
//! is not confirmed in [`CONFIRM`] is taken back. Its note stays until then, so
//! a picker closed meanwhile finds it at the next start and finishes it.
//!
//! [`Switch`] decides, the caller carries out its [`Step`]s.

use std::{ffi::OsString, path::PathBuf, time::Duration};

use serde::Deserialize;
use wlr_control::protocol::{DesktopManager, StackingRule, Status};

use crate::desktop_warning::DesktopView;

/// Id of the wallpaper type (`data/plasma`).
pub const WALLPAPER_TYPE: &str = "io.github.wallarium";

/// Longest wait for a switch to be confirmed: Plasma loads the type and maps
/// its windows anew, then the service asks and orders them.
pub const CONFIRM: Duration = Duration::from_secs(15);
/// Between two looks for the type's answer.
pub const LOOK_AGAIN: Duration = Duration::from_millis(500);

/// Plasma's desktops: one per monitor and activity.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Desktops {
    pub total: u32,
    /// Those with the Wallarium type.
    pub ours: u32,
    /// The attempt nobody finished.
    pub attempt: Option<String>,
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
    /// The type came, but the service did not put the wallpaper below the
    /// icons; the previous types are back.
    NotOrdered,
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
            Self::NotOrdered => 6,
        }
    }

    /// What Plasma or the bus said.
    pub fn detail(&self) -> &str {
        match self {
            Self::NotInstalled | Self::NotShown | Self::NotOrdered => "",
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

/// What happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Happened {
    /// The user asked for the icons above the wallpaper, or for Plasma's
    /// previous wallpapers.
    EnablePressed,
    RestorePressed,
    /// The service's status; `None` without the service.
    Status(Option<Icons>),
    /// The answers to the [`Step`]s of the same names.
    Counted(Result<Desktops, Refusal>),
    Enabled(Result<(), Refusal>),
    Looked(Result<bool, Refusal>),
    Restored(Result<(), Refusal>),
    /// [`LOOK_AGAIN`] and [`CONFIRM`] passed.
    LookAgain,
    TimeIsUp,
}

/// What the caller has to do; `Count` to `AskService` go to Plasma, one after
/// another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Count,
    Enable {
        attempt: String,
    },
    /// Whether the type answered for `attempt` on every desktop in sight.
    Look {
        attempt: String,
    },
    /// Forget that `attempt` was open: it is confirmed.
    Settle {
        attempt: String,
    },
    /// Give back the previous types: all, or those of one attempt.
    Restore {
        attempt: Option<String>,
    },
    /// Make the service look at Plasma's desktops: a type that never loaded
    /// does not say that it left.
    AskService,
    /// [`Happened::LookAgain`] after [`LOOK_AGAIN`].
    Wait,
    /// [`Happened::TimeIsUp`] after [`CONFIRM`], from now.
    StartClock,
    StopClock,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    Idle,
    /// Plasma was told to change the types.
    Enabling {
        attempt: String,
    },
    /// The type has not answered on every desktop yet.
    Loading {
        attempt: String,
    },
    /// It has; the service has not ordered the windows yet.
    Ordering {
        attempt: String,
    },
    /// `because` it was not confirmed.
    TakingBack {
        because: Refusal,
    },
    Restoring,
}

/// The switch between Plasma's wallpaper and its icons above ours.
#[derive(Debug)]
pub struct Switch {
    phase: Phase,
    icons: Option<Icons>,
    desktops: Desktops,
    refusal: Option<Refusal>,
    /// [`CONFIRM`] runs. Without the service it waits: nobody could confirm.
    clock: bool,
}

impl Default for Switch {
    fn default() -> Self {
        Self {
            phase: Phase::Idle,
            icons: None,
            desktops: Desktops::default(),
            refusal: None,
            clock: false,
        }
    }
}

impl Switch {
    /// Takes note of `happened`; the steps are in the order to begin them.
    /// `name` names a new attempt.
    pub fn on(&mut self, happened: Happened, name: impl FnOnce() -> String) -> Vec<Step> {
        match happened {
            Happened::EnablePressed if self.phase == Phase::Idle => {
                self.refusal = None;
                let attempt = name();
                self.phase = Phase::Enabling {
                    attempt: attempt.clone(),
                };
                vec![Step::Enable { attempt }]
            }
            // Without the service an open attempt waits for as long as it takes:
            // the way back stays open.
            Happened::RestorePressed if self.phase == Phase::Idle || self.waits_for_service() => {
                self.refusal = None;
                self.phase = Phase::Restoring;
                vec![Step::Restore { attempt: None }]
            }
            Happened::EnablePressed | Happened::RestorePressed => Vec::new(),
            Happened::Status(icons) => {
                self.icons = icons;
                let mut steps = self.run_clock();
                steps.extend(self.confirm());
                steps
            }
            Happened::Counted(Ok(desktops)) => {
                self.desktops = desktops;
                let left = self.desktops.attempt.clone();
                match left {
                    Some(attempt) if self.phase == Phase::Idle => self.load(attempt),
                    _ => Vec::new(),
                }
            }
            // What was known stays; the next look asks again.
            Happened::Counted(Err(_)) => Vec::new(),
            Happened::Enabled(result) => match (self.phase.clone(), result) {
                (Phase::Enabling { attempt }, Ok(())) => self.load(attempt),
                (Phase::Enabling { .. }, Err(refusal)) => self.end(Some(refusal)),
                _ => Vec::new(),
            },
            Happened::Looked(result) => match (self.phase.clone(), result) {
                (Phase::Loading { attempt }, Ok(true)) => {
                    self.phase = Phase::Ordering { attempt };
                    let steps = self.confirm();
                    if steps.is_empty() {
                        vec![Step::AskService]
                    } else {
                        steps
                    }
                }
                // A busy Plasma may answer the next time.
                (Phase::Loading { .. }, Ok(false) | Err(_)) => vec![Step::Wait],
                _ => Vec::new(),
            },
            Happened::LookAgain => match &self.phase {
                Phase::Loading { attempt } => vec![Step::Look {
                    attempt: attempt.clone(),
                }],
                _ => Vec::new(),
            },
            Happened::TimeIsUp => {
                self.clock = false;
                let (attempt, because) = match self.phase.clone() {
                    Phase::Loading { attempt } => (attempt, Refusal::NotShown),
                    Phase::Ordering { attempt } => (attempt, Refusal::NotOrdered),
                    _ => return Vec::new(),
                };
                self.phase = Phase::TakingBack { because };
                vec![Step::Restore {
                    attempt: Some(attempt),
                }]
            }
            Happened::Restored(result) => {
                let failed = |refusal: Refusal| Refusal::NotRestored(refusal.detail().to_owned());
                let refusal = match (self.phase.clone(), result) {
                    (Phase::TakingBack { because }, Ok(())) => Some(because),
                    (Phase::Restoring, Ok(())) => None,
                    (Phase::TakingBack { .. } | Phase::Restoring, Err(refusal)) => {
                        Some(failed(refusal))
                    }
                    _ => return Vec::new(),
                };
                let mut steps = vec![Step::AskService];
                steps.extend(self.end(refusal));
                steps
            }
        }
    }

    /// Waits for the type of `attempt`.
    fn load(&mut self, attempt: String) -> Vec<Step> {
        self.phase = Phase::Loading {
            attempt: attempt.clone(),
        };
        let mut steps = self.run_clock();
        steps.push(Step::Look { attempt });
        steps
    }

    /// Plasma has done its part and only the service could confirm it.
    fn is_open(&self) -> bool {
        matches!(self.phase, Phase::Loading { .. } | Phase::Ordering { .. })
    }

    fn waits_for_service(&self) -> bool {
        self.is_open() && self.icons.is_none()
    }

    fn run_clock(&mut self) -> Vec<Step> {
        let runs = self.is_open() && self.icons.is_some();
        if runs == self.clock {
            return Vec::new();
        }
        self.clock = runs;
        vec![if runs {
            Step::StartClock
        } else {
            Step::StopClock
        }]
    }

    fn confirm(&mut self) -> Vec<Step> {
        let Phase::Ordering { attempt } = &self.phase else {
            return Vec::new();
        };
        if self.icons != Some(Icons::Shown) {
            return Vec::new();
        }
        let settle = Step::Settle {
            attempt: attempt.clone(),
        };
        let mut steps = vec![settle];
        steps.extend(self.end(None));
        steps
    }

    fn end(&mut self, refusal: Option<Refusal>) -> Vec<Step> {
        self.phase = Phase::Idle;
        self.refusal = refusal;
        let mut steps = self.run_clock();
        steps.push(Step::Count);
        steps
    }

    /// 0 idle, 1 switching on, 2 going back, 3 switched on but waiting for the
    /// service (`PlasmaBackend.busy`).
    pub fn busy(&self) -> i32 {
        match self.phase {
            _ if self.waits_for_service() => 3,
            Phase::Idle => 0,
            Phase::Enabling { .. }
            | Phase::Loading { .. }
            | Phase::Ordering { .. }
            | Phase::TakingBack { .. } => 1,
            Phase::Restoring => 2,
        }
    }

    pub fn icons(&self) -> Option<Icons> {
        self.icons
    }

    pub fn desktops(&self) -> &Desktops {
        &self.desktops
    }

    pub fn refusal(&self) -> Option<&Refusal> {
        self.refusal.as_ref()
    }
}

/// Counts the desktops and finds an open attempt.
#[cfg(any(test, target_os = "linux"))]
fn count_script() -> String {
    let notes = open_notes();
    format!(
        "const found = {{total: 0, ours: 0, attempt: null}}; \
         for (const d of desktops()) {{ found.total += 1; \
         if (d.wallpaperPlugin !== \"{WALLPAPER_TYPE}\") continue; found.ours += 1; {notes} \
         found.attempt = d.readConfig(\"Attempt\", \"\") || found.attempt; }} \
         print(JSON.stringify(found))"
    )
}

/// Whether the type answered for `attempt` on the desktops in sight. Plasma
/// loads the others only when their monitor or activity comes; the desktop of
/// an unplugged monitor keeps its number.
#[cfg(any(test, target_os = "linux"))]
fn look_script(attempt: &str) -> String {
    let notes = open_notes();
    format!(
        "let shown = true; for (const d of desktopsForActivity(currentActivity())) {{ \
         if (d.screen < 0 || d.screen >= screenCount || d.wallpaperPlugin !== \"{WALLPAPER_TYPE}\") continue; {notes} \
         if (d.readConfig(\"Attempt\", \"\") === \"{attempt}\" \
         && d.readConfig(\"Shown\", \"\") !== \"{attempt}\") shown = false; }} print(shown)"
    )
}

/// Forgets that `attempt` was open.
#[cfg(any(test, target_os = "linux"))]
fn settle_script(attempt: &str) -> String {
    let notes = open_notes();
    format!(
        "for (const d of desktops()) {{ if (d.wallpaperPlugin !== \"{WALLPAPER_TYPE}\") continue; \
         {notes} if (d.readConfig(\"Attempt\", \"\") === \"{attempt}\") d.writeConfig(\"Attempt\", \"\"); }}"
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
pub use linux::{ask_service, count, enable, is_present, look, restore, settle};

#[cfg(target_os = "linux")]
mod linux {
    use std::{collections::HashMap, time::Duration};

    use zbus::{
        blocking::{Connection, connection, fdo::DBusProxy},
        names::BusName,
    };

    use super::{
        Desktops, Refusal, count_script, enable_script, is_installed, look_script, restore_script,
        settle_script,
    };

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
        call("evaluateScript", &script, |reply| {
            reply.body().deserialize::<String>()
        })
    }

    fn call<T>(
        method: &str,
        body: &(impl serde::Serialize + zbus::zvariant::DynamicType),
        read: impl FnOnce(zbus::Message) -> Result<T, zbus::Error>,
    ) -> Result<T, Refusal> {
        let answer = session().and_then(|bus| {
            read(bus.call_method(
                Some(SHELL),
                "/PlasmaShell",
                Some("org.kde.PlasmaShell"),
                method,
                body,
            )?)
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

    /// Whether the type answered for `attempt` on every desktop in sight.
    ///
    /// # Errors
    /// plasmashell did not answer or refused.
    pub fn look(attempt: &str) -> Result<bool, Refusal> {
        evaluate(&look_script(attempt)).map(|answer| answer.trim() == "true")
    }

    /// Forgets that `attempt` was open.
    ///
    /// # Errors
    /// plasmashell did not answer or refused.
    pub fn settle(attempt: &str) -> Result<(), Refusal> {
        evaluate(&settle_script(attempt)).map(drop)
    }

    /// Makes plasmashell signal `wallpaperChanged`, on which the service asks
    /// it for the types again: setting the type a desktop has, without any
    /// parameter, changes nothing else.
    ///
    /// # Errors
    /// plasmashell did not answer or refused.
    pub fn ask_service() -> Result<(), Refusal> {
        let first = "const d = desktopForScreen(0); print(d ? d.wallpaperPlugin : \"\")";
        let kind = evaluate(first)?;
        if kind.trim().is_empty() {
            return Ok(());
        }
        let parameters = HashMap::<&str, zbus::zvariant::Value<'_>>::new();
        call(
            "setWallpaper",
            &(kind.trim(), parameters, 0_u32),
            |_| Ok(()),
        )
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

    /// Plasma with the desktops the scripts are about, the service that hears
    /// of a type only from the loaded type or when it is made to ask, and the
    /// picker between them.
    #[derive(Default)]
    struct World {
        switch: Switch,
        /// Each desktop's type and the attempt it is marked with.
        desktops: Vec<(&'static str, Option<String>)>,
        type_loads: bool,
        service: bool,
        /// What the service last heard: our type is there.
        heard: bool,
        clock: bool,
        named: u32,
    }

    impl World {
        fn new(type_loads: bool) -> Self {
            let mut world = Self {
                desktops: vec![("image", None), ("color", None)],
                type_loads,
                service: true,
                ..Self::default()
            };
            world.status();
            world
        }

        fn ours(&self) -> bool {
            self.desktops.iter().all(|(kind, _)| *kind == "ours")
        }

        fn status(&mut self) {
            let icons = self.service.then_some(if self.heard {
                Icons::Shown
            } else {
                Icons::Covered
            });
            self.on(Happened::Status(icons));
        }

        fn on(&mut self, happened: Happened) {
            self.named += 1;
            let name = format!("try-{}", self.named);
            for step in self.switch.on(happened, || name) {
                self.carry_out(step);
            }
        }

        fn carry_out(&mut self, step: Step) {
            match step {
                Step::Count => {
                    let ours = self.desktops.iter().filter(|(kind, _)| *kind == "ours");
                    let desktops = Desktops {
                        total: 2,
                        ours: ours.clone().count().try_into().expect("two at most"),
                        attempt: ours.filter_map(|(_, attempt)| attempt.clone()).next(),
                    };
                    self.on(Happened::Counted(Ok(desktops)));
                }
                Step::Enable { attempt } => {
                    self.desktops.fill(("ours", Some(attempt)));
                    self.on(Happened::Enabled(Ok(())));
                    if self.type_loads {
                        self.heard = true;
                        self.status();
                    }
                }
                Step::Look { .. } => self.on(Happened::Looked(Ok(self.type_loads))),
                Step::Settle { .. } => {
                    self.desktops
                        .iter_mut()
                        .for_each(|(_, attempt)| *attempt = None);
                }
                Step::Restore { .. } => {
                    self.desktops = vec![("image", None), ("color", None)];
                    self.on(Happened::Restored(Ok(())));
                }
                Step::AskService => {
                    self.heard = self.ours();
                    self.status();
                }
                // The test decides when time passes.
                Step::Wait => {}
                Step::StartClock => self.clock = true,
                Step::StopClock => self.clock = false,
            }
        }

        fn time_is_up(&mut self) {
            assert!(self.clock, "nothing is waited for");
            self.on(Happened::TimeIsUp);
        }

        /// The picker closes and another one starts.
        fn reopen(&mut self) {
            self.switch = Switch::default();
            self.clock = false;
            self.status();
            self.carry_out(Step::Count);
        }
    }

    #[test]
    fn a_type_that_loads_is_confirmed_and_goes_back() {
        let mut world = World::new(true);
        world.on(Happened::EnablePressed);
        assert_eq!((world.switch.busy(), world.switch.refusal()), (0, None));
        assert!(world.ours() && !world.clock);
        assert_eq!(world.switch.icons(), Some(Icons::Shown));
        assert_eq!(world.switch.desktops().ours, 2);
        assert_eq!(world.desktops[0].1, None, "the attempt is closed");

        world.on(Happened::RestorePressed);
        assert_eq!(world.desktops, [("image", None), ("color", None)]);
        assert_eq!(world.switch.icons(), Some(Icons::Covered));
    }

    #[test]
    fn a_broken_type_goes_back_even_if_the_service_believes_in_it() {
        let mut world = World::new(false);
        world.on(Happened::EnablePressed);
        assert_eq!(world.switch.busy(), 1);
        // The service restarts and asks Plasma, which only knows the name.
        world.heard = true;
        world.status();
        world.on(Happened::LookAgain);
        assert_eq!(world.switch.busy(), 1, "the name is no proof");
        world.time_is_up();
        assert_eq!(world.switch.refusal(), Some(&Refusal::NotShown));
        assert_eq!(world.desktops[1], ("color", None));
        // The type cannot say that it left: the service was made to ask.
        assert_eq!(world.switch.icons(), Some(Icons::Covered));
    }

    #[test]
    fn an_attempt_left_open_is_finished_by_the_next_picker() {
        let mut broken = World::new(false);
        broken.on(Happened::EnablePressed);
        broken.reopen();
        assert_eq!(broken.switch.busy(), 1);
        broken.time_is_up();
        assert!(!broken.ours());

        let mut slow = World::new(false);
        slow.on(Happened::EnablePressed);
        slow.type_loads = true;
        slow.reopen();
        assert_eq!((slow.switch.busy(), slow.switch.refusal()), (0, None));
        assert!(slow.ours());
        slow.reopen();
        assert_eq!(slow.switch.busy(), 0, "a confirmed one is not open");
    }

    #[test]
    fn without_the_service_an_open_attempt_waits_for_it() {
        let mut world = World::new(false);
        world.on(Happened::EnablePressed);
        world.service = false;
        world.status();
        assert!(!world.clock, "nobody could confirm it");
        assert_eq!(world.switch.busy(), 3);
        world.service = true;
        world.status();
        assert_eq!(world.switch.busy(), 1);
        world.time_is_up();
        assert!(!world.ours());
    }

    #[test]
    fn without_the_service_the_way_back_stays_open() {
        for reopened in [false, true] {
            let mut world = World::new(true);
            world.service = false;
            world.status();
            world.on(Happened::EnablePressed);
            if reopened {
                world.reopen();
            }
            assert_eq!(world.switch.busy(), 3);
            world.on(Happened::EnablePressed);
            assert_eq!(world.switch.busy(), 3, "it is switched on already");

            world.on(Happened::RestorePressed);
            assert_eq!(world.desktops, [("image", None), ("color", None)]);
            assert_eq!((world.switch.busy(), world.switch.refusal()), (0, None));
            // What the open attempt still waited for comes too late.
            world.on(Happened::LookAgain);
            world.service = true;
            world.status();
            assert_eq!(world.switch.busy(), 0);
            assert!(!world.clock && !world.ours());
        }
    }

    #[test]
    fn a_type_the_service_does_not_order_goes_back() {
        let mut world = World::new(true);
        world.desktops.fill(("ours", Some("left".into())));
        // It answers, but the windows never come into order.
        world.switch.on(
            Happened::Counted(Ok(Desktops {
                total: 2,
                ours: 2,
                attempt: Some("left".into()),
            })),
            String::new,
        );
        let steps = world.switch.on(Happened::Looked(Ok(true)), String::new);
        assert_eq!(steps, [Step::AskService]);
        world.on(Happened::TimeIsUp);
        assert_eq!(world.switch.refusal(), Some(&Refusal::NotOrdered));
    }

    #[test]
    fn a_refusal_ends_the_attempt_and_a_press_meanwhile_does_nothing() {
        let mut switch = Switch::default();
        let steps = switch.on(Happened::EnablePressed, || "1".into());
        assert_eq!(
            steps,
            [Step::Enable {
                attempt: "1".into()
            }]
        );
        for press in [Happened::EnablePressed, Happened::RestorePressed] {
            assert_eq!(switch.on(press, || "2".into()), []);
        }
        let missing = Happened::Enabled(Err(Refusal::NotInstalled));
        assert_eq!(switch.on(missing, String::new), [Step::Count]);
        assert_eq!(switch.refusal(), Some(&Refusal::NotInstalled));

        switch.on(Happened::RestorePressed, String::new);
        assert_eq!(switch.refusal(), None, "a new try starts clean");
        let hung = Refusal::NoAnswer("late".into());
        switch.on(Happened::Restored(Err(hung)), String::new);
        assert_eq!(switch.refusal(), Some(&Refusal::NotRestored("late".into())));
    }

    #[test]
    fn the_id_is_that_of_the_shipped_type() {
        let metadata: serde_json::Value =
            serde_json::from_str(include_str!("../data/plasma/metadata.json"))
                .expect("the type's metadata");
        assert_eq!(metadata["KPlugin"]["Id"], WALLPAPER_TYPE);
    }
}
