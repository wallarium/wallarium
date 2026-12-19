//! Texts of the window under the control protocol (decision
//! `gui/protocol-2-monitors-page`).

use std::path::Path;

fn read(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The frame rate is one slider and «In step with the monitor»: the old
/// three-way «Limit / Divisor / Match monitor» is gone.
#[test]
fn the_frame_rate_has_no_match_monitor_mode() {
    let monitors = read("ui/monitors.slint");
    for gone in [
        "@tr(\"Match monitor\")",
        "@tr(\"Limit\"), @tr(\"Divisor\")",
        "divisor-options",
    ] {
        assert!(!monitors.contains(gone), "{gone} is still on the page");
    }
    assert!(monitors.contains("@tr(\"In step with the monitor\")"));
    let po = read("translations/ru/LC_MESSAGES/wlr-gui.po");
    assert!(po.contains("msgstr \"В такт монитору\""));
    assert!(po.contains("msgstr \"как у монитора\""));
    assert!(po.contains("msgstr \"Кадры идут неравномерно — возможны рывки\""));
}

#[test]
fn measured_fps_appears_on_the_monitor_map() {
    let monitors = read("ui/monitors.slint");
    assert!(!monitors.contains("FramesLine"));
    assert!(!monitors.contains("frames-line"));
    assert!(
        !Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("ui/frames.slint")
            .exists()
    );
    let map = monitors
        .split_once("map := MonitorMap {")
        .expect("the monitors page map")
        .1
        .split_once("chosen(")
        .expect("the map properties")
        .0;
    assert!(map.contains("show-fps: true"));
    let details = read("ui/details.slint");
    assert!(details.contains("m.fps-short"));
    assert!(details.contains("m.fps-below"));
    let po = read("translations/ru/LC_MESSAGES/wlr-gui.po");
    assert!(po.contains("msgid \"{} of {} fps\"\nmsgstr \"{} из {} к/с\""));
}

/// A `conflict` after the window's own earlier change (not yet in status)
/// is no change «elsewhere»: the text is neutral.
#[test]
fn the_conflict_text_does_not_blame_another_place() {
    let errors = read("ui/errors.slint");
    let key = format!("key == {} ", wlr_gui::errors::ErrorKey::Conflict.index());
    let line = errors
        .lines()
        .find(|line| line.contains(&key))
        .expect("the conflict text");
    assert!(!line.contains("elsewhere"), "{line}");
    assert!(
        line.contains("The monitor settings changed meanwhile"),
        "{line}"
    );
    let russian = wlr_gui::i18n::translate_in(
        wlr_gui::i18n::Language::Russian,
        "The monitor settings changed meanwhile; your change was not saved.",
    );
    assert_eq!(
        russian,
        "Настройки монитора успели измениться — ваше изменение не сохранено."
    );
    assert!(!russian.contains("в другом месте"));
}

/// A disconnected monitor: no tile on the map, «Not connected» in the list,
/// a box to check it and «Forget» on its row.
#[test]
fn a_disconnected_monitor_is_listed_not_drawn() {
    let details = read("ui/details.slint");
    assert!(
        details.contains("visible: m.connected;"),
        "the map hides it"
    );
    let theme = read("ui/theme.slint");
    assert!(theme.contains("if !connected { return @tr(\"Not connected\"); }"));
    let monitors = read("ui/monitors.slint");
    assert!(monitors.contains("@tr(\"Last wallpaper: {}\", m.wallpaper-title)"));
    let (_, forget_slot) = monitors
        .split_once("forget-slot := Rectangle {")
        .expect("the list row's Forget slot");
    let (forget_slot, _) = forget_slot
        .split_once("\n            }")
        .expect("end of Forget slot");
    assert!(forget_slot.contains("property <bool> shown: !m.connected;"));
    assert!(forget_slot.contains("enabled: root.online && forget-slot.shown;"));
    assert!(monitors.contains("Backend.forget-monitor(mon.name)"));
    assert!(monitors.contains("toggled => { Backend.toggle-monitor(mon.name); }"));
}

#[test]
fn monitor_check_keeps_both_marks_mounted_for_the_fade() {
    let checked = read("ui/checked.slint");
    for marker in ["check-mark := Icon {", "mixed-mark := Rectangle {"] {
        let (declaration, body) = checked.split_once(marker).expect("mounted check mark");
        assert!(
            declaration.ends_with("\n    "),
            "{marker} must be unconditional"
        );
        let (mark, _) = body.split_once("\n    }").expect("end of check mark");
        assert!(mark.contains("animate opacity"), "{marker} must fade");
        assert!(mark.contains("transform-scale:"), "{marker} must scale");
    }
}

#[test]
fn the_monitor_tile_keeps_its_selection_bar_mounted() {
    let monitors = read("ui/monitors.slint");
    let (declaration, body) = monitors
        .split_once("selection-bar := Rectangle {")
        .expect("the selection bar");
    assert!(
        declaration.ends_with("\n    "),
        "the selection bar must be unconditional"
    );
    let (bar, _) = body.split_once("\n    }").expect("end of selection bar");
    assert!(bar.contains("opacity: m.selected ? 1 : 0;"));
    assert!(bar.contains("animate opacity"));
    assert!(
        monitors.contains("for mon in Backend.monitors: MonitorTile {"),
        "each mounted tile must receive updates from its own model row"
    );
    let details = read("ui/details.slint");
    assert_eq!(
        details
            .matches("for m[i] in root.monitors: Rectangle {")
            .count(),
        2
    );

    let picker = read("src/bin/wallarium-picker/app.rs");
    assert_eq!(picker.matches(".set_monitors(").count(), 1);
    assert!(picker.contains("view::sync_rows(&self.monitors, monitors);"));
}

#[test]
fn forget_confirmation_fades_while_releasing_input_on_close() {
    let monitors = read("ui/monitors.slint");
    let (declaration, dialog) = monitors
        .split_once("forget-dialog := Rectangle {")
        .expect("the mounted confirmation");
    assert!(
        declaration.ends_with("\n    "),
        "the confirmation must stay mounted through exit"
    );
    for required in [
        "animate progress { duration: Theme.normal;",
        "visible: self.progress > 0 || self.shown;",
        "TouchArea { enabled: forget-dialog.shown; }",
        "dialog-keys := FocusScope",
        "dialog-keys.focus()",
    ] {
        assert!(
            dialog.contains(required),
            "confirmation must contain {required}"
        );
    }
    assert_eq!(
        dialog.matches("opacity: forget-dialog.progress;").count(),
        2,
        "the backdrop and card must both follow the fade"
    );
}

#[test]
fn forget_dialog_status_uses_the_localized_progress_text() {
    let monitors = read("ui/monitors.slint");
    let (_, dialog) = monitors
        .split_once("forget-dialog := Rectangle {")
        .expect("the mounted confirmation");
    let (_, status) = dialog
        .split_once("forget-status := Rectangle {")
        .expect("the confirmation status slot");
    let (status, _) = status
        .split_once("text: @tr(\"Cancel\");")
        .expect("the buttons below the status slot");
    assert!(status.contains("@tr(\"Forgetting…\")"));
    let po = read("translations/ru/LC_MESSAGES/wlr-gui.po");
    assert!(po.contains("msgid \"Forgetting…\"\nmsgstr \"Забываю…\""));
}

/// The Performance card begins with the automatic power switch and also
/// shows the independent switch for drawing identical wallpapers together.
#[test]
fn the_performance_card_has_automatic_power_and_shared_process_switches() {
    let settings = read("ui/settings.slint");
    assert!(!settings.contains("@tr(\"Desktop\")"));
    assert!(
        settings.contains(
            "automatic-rules-editable: root.power-editable && Backend.desktop-policy == 1;"
        )
    );
    let performance = settings
        .split_once("title: @tr(\"Performance\");")
        .expect("the Performance card")
        .1
        .split_once("title: @tr(\"Wallpaper service\");")
        .expect("the card following Performance")
        .0;
    let (first_row, rules) = performance
        .split_once("GlobalPolicyRow {")
        .expect("the first automatic rule");
    assert!(
        first_row
            .split_once("Row {")
            .expect("the first row")
            .0
            .trim_end()
            .ends_with("automatic-power :=")
    );
    assert!(first_row.contains("label: @tr(\"Save power automatically\");"));
    assert!(first_row.contains("Backend.set-desktop-policy(v ? 1 : 0)"));
    let rule_labels: Vec<_> = rules
        .split("GlobalPolicyRow {")
        .map(|row| {
            let mut bindings = row.lines().map(str::trim).filter(|line| !line.is_empty());
            assert_eq!(
                bindings.next(),
                Some("enabled: root.automatic-rules-editable;")
            );
            bindings.next().expect("the rule label")
        })
        .collect();
    assert_eq!(
        rule_labels,
        [
            "label: @tr(\"Idle\");",
            "label: @tr(\"Screen locked\");",
            "label: @tr(\"On battery\");",
        ]
    );
    let minutes = rules
        .split_once("for seconds in Backend.idle-after-choices: Rectangle {")
        .expect("the idle minute choices")
        .1
        .split_once("GlobalPolicyRow {")
        .expect("the next rule")
        .0;
    assert!(minutes.contains("opacity: root.automatic-rules-editable ? 1 : 0.6;"));
    assert!(minutes.contains("accessible-enabled: root.automatic-rules-editable;"));
    assert_eq!(
        minutes
            .lines()
            .filter(|line| line.trim() == "enabled: root.automatic-rules-editable;")
            .count(),
        2,
        "both keyboard and pointer activation are gated"
    );
    let shared_process = performance
        .split_once("shared-process := Row {")
        .expect("the shared process switch")
        .1
        .split_once("mouse := Row {")
        .expect("the row following the shared process switch")
        .0;
    assert!(shared_process.contains("enabled: root.power-editable;"));
    assert!(shared_process.contains("Backend.shared-processes-changed(on)"));
    let po = read("translations/ru/LC_MESSAGES/wlr-gui.po");
    assert!(po.contains("msgstr \"Рисовать одинаковые обои один раз на все мониторы\""));
    assert!(
        po.contains("msgstr \"Меньше нагрузка, и мониторы показывают один и тот же кадр одновременно. При сбое обои гаснут сразу на всех этих мониторах. У веб-обоев курсор и наведение на одном мониторе видны и на другом мониторе того же размера.\"")
    );
    assert!(po.contains(
        "msgstr \"Каждый монитор рисует свою копию: нагрузка выше, зато сбой на одном мониторе не задевает остальные.\""
    ));
    assert!(po.contains(
        "msgstr \"Изменение видно и на других мониторах, где эти обои рисуются вместе\""
    ));
}

/// The switch is controlled: a click asks for the other value and never sets
/// `checked` itself, which would cut its binding to the status (the shared
/// processes and desktop policy switches would then show the click, not the
/// manager's value).
#[test]
fn the_switch_never_sets_its_own_value() {
    let widgets = read("ui/widgets.slint");
    let start = widgets.find("export component Toggle").expect("Toggle");
    let end = widgets[start..].find("\n}\n").expect("end") + start;
    let toggle = &widgets[start..end];
    assert!(toggle.contains("in property <bool> checked;"), "not in-out");
    assert!(!toggle.contains("root.checked ="), "never assigned");
    assert!(toggle.contains("root.toggled(!root.checked)"));
}

#[test]
fn the_wallpaper_mouse_switch_shows_the_effective_value() {
    let monitors = read("ui/monitors.slint");
    let panel = monitors
        .split_once("right-panel := Rectangle {")
        .expect("the monitor settings panel")
        .1
        .split_once("// Apply bar.")
        .expect("the Apply bar below the scroll content")
        .0;
    let (before_mouse, mouse_reveal) = panel
        .split_once("mouse-reveal := Reveal {")
        .expect("the animated per-wallpaper mouse section");
    let after_playback = before_mouse
        .split_once("title: @tr(\"When windows cover the wallpaper\");")
        .and_then(|(_, after_power)| after_power.split_once("FitCard {"))
        .and_then(|(_, after_fit)| after_fit.split_once("PlaybackRateCard {"))
        .expect("Window cover rules, placement, and playback rate precede the mouse section")
        .1;
    assert!(
        after_playback.split_whitespace().eq(["}", "}", "}"]),
        "the playback card, its Reveal, and the placement layout close before the mouse Reveal"
    );
    let (mouse_section, after_mouse) = mouse_reveal
        .split_once("\n                            }\n")
        .expect("the end of the mouse Reveal");
    assert!(mouse_section.contains("shown: Backend.pointer-available;"));
    assert!(
        after_mouse.split_whitespace().all(|token| token == "}"),
        "the mouse Reveal is last in the scroll content"
    );
    let (bindings, edit) = mouse_section
        .split_once("toggled(v) => {")
        .expect("the toggle edits the wallpaper when activated");
    assert!(bindings.contains("checked: Backend.pointer-enabled && Backend.edit-pointer;"));
    assert!(bindings.contains("mixed: Backend.pointer-enabled && Backend.mixed-pointer;"));
    assert!(bindings.contains("enabled: Backend.pointer-enabled;"));
    assert!(bindings.contains("label: pointer-label.text;"));
    assert!(edit.trim_start().starts_with("Backend.edit-pointer = v;"));
    assert_eq!(mouse_section.matches("Backend.edit-pointer =").count(), 1);
}

#[test]
fn the_notice_dock_overlay_stops_above_the_apply_bar() {
    let monitors = read("ui/monitors.slint");
    let overlay_properties = monitors
        .split_once("notice-overlay := Rectangle {")
        .expect("the dock overlay")
        .1
        .split_once("Rectangle {")
        .expect("the shield inside the overlay")
        .0;
    assert!(overlay_properties.contains("y: 0px;"));
    assert!(
        overlay_properties.contains("height: max(0px, parent.height - right-panel.apply-height);")
    );
    assert!(overlay_properties.contains("clip: true;"));
}

#[test]
fn apply_uses_the_settings_targets_reconfiguring_state() {
    let monitors = read("ui/monitors.slint");
    let (_, apply_button) = monitors
        .split_once("clicked => { Backend.settings-apply(); }")
        .expect("the Apply action")
        .0
        .rsplit_once("Button {")
        .expect("the Apply button");
    let apply_button = apply_button
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(apply_button.contains(
        r#"text: Backend.settings-busy ? @tr("Saving…") : Backend.settings-reconfiguring ? @tr("Waiting for restart…") : @tr("Apply");"#
    ));
    assert!(apply_button.contains(
        "enabled: root.online && Backend.settings-dirty && !Backend.settings-busy && !Backend.settings-reconfiguring;"
    ));
    assert!(
        apply_button
            .contains(r#"alt-text: Backend.settings-busy ? @tr("Apply") : @tr("Saving…");"#)
    );
    assert!(apply_button.contains(
        r#"second-alt-text: !Backend.settings-busy && Backend.settings-reconfiguring ? @tr("Apply") : @tr("Waiting for restart…");"#
    ));

    let widgets = read("ui/widgets.slint");
    let button = widgets
        .split_once("export component Button inherits Rectangle {")
        .expect("the Button component")
        .1
        .split_once("\n}\n")
        .expect("the end of the Button component")
        .0;
    let button = button.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(button.contains(
        r#"alternate-width: max(alt-text == "" ? 0px : alt-label.preferred-width, second-alt-text == "" ? 0px : second-alt-label.preferred-width);"#
    ));
    assert!(button.contains("max(layout.min-width, alternate-width + 2 * side-padding"));
    assert!(button.contains("text: root.alt-text;"));
    assert!(button.contains("text: root.second-alt-text;"));
}
