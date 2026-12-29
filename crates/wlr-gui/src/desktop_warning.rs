//! The desktop profile of a monitor (`outputs[].desktop`, decision
//! `platform/desktop-stacking-profile-event`)
//! turned into what the picker shows: one notice per warning code and a quiet
//! line naming the desktop manager.
//!
//! The profile says where the background stands relative to the window of the
//! program that draws desktop icons (nemo-desktop, xfdesktop, caja on X11,
//! Plasma under KWin) and what that costs. On other Wayland compositors it
//! appears once the background of another program could not be kept below the
//! wallpaper. While it is absent nothing is shown. The texts live in
//! `ui/desktop_warning.slint`; here only the codes are chosen, so the
//! choice is tested without a display.

use wlr_control::protocol::{
    DesktopManager, DesktopStacking, OutputStatus, StackingRule, StackingWarning, Stage,
};

/// One notice on a monitor: what the user sees, by warning code.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Notice {
    /// `desktop-icons-hidden`: the wallpaper covers the icons of an opaque
    /// desktop manager (xfdesktop, caja).
    IconsHidden,
    /// `unknown-desktop-manager`: the wallpaper covers a desktop window of a
    /// program the engine does not know.
    UnknownManager,
    /// `stacking-not-held` with `above-backgrounds`: the background of a desktop
    /// shell or another program hides the wallpaper (Wayland).
    Covered,
    /// `stacking-not-held` elsewhere: the window order breaks the rule and the restack
    /// budget is spent (the engine stopped trying for a while). A short
    /// `held: false` while a restack is still running is not a notice.
    NotHeld,
}

impl Notice {
    /// The Slint code (`DesktopInfo.notices` in `ui/desktop_warning.slint`).
    pub fn code(&self) -> i32 {
        match self {
            Self::IconsHidden => 0,
            Self::UnknownManager => 1,
            Self::NotHeld => 2,
            Self::Covered => 3,
        }
    }

    fn of(warning: &StackingWarning, rule: &StackingRule) -> Self {
        match warning {
            StackingWarning::DesktopIconsHidden => Self::IconsHidden,
            StackingWarning::UnknownDesktopManager => Self::UnknownManager,
            StackingWarning::StackingNotHeld if *rule == StackingRule::AboveBackgrounds => {
                Self::Covered
            }
            StackingWarning::StackingNotHeld => Self::NotHeld,
        }
    }
}

/// What the picker shows of a monitor's desktop profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopView {
    /// The desktop manager; `None` without one on the output.
    pub manager: Option<DesktopManager>,
    /// Where the background stands.
    pub rule: StackingRule,
    /// One notice per distinct warning, in the manager's order (most
    /// important first).
    pub notices: Vec<Notice>,
    /// The profile as the manager's codes, for "Details".
    pub codes: String,
}

impl DesktopView {
    /// The view of an output's profile. Nothing while the output is
    /// `stopped`, `failed` or `recovery-required`, even if a stale profile is
    /// still there: no display process stands on the desktop then (the
    /// manager drops the field itself; this is a safeguard, see decision
    /// `gui/x11-desktop-warnings`).
    pub fn of_output(status: Option<&OutputStatus>) -> Option<Self> {
        let status = status.filter(|s| {
            !matches!(
                s.stage,
                Stage::Stopped | Stage::Failed | Stage::RecoveryRequired
            )
        })?;
        Self::of(status.desktop.as_ref())
    }

    /// The view of a profile; `None` (no notice, no line) without one.
    pub fn of(desktop: Option<&DesktopStacking>) -> Option<Self> {
        let desktop = desktop?;
        let mut notices: Vec<Notice> = Vec::with_capacity(desktop.warnings.len());
        for notice in desktop
            .warnings
            .iter()
            .map(|warning| Notice::of(warning, &desktop.rule))
        {
            if !notices.contains(&notice) {
                notices.push(notice);
            }
        }
        Some(Self {
            manager: desktop.manager.clone(),
            rule: desktop.rule.clone(),
            notices,
            codes: codes(desktop),
        })
    }

    /// Slint code of the manager: -1 none, 0 nemo-desktop, 1 xfdesktop,
    /// 2 caja, 3 unknown program, 4 Plasma.
    pub fn manager_code(&self) -> i32 {
        match &self.manager {
            None => -1,
            Some(DesktopManager::NemoDesktop) => 0,
            Some(DesktopManager::Xfdesktop) => 1,
            Some(DesktopManager::Caja) => 2,
            Some(DesktopManager::Unknown) => 3,
            Some(DesktopManager::Plasma) => 4,
        }
    }

    /// Slint code of the rule: 0 below the manager, 1 above it, 2 bottom of
    /// the stack, 3 above the backgrounds of other programs.
    pub fn rule_code(&self) -> i32 {
        match &self.rule {
            StackingRule::BelowManager => 0,
            StackingRule::AboveManager => 1,
            StackingRule::Bottom => 2,
            StackingRule::AboveBackgrounds => 3,
        }
    }
}

/// `manager=xfdesktop rule=above-manager held=true warnings=desktop-icons-hidden`.
fn codes(desktop: &DesktopStacking) -> String {
    let manager = desktop
        .manager
        .as_ref()
        .map_or("none", DesktopManager::code);
    let warnings: Vec<&str> = desktop.warnings.iter().map(StackingWarning::code).collect();
    format!(
        "manager={manager} rule={} held={} warnings={}",
        desktop.rule.code(),
        desktop.held,
        if warnings.is_empty() {
            "none".to_owned()
        } else {
            warnings.join(",")
        }
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The profile as the manager sends it.
    fn wire(desktop: serde_json::Value) -> Option<DesktopStacking> {
        let mut output = serde_json::to_value(OutputStatus::default()).expect("json");
        output["desktop"] = desktop;
        serde_json::from_value::<OutputStatus>(output)
            .expect("decodes")
            .desktop
    }

    #[test]
    fn no_profile_no_notice() {
        // Wayland, or not reported yet: the key is absent.
        let output: OutputStatus =
            serde_json::from_value(serde_json::to_value(OutputStatus::default()).expect("json"))
                .expect("decodes");
        assert_eq!(output.desktop, None);
        assert_eq!(DesktopView::of(output.desktop.as_ref()), None);
    }

    #[test]
    fn icons_hidden_behind_xfdesktop() {
        let desktop = wire(
            json!({"manager":"xfdesktop","rule":"above-manager","held":true,
            "warnings":["desktop-icons-hidden"]}),
        );
        let view = DesktopView::of(desktop.as_ref()).expect("profile");
        assert_eq!(view.notices, [Notice::IconsHidden]);
        assert_eq!(view.manager_code(), 1);
        assert_eq!(view.rule_code(), 1);
        assert_eq!(
            view.codes,
            "manager=xfdesktop rule=above-manager held=true warnings=desktop-icons-hidden"
        );
    }

    #[test]
    fn plasma_with_and_without_our_wallpaper_type() {
        let opaque = wire(
            json!({"manager":"plasma","rule":"above-manager","held":true,
            "warnings":["desktop-icons-hidden"]}),
        );
        let view = DesktopView::of(opaque.as_ref()).expect("profile");
        assert_eq!(view.notices, [Notice::IconsHidden]);
        assert_eq!((view.manager_code(), view.rule_code()), (4, 1));
        let through =
            wire(json!({"manager":"plasma","rule":"below-manager","held":true,"warnings":[]}));
        let view = DesktopView::of(through.as_ref()).expect("profile");
        assert!(view.notices.is_empty());
        assert_eq!((view.manager_code(), view.rule_code()), (4, 0));
    }

    #[test]
    fn unknown_desktop_manager() {
        let desktop = wire(
            json!({"manager":"unknown","rule":"above-manager","held":true,
            "warnings":["unknown-desktop-manager"]}),
        );
        let view = DesktopView::of(desktop.as_ref()).expect("profile");
        assert_eq!(view.notices, [Notice::UnknownManager]);
        assert_eq!(view.manager_code(), 3);
    }

    #[test]
    fn stacking_not_held_after_the_main_warning() {
        let desktop = wire(json!({"manager":"caja","rule":"above-manager","held":false,
            "warnings":["desktop-icons-hidden","stacking-not-held"]}));
        let view = DesktopView::of(desktop.as_ref()).expect("profile");
        assert_eq!(view.notices, [Notice::IconsHidden, Notice::NotHeld]);
        assert_eq!(view.manager_code(), 2);
        // Without a manager window: only the stacking.
        let desktop = wire(json!({"manager":null,"rule":"bottom","held":false,
            "warnings":["stacking-not-held"]}));
        let view = DesktopView::of(desktop.as_ref()).expect("profile");
        assert_eq!(view.notices, [Notice::NotHeld]);
        assert_eq!(view.manager_code(), -1);
        assert_eq!(view.rule_code(), 2);
        assert_eq!(
            view.codes,
            "manager=none rule=bottom held=false warnings=stacking-not-held"
        );
    }

    /// A Wayland shell whose own background keeps coming back over the wallpaper.
    #[test]
    fn a_background_that_keeps_covering_the_wallpaper_is_a_notice() {
        let desktop = wire(
            json!({"manager":null,"rule":"above-backgrounds","held":false,
            "warnings":["stacking-not-held"]}),
        );
        let view = DesktopView::of(desktop.as_ref()).expect("profile");
        assert_eq!(view.notices, [Notice::Covered]);
        assert_eq!((view.manager_code(), view.rule_code()), (-1, 3));
    }

    #[test]
    fn nemo_below_its_icons_has_no_notice() {
        let desktop = wire(
            json!({"manager":"nemo-desktop","rule":"below-manager","held":true,
            "warnings":[]}),
        );
        let view = DesktopView::of(desktop.as_ref()).expect("profile");
        assert!(view.notices.is_empty(), "{view:?}");
        assert_eq!(view.manager_code(), 0);
        assert_eq!(view.rule_code(), 0);
        assert!(view.codes.ends_with("warnings=none"), "{}", view.codes);
    }

    /// `held: false` without `stacking-not-held` is a restack still within
    /// its budget: no notice (the warning comes only once the budget is spent).
    #[test]
    fn held_false_without_the_warning_is_no_notice() {
        let desktop = wire(json!({"manager":"nemo-desktop","rule":"below-manager",
            "held":false,"warnings":[]}));
        let view = DesktopView::of(desktop.as_ref()).expect("profile");
        assert!(view.notices.is_empty(), "{view:?}");
    }

    /// session.md no longer advises a transparent desktop background; the
    /// window's texts must not either.
    #[test]
    fn no_advice_about_a_transparent_background() {
        let ui = include_str!("../ui/desktop_warning.slint").to_lowercase();
        assert!(!ui.contains("transparent"), "desktop_warning.slint");
        let po = include_str!("../translations/ru/LC_MESSAGES/wlr-gui.po");
        let block = po
            .split("# --- x11-warning")
            .nth(1)
            .and_then(|rest| rest.split("\n# --- ").next())
            .expect("x11-warning block");
        // "непрозрачный" (opaque) explains the stacking; "прозрачный" alone
        // would be the removed advice.
        assert!(
            block
                .match_indices("прозрачн")
                .all(|(at, _)| block[..at].ends_with("не")),
            "{block}"
        );
    }

    #[test]
    fn hidden_while_stopped_failed_or_recovery_required() {
        let mut output = OutputStatus {
            desktop: wire(
                json!({"manager":"xfdesktop","rule":"above-manager","held":true,
                "warnings":["desktop-icons-hidden"]}),
            ),
            ..OutputStatus::default()
        };
        // A stale profile on a stage without a display process stays hidden.
        for stage in [Stage::Stopped, Stage::Failed, Stage::RecoveryRequired] {
            output.stage = stage;
            assert_eq!(DesktopView::of_output(Some(&output)), None, "{stage:?}");
        }
        for stage in [Stage::Activating, Stage::Active, Stage::Retiring] {
            output.stage = stage;
            let view = DesktopView::of_output(Some(&output)).expect("shown");
            assert_eq!(view.notices, [Notice::IconsHidden], "{stage:?}");
        }
        assert_eq!(DesktopView::of_output(None), None);
    }

    #[test]
    fn slint_codes_are_distinct() {
        let codes = [Notice::IconsHidden, Notice::UnknownManager, Notice::NotHeld]
            .map(|notice| notice.code());
        assert_eq!(codes, [0, 1, 2]);
    }
}
