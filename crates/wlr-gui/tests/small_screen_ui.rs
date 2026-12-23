//! The window and its main buttons fit a small screen. There is no compositor
//! here, so these tests hold the structure that makes it so.

use std::path::Path;

fn read(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The text of the braces that open at `head`.
fn block<'a>(source: &'a str, head: &str) -> &'a str {
    let start = source.find(head).unwrap_or_else(|| panic!("{head}"));
    let rest = &source[start..];
    let mut depth = 0;
    for (at, c) in rest.char_indices() {
        match c {
            '{' => depth += 1,
            '}' if depth == 1 => return &rest[..=at],
            '}' => depth -= 1,
            _ => {}
        }
    }
    panic!("unclosed {head}");
}

fn length(source: &str, name: &str) -> u32 {
    let value = source
        .split_once(&format!("    {name}: "))
        .and_then(|(_, rest)| rest.split_once("px;"))
        .unwrap_or_else(|| panic!("{name}"))
        .0;
    value.parse().expect("a length in px")
}

#[test]
fn the_window_opens_within_the_bounds_of_the_compositor() {
    let app = read("ui/app.slint");
    let window = block(&app, "export component AppWindow");
    // Slint restores the preferred size after winit applied the bounds, so the
    // bounds have to reach the preferred size itself.
    assert!(window.contains("preferred-width: root.opening-width;"));
    assert!(window.contains("preferred-height: root.opening-height;"));
    let main = read("src/bin/wallarium-picker/main.rs");
    assert!(main.contains(".with_winit_custom_application_handler(opening_size.clone())"));
    assert!(main.contains("opening_size.watch(&window);"));
}

#[test]
fn the_smallest_window_fits_a_full_hd_screen_at_double_scale() {
    // 960×540 less a panel and a title bar of up to 80 px together.
    let app = read("ui/app.slint");
    let window = block(&app, "export component AppWindow");
    assert!(length(window, "min-width") <= 960);
    assert!(length(window, "min-height") <= 460);
}

#[test]
fn main_buttons_stay_outside_the_scrolled_content() {
    let details = read("ui/details.slint");
    let panel = block(&details, "export component DetailsPanel");
    assert!(!block(panel, "details-scroll := ScrollView").contains("ApplyButton"));
    assert!(block(panel, "apply-bar := Rectangle").contains("ApplyButton { }"));

    let onboarding = read("ui/onboarding.slint");
    assert!(!block(&onboarding, "component FirstStep").contains("Onboarding.apply-pick"));
    // The confirmation is tall: pinned, it would leave no room for the cards.
    assert!(
        block(&onboarding, "component FirstStep").contains("Onboarding.applied != \"\": Callout")
    );
    assert!(!block(&onboarding, "component PickActions").contains("Callout"));
    let wizard = block(&onboarding, "export component SetupWizard");
    let scrolled = block(wizard, "ScrollView");
    for button in ["PickActions", "Onboarding.next()", "Onboarding.back()"] {
        assert!(
            wizard.contains(button) && !scrolled.contains(button),
            "{button}"
        );
    }
}

#[test]
fn notices_stay_above_the_apply_bar_of_the_catalog() {
    let app = read("ui/app.slint");
    let dock = block(&app, "dock := VerticalLayout");
    assert!(dock.contains("y: parent.height - self.height - 24px - self.apply-height;"));
}

#[test]
fn the_monitor_actions_wrap_when_large_text_needs_the_room() {
    let monitors = read("ui/monitors.slint");
    let row = block(
        &monitors,
        "if Backend.monitor-has-assignment && !Backend.can-forget: FlexboxLayout",
    );
    assert!(row.contains("flex-wrap: wrap;"));
    for action in ["pause-checked", "stop-checked", "remove-checked"] {
        assert!(row.contains(action), "{action}");
    }
}

#[test]
fn ctrl_enter_applies_before_the_focused_control_sees_enter() {
    let catalog = read("ui/catalog.slint");
    let page = block(&catalog, "export component CatalogPage");
    // The scope holds the whole page: the grid and the wallpaper panel.
    let scope = block(page, "\n    FocusScope");
    assert!(scope.contains("keys := FocusScope") && scope.contains("DetailsPanel"));
    let capture = block(scope, "capture-key-pressed(event) =>");
    assert!(capture.contains("event.text == Key.Return && event.modifiers.control"));
    assert!(capture.contains("if Backend.apply-block == 0 { Backend.apply(); }"));
    assert!(read("ui/details.slint").contains("Ctrl+Enter applies."));
}
