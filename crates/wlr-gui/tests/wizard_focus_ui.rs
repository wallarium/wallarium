//! The setup wizard keeps the keyboard focus (decision `gui/wizard-focus-trap`):
//! Tab and Shift+Tab cycle over its own controls, it opens with the focus on a
//! meaningful control, and the button that opened it gets the focus back.
//!
//! Slint 1.19 has no way to drive the focus without a window here (no software
//! renderer in the build), so these tests hold the structure the trap relies
//! on; the stop each edge sends the focus to is `wlr_gui::onboarding::wrap_focus`.

use std::path::Path;

fn read(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The text of `component NAME` up to the next top-level component.
fn component<'a>(source: &'a str, name: &str) -> &'a str {
    let start = source
        .find(&format!("component {name} "))
        .unwrap_or_else(|| panic!("component {name}"));
    let rest = &source[start..];
    let end = rest[1..]
        .find("\ncomponent ")
        .into_iter()
        .chain(rest[1..].find("\nexport component "))
        .min()
        .map_or(rest.len(), |i| i + 1);
    &rest[..end]
}

#[test]
fn wizard_focus_cycles_between_two_edges() {
    let onboarding = read("ui/onboarding.slint");
    let wizard = component(&onboarding, "SetupWizard");
    // One invisible stop before the first control, one after the last; each
    // asks the Rust side where to wrap to.
    let head = wizard.find("Onboarding.wrap-focus(0)").expect("head edge");
    let close = wizard.find("@tr(\"Skip setup\")").expect("close button");
    let next = wizard.find("@tr(\"Next\")").expect("next button");
    let tail = wizard.rfind("Onboarding.wrap-focus(1)").expect("tail edge");
    assert!(head < close, "the head edge comes before the first control");
    assert!(next < tail, "the tail edge comes after the last control");
    // The Esc scope is not a Tab stop of its own any more.
    assert!(wizard.contains("focus-on-tab-navigation: false"));
    assert!(!wizard.contains("wizard-keys.focus()"));
}

#[test]
fn wizard_focus_guard_is_the_first_stop_of_the_window() {
    // Tab with nothing focused starts at the window's first element: the
    // guard sends it back into the wizard.
    let app = read("ui/app.slint");
    let window = component(&app, "AppWindow");
    let guard = window
        .find("WizardFocusGuard")
        .expect("guard in the window");
    let layout = window.find("HorizontalLayout").expect("page layout");
    assert!(guard < layout, "the guard comes before the pages");
    let onboarding = read("ui/onboarding.slint");
    let guard = component(&onboarding, "WizardFocusGuard");
    assert!(guard.contains("enabled: Onboarding.open"));
}

#[test]
fn wizard_focus_opens_on_a_meaningful_stop() {
    let onboarding = read("ui/onboarding.slint");
    assert!(onboarding.contains("in-out property <int> first-focus"));
    let wizard = component(&onboarding, "SetupWizard");
    assert!(wizard.contains("init =>"));
    assert!(wizard.contains("Onboarding.first-focus"));
    assert!(component(&onboarding, "LibraryStep").contains("Onboarding.first-focus == 2"));
    assert!(component(&onboarding, "AssetsStep").contains("Onboarding.first-focus == 3"));
}

#[test]
fn wizard_focus_returns_to_the_opener() {
    // Every button that opens the wizard is a WizardButton, which takes the
    // focus back when the wizard closes.
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    for entry in std::fs::read_dir(&dir).expect("ui dir") {
        let path = entry.expect("entry").path();
        if path.extension().is_none_or(|e| e != "slint") {
            continue;
        }
        let name = path
            .file_name()
            .expect("name")
            .to_string_lossy()
            .into_owned();
        if name == "onboarding.slint" {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read slint");
        assert!(
            !text.contains("Onboarding.restart("),
            "{name}: opens the wizard without WizardButton"
        );
    }
    let onboarding = read("ui/onboarding.slint");
    let opener = component(&onboarding, "WizardButton");
    assert!(opener.contains("Onboarding.restart("));
    assert!(opener.contains("changed wizard-open"));
    // `.focus()` reaches the focus target inside the buttons and the field.
    let widgets = read("ui/widgets.slint");
    for name in ["Button", "IconButton", "TextField"] {
        assert!(
            component(&widgets, name).contains("forward-focus:"),
            "{name} forwards the focus"
        );
    }
}

#[test]
fn wizard_focus_dialog_role_for_screen_readers() {
    // Slint 1.19 has no dialog role: a labelled group is the closest.
    let onboarding = read("ui/onboarding.slint");
    let wizard = component(&onboarding, "SetupWizard");
    assert!(wizard.contains("accessible-role: groupbox"));
    assert!(wizard.contains("accessible-label: @tr(\"Set up Wallarium\")"));
}
