//! The display process of the checked monitors, in words (decision
//! `gui/protocol-2-monitors-page`).
//!
//! Which monitors share a process is the wallpaper service's choice (decision
//! `shared/auto-topology`); the window only reads `status.outputs[].process`
//! and says it: «Drawn together: …» or «Drawn separately: <why>». The word
//! «group» is never used. The texts of the reasons live in one table
//! ([`reason_text`]).

use wlr_control::protocol::{ProcessKind, SeparateReason, Status};

use crate::tr;

/// Why a monitor runs in a process of its own, in words.
pub fn reason_text(reason: &SeparateReason) -> String {
    match reason {
        SeparateReason::Disabled => tr!("turned off in Settings"),
        SeparateReason::Alone => tr!("no other monitor shows these wallpapers"),
        SeparateReason::RecipeDiffers => tr!("the settings differ from the other monitors"),
        SeparateReason::Pointer => tr!("the wallpaper follows the mouse"),
        SeparateReason::UnsupportedKind => {
            tr!("wallpapers of this type are always drawn separately")
        }
        SeparateReason::RefusedAfterPrepare | SeparateReason::SharedProcessFailed => {
            tr!("these wallpapers did not start when drawn together")
        }
        SeparateReason::NoDelegation => tr!("this installation cannot draw wallpapers together"),
    }
    .to_owned()
}

/// One line about the processes of `outputs` (the checked monitors) for the
/// monitor panel; empty when none of them has a process (disconnected,
/// stopped, no wallpaper).
///
/// - monitors sharing one process: «Drawn together: A, B»;
/// - one or more separate monitors: «Drawn separately: <why>[, <why>]»;
/// - a mix: the parts joined with « · ».
pub fn line(status: Option<&Status>, outputs: &[String]) -> String {
    let Some(status) = status else {
        return String::new();
    };
    // Processes in the order their first checked monitor comes.
    let mut parts: Vec<(
        Option<&wlr_control::protocol::ProcessId>,
        Vec<String>,
        Option<String>,
    )> = Vec::new();
    for name in outputs {
        let Some(process) = status
            .outputs
            .iter()
            .find(|o| &o.name == name)
            .and_then(|o| o.process.as_ref())
        else {
            continue;
        };
        match process.kind {
            ProcessKind::Shared => {
                match parts.iter_mut().find(|(id, _, _)| *id == Some(&process.id)) {
                    Some((_, members, _)) => {
                        if !members.contains(name) {
                            members.push(name.clone());
                            members.sort();
                        }
                    }
                    None => {
                        let mut members = vec![name.clone()];
                        // The peers that are not checked belong to it too.
                        members.extend(process.peers.iter().cloned());
                        members.sort();
                        members.dedup();
                        parts.push((Some(&process.id), members, None));
                    }
                }
            }
            ProcessKind::Separate => {
                let why = process.reason.as_ref().map(reason_text);
                parts.push((None, vec![name.clone()], why));
            }
        }
    }
    let shared: Vec<String> = parts
        .iter()
        .filter(|(id, _, _)| id.is_some())
        .map(|(_, members, _)| tr!("Drawn together: {}", members.join(", ")))
        .collect();
    let mut reasons: Vec<String> = Vec::new();
    for (_, _, why) in parts.iter().filter(|(id, _, _)| id.is_none()) {
        let why = why
            .clone()
            .unwrap_or_else(|| tr!("the wallpaper service chose so").to_owned());
        if !reasons.contains(&why) {
            reasons.push(why);
        }
    }
    let separate = (!reasons.is_empty()).then(|| tr!("Drawn separately: {}", reasons.join(", ")));
    shared
        .into_iter()
        .chain(separate)
        .collect::<Vec<_>>()
        .join(" · ")
}

/// Whether a property preview on `outputs` shows on other monitors too:
/// one of them runs in a Shared process.
pub fn preview_spreads(status: Option<&Status>, outputs: &[String]) -> bool {
    status.is_some_and(|status| {
        status.outputs.iter().any(|o| {
            outputs.contains(&o.name)
                && o.process
                    .as_ref()
                    .is_some_and(|p| p.kind == ProcessKind::Shared && !p.peers.is_empty())
        })
    })
}

/// How the wallpaper is drawn, for the monitor's list row: «drawn together»,
/// «drawn separately», empty without a process.
pub fn short(output: &wlr_control::protocol::OutputStatus) -> String {
    match output.process.as_ref().map(|p| p.kind) {
        Some(ProcessKind::Shared) => tr!("drawn together").to_owned(),
        Some(ProcessKind::Separate) => tr!("drawn separately").to_owned(),
        None => String::new(),
    }
}

/// The `manager` section of `set-settings` for «Draw identical wallpapers once
/// for all monitors»: the current settings with only `shared_processes`
/// changed (absent means on, so only «off» is written).
pub fn with_shared_processes(
    current: &wlr_control::protocol::ManagerSettings,
    on: bool,
) -> wlr_control::protocol::ManagerSettings {
    wlr_control::protocol::ManagerSettings {
        shared_processes: (!on).then_some(false),
        ..current.clone()
    }
}

#[cfg(test)]
mod tests {
    use wlr_control::protocol::{OutputStatus, ProcessId, ProcessStatus};

    use super::*;

    fn shared(name: &str, id: &str, peers: &[&str]) -> OutputStatus {
        OutputStatus {
            name: name.into(),
            connected: true,
            process: Some(ProcessStatus {
                kind: ProcessKind::Shared,
                id: ProcessId(id.into()),
                peers: peers.iter().map(|p| (*p).to_owned()).collect(),
                reason: None,
                restart: None,
            }),
            ..OutputStatus::default()
        }
    }

    fn separate(name: &str, reason: SeparateReason) -> OutputStatus {
        OutputStatus {
            name: name.into(),
            connected: true,
            process: Some(ProcessStatus {
                kind: ProcessKind::Separate,
                id: ProcessId(format!("output:{name}")),
                peers: Vec::new(),
                reason: Some(reason),
                restart: None,
            }),
            ..OutputStatus::default()
        }
    }

    fn status(outputs: Vec<OutputStatus>) -> Status {
        Status {
            outputs,
            ..crate::test_support::empty_status()
        }
    }

    fn names(outputs: &[&str]) -> Vec<String> {
        outputs.iter().map(|o| (*o).to_owned()).collect()
    }

    /// Every reason has its own words, none of them speaks of groups.
    #[test]
    fn the_process_line_says_shared_or_separate_with_each_reason() {
        let st = status(vec![
            shared("HDMI-A-1", "shared:7", &["DP-1"]),
            shared("DP-1", "shared:7", &["HDMI-A-1"]),
        ]);
        assert_eq!(
            line(Some(&st), &names(&["HDMI-A-1"])),
            "Drawn together: DP-1, HDMI-A-1"
        );
        assert_eq!(
            line(Some(&st), &names(&["HDMI-A-1", "DP-1"])),
            "Drawn together: DP-1, HDMI-A-1",
            "one line for both"
        );
        let reasons = [
            (SeparateReason::Disabled, "turned off in Settings"),
            (
                SeparateReason::Alone,
                "no other monitor shows these wallpapers",
            ),
            (
                SeparateReason::RecipeDiffers,
                "the settings differ from the other monitors",
            ),
            (SeparateReason::Pointer, "the wallpaper follows the mouse"),
            (
                SeparateReason::UnsupportedKind,
                "wallpapers of this type are always drawn separately",
            ),
            (
                SeparateReason::RefusedAfterPrepare,
                "these wallpapers did not start when drawn together",
            ),
            (
                SeparateReason::SharedProcessFailed,
                "these wallpapers did not start when drawn together",
            ),
            (
                SeparateReason::NoDelegation,
                "this installation cannot draw wallpapers together",
            ),
        ];
        for (reason, text) in reasons {
            let st = status(vec![separate("eDP-1", reason.clone())]);
            let said = line(Some(&st), &names(&["eDP-1"]));
            assert_eq!(said, format!("Drawn separately: {text}"), "{reason:?}");
            assert!(!said.to_lowercase().contains("group"), "{said}");
        }
        // The Russian words have no «группа» either.
        let po = include_str!("../translations/ru/LC_MESSAGES/wlr-gui.po");
        let block = po
            .split("# --- protocol-2-monitors-page ---")
            .nth(1)
            .expect("the block");
        assert!(!block.to_lowercase().contains("групп"));
    }

    #[test]
    fn several_checked_monitors_get_one_summary_line() {
        let st = status(vec![
            shared("HDMI-A-1", "shared:1", &["DP-1"]),
            shared("DP-1", "shared:1", &["HDMI-A-1"]),
            separate("eDP-1", SeparateReason::RecipeDiffers),
            separate("DP-3", SeparateReason::RecipeDiffers),
            OutputStatus {
                name: "DP-2".into(),
                ..OutputStatus::default()
            },
        ]);
        assert_eq!(
            line(Some(&st), &names(&["eDP-1", "DP-3"])),
            "Drawn separately: the settings differ from the other monitors"
        );
        assert_eq!(
            line(Some(&st), &names(&["HDMI-A-1", "eDP-1", "DP-2"])),
            "Drawn together: DP-1, HDMI-A-1 · Drawn separately: the settings differ from the other monitors"
        );
        assert_eq!(
            line(Some(&st), &names(&["DP-2"])),
            "",
            "no process: no line"
        );
        assert!(preview_spreads(Some(&st), &names(&["DP-1"])));
        assert!(!preview_spreads(Some(&st), &names(&["eDP-1"])));
    }

    /// The switch on the settings page is one `set-settings` with the other
    /// settings as they are.
    #[test]
    fn the_shared_processes_switch_is_a_set_settings() {
        use wlr_control::protocol::{ManagerPower, ManagerSettings, Request};
        let current = ManagerSettings {
            power: Some(ManagerPower::default()),
            shared_processes: None,
            pointer: None,
            audio: None,
            recent: None,
        };
        let off = Request::SetSettings {
            manager: with_shared_processes(&current, false),
        };
        let wire = serde_json::to_value(&off).expect("serializes");
        assert_eq!(wire["type"], "set-settings");
        assert_eq!(wire["manager"]["shared_processes"], false);
        assert!(wire["manager"].get("power").is_some(), "power kept");
        let on = with_shared_processes(&with_shared_processes(&current, false), true);
        assert_eq!(on.shared_processes, None, "on is the default, not written");
        assert!(on.shared_processes_or_default());
    }
}
