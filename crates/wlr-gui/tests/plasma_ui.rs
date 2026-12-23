//! The "Desktop icons in KDE Plasma" card (decision `gui/plasma-icons-switch`).

const SETTINGS: &str = include_str!("../ui/settings.slint");
const PLASMA: &str = include_str!("../ui/plasma.slint");
const CONTROLLER: &str = include_str!("../src/bin/wallarium-picker/plasma_ui.rs");

#[test]
fn the_card_is_there_only_in_plasma() {
    assert!(SETTINGS.contains("if PlasmaBackend.available: Card {"));
    assert_eq!(SETTINGS.matches("PlasmaSection { }").count(), 1);
}

#[test]
fn plasma_is_changed_only_by_the_two_buttons() {
    for call in ["PlasmaBackend.enable();", "PlasmaBackend.restore();"] {
        assert_eq!(PLASMA.matches(call).count(), 1, "{call}");
        assert!(
            PLASMA.contains(&format!("clicked => {{ {call} }}")),
            "{call}"
        );
    }
    // The only other change is taking an unconfirmed switch back.
    assert_eq!(CONTROLLER.matches("plasma::enable(").count(), 1);
    assert_eq!(CONTROLLER.matches("plasma::restore(").count(), 2);
}

#[test]
fn every_refusal_has_its_text() {
    for code in 1..=5 {
        assert!(
            PLASMA.contains(&format!("if code == {code} {{ return @tr(")),
            "{code}"
        );
    }
}
