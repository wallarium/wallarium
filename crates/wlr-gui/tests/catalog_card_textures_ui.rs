//! Catalog rendering and page lifetime regressions for the Slint picker.

const CATALOG: &str = include_str!("../ui/catalog.slint");
const APP: &str = include_str!("../ui/app.slint");
const NOTICE: &str = include_str!("../ui/notice.slint");
const MONITORS: &str = include_str!("../ui/monitors.slint");
const DETAILS: &str = include_str!("../ui/details.slint");

fn card_component() -> &'static str {
    let (_, card) = CATALOG
        .split_once("\ncomponent Card ")
        .expect("Card component");
    let end = card
        .find("\ncomponent ")
        .into_iter()
        .chain(card.find("\nexport component "))
        .min()
        .unwrap_or(card.len());
    &card[..end]
}

fn binding<'a>(body: &'a str, property: &str) -> &'a str {
    body.lines()
        .filter_map(|line| line.split_once(':'))
        .find_map(|(name, value)| {
            (name.trim() == property).then(|| value.trim().trim_end_matches(';'))
        })
        .unwrap_or_else(|| panic!("missing {property} binding"))
}

fn has_identifier(expression: &str, identifier: &str) -> bool {
    expression
        .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')))
        .any(|token| token == identifier)
}

/// In Slint 1.19, femtovg re-uploads textures for buffer-backed images when
/// their `source` binding is invalidated. Keeping playback in a separate Image
/// avoids re-uploading every visible thumbnail when the hovered row changes.
#[test]
fn card_still_source_is_independent_of_preview_playback() {
    let card = card_component();
    let mut has_still = false;
    let mut has_hover_overlay = false;
    for (offset, image) in card.match_indices("Image {") {
        let (_, prefix) = card[..offset].rsplit_once('\n').expect("Image declaration");
        let declaration = prefix.trim_start();
        let indent = &prefix[..prefix.len() - declaration.len()];
        let (body, _) = card[offset + image.len()..]
            .split_once(&format!("\n{indent}}}"))
            .expect("end of Image block");
        let Some((_, binding)) = body.split_once(&format!("\n{indent}    source:")) else {
            continue;
        };
        let (source, _) = binding
            .split_once(';')
            .expect("end of Image source binding");

        if source.contains("data.still") {
            for dependency in [
                "hover-row",
                "hover-frame",
                "hovered",
                "selected-frame",
                "playing",
                "selected",
            ] {
                assert!(
                    !source.contains(dependency),
                    "Card still Image source depends on {dependency}: {source}"
                );
            }
            has_still = true;
        }
        if declaration.starts_with("if ")
            && declaration.trim_end().ends_with(':')
            && has_identifier(source, "Backend.hover-frame")
        {
            has_hover_overlay = true;
        }
    }

    assert!(has_still, "Card has an Image sourced from data.still");
    assert!(
        has_hover_overlay,
        "Card has a conditional hover frame Image"
    );
}

#[test]
fn card_crossfades_two_shared_shadow_images() {
    let card = card_component();
    assert!(!card.contains("drop-shadow"), "Card has no runtime blur");
    for (name, shown) in [
        ("card-shadow.png", ("0", "1")),
        ("card-shadow-hover.png", ("1", "0")),
    ] {
        let path = format!("\"images/{name}\"");
        let shadow = card
            .split("CardShadow {")
            .skip(1)
            .filter_map(|shadow| shadow.split_once("\n    }"))
            .map(|(body, _)| body)
            .find(|body| binding(body, "source").contains(&path))
            .unwrap_or_else(|| panic!("Card shadow {name} uses a shared nine-slice asset"));
        let source = binding(shadow, "source");
        assert!(
            source.contains("@image-url") && source.contains("nine-slice"),
            "Card shadow {name} uses a nine-slice image"
        );
        let (condition, cases) = binding(shadow, "opacity")
            .split_once('?')
            .expect("hover condition");
        let (hovered, idle) = cases.split_once(':').expect("both hover cases");
        assert_eq!(
            condition.trim(),
            "root.hovered",
            "Card shadow {name} follows hover"
        );
        assert_eq!(
            (hovered.trim(), idle.trim()),
            shown,
            "Card shadow {name} visibility"
        );
        assert!(
            shadow.contains("animate opacity") && shadow.contains("Theme.normal"),
            "Card shadow {name} fades with hover"
        );
    }
}

#[test]
fn card_still_draw_is_staggered_on_creation() {
    let card = card_component();
    let (_, timer) = card.split_once("\n    Timer {").expect("Card reveal timer");
    let (timer, _) = timer.split_once("\n    }").expect("end of reveal timer");
    assert_eq!(binding(card, "property <bool> still-released"), "false");
    assert!(
        has_identifier(binding(timer, "interval"), "root.index"),
        "new cards are staggered by their index"
    );
    assert_eq!(
        binding(timer, "running").strip_prefix('!').map(str::trim),
        Some("root.still-released"),
        "the timer stops once the still Image is released"
    );
    assert!(
        timer.contains("root.still-released = true"),
        "the timer releases the still Image"
    );

    let (_, still) = card
        .split_once("still-image := Image {")
        .expect("still Image");
    let (still, _) = still.split_once("\n        }").expect("end of still Image");
    let visible = binding(still, "visible");
    let conditions = visible.split("&&").map(str::trim).collect::<Vec<_>>();
    for condition in ["root.still-released", "!root.playing"] {
        assert!(
            conditions.contains(&condition),
            "still image visibility must require {condition}"
        );
    }
    assert!(
        still.contains("animate opacity"),
        "the still Image fades in after release"
    );
    let (_, rows) = CATALOG
        .split_once("for cards[r] in Backend.card-grid.rows: HorizontalLayout {")
        .expect("a model-driven grid row repeater");
    let (_, cards) = rows
        .split_once("for card[c] in cards: Card {")
        .expect("replacing the grid rows must recreate the card delegates");
    assert_eq!(binding(cards, "data"), "card");
    assert_eq!(binding(cards, "index"), "r * root.grid-cols + c");
    assert!(!CATALOG.contains("Backend.cards["));
}

#[test]
fn monitors_page_stays_mounted_after_first_visit_or_warmup() {
    let (_, page_enter) = NOTICE
        .split_once("\nexport component PageEnter ")
        .expect("page entry component");
    let (page_enter, _) = page_enter
        .split_once("\n}")
        .expect("end of page entry component");
    assert_eq!(
        binding(page_enter, "visible"),
        "root.active || root.warm",
        "the page is visible only during a visit or warmup"
    );
    assert_eq!(
        binding(APP, "property <bool> monitors-active"),
        "Backend.page == 1"
    );
    assert_eq!(binding(APP, "property <bool> monitors-visited"), "false");
    let (_, monitors) = APP
        .split_once("if root.monitors-visited: PageEnter {")
        .expect("the Monitors page is created on the first visit or warmup");
    let (monitors, _) = monitors
        .split_once("\n                }")
        .expect("end of Monitors slot");
    assert_eq!(binding(monitors, "active"), "root.monitors-active");
    assert!(
        monitors.contains("MonitorsPage {"),
        "the retained slot contains the Monitors page"
    );
    let (_, changed) = APP
        .split_once("changed monitors-active")
        .expect("react to a change of page");
    let (_, first_visit) = changed
        .split_once("if root.monitors-active")
        .expect("record the visit only on entry");
    let (first_visit, _) = first_visit
        .split_once('}')
        .expect("end of the visit condition");
    assert!(
        first_visit.contains("root.monitors-visited = true"),
        "the first visit latches page creation"
    );
    assert!(
        !APP.contains("root.monitors-visited = false"),
        "leaving the page keeps the Monitors slot mounted"
    );
}

#[test]
fn startup_warmup_reaches_both_page_entries() {
    let (_, page_enter) = NOTICE
        .split_once("\nexport component PageEnter ")
        .expect("page entry component");
    assert_eq!(binding(page_enter, "in property <bool> warm"), "false");

    for (declaration, active, warm) in [
        (
            "if root.monitors-visited: PageEnter {",
            "root.monitors-active",
            "root.monitors-warm",
        ),
        (
            "if Backend.page == 2 || root.settings-warm: PageEnter {",
            "Backend.page == 2",
            "root.settings-warm",
        ),
    ] {
        let (_, entry) = APP.split_once(declaration).expect("page entry");
        let (entry, _) = entry
            .split_once("\n                }")
            .expect("end of page entry");
        assert_eq!(binding(entry, "active"), active, "{declaration}");
        assert_eq!(binding(entry, "warm"), warm, "{declaration}");
    }
}

#[test]
fn page_entries_use_the_background_of_their_container() {
    let veil_color = |entry: &'static str| {
        let first_child = entry.find('{').expect("page entry has content");
        binding(&entry[..first_child], "veil-color")
    };

    for (source, declaration, background) in [
        (APP, "\n                    PageEnter {", "Theme.bg"),
        (APP, "if root.monitors-visited: PageEnter {", "Theme.bg"),
        (
            APP,
            "if Backend.page == 2 || root.settings-warm: PageEnter {",
            "Theme.bg",
        ),
        (
            MONITORS,
            "if Backend.monitors.length == 0: PageEnter {",
            "Theme.surface",
        ),
        (
            DETAILS,
            "PageEnter {\n        active: !Backend.details.has;",
            "Theme.surface",
        ),
        (
            DETAILS,
            "PageEnter {\n        active: Backend.details.has;",
            "Theme.surface",
        ),
    ] {
        let (_, entry) = source
            .split_once(declaration)
            .unwrap_or_else(|| panic!("missing page entry {declaration}"));
        assert_eq!(veil_color(entry), background, "{declaration}");
    }

    // The placeholder and the details stay instantiated; selecting only switches them.
    assert!(
        !DETAILS.contains("if Backend.details.has: PageEnter")
            && !DETAILS.contains("if !Backend.details.has: PageEnter"),
        "the details panel is not rebuilt on the first selection"
    );

    let empty_entries = CATALOG.split("PageEnter {").skip(1);
    assert_eq!(empty_entries.clone().count(), 4, "catalog empty states");
    for entry in empty_entries {
        assert_eq!(veil_color(entry), "Theme.bg");
    }

    let (_, wizard) = APP
        .split_once("wizard-entry := PageEnter {")
        .expect("setup wizard entry");
    let (wizard, _) = wizard
        .split_once("\n        }")
        .expect("end of wizard entry");
    assert!(
        !wizard.contains("veil-color:"),
        "wizard uses the content fade"
    );
}

#[test]
fn page_entry_fades_a_stationary_leaf_instead_of_its_content() {
    let (_, entry) = NOTICE
        .split_once("\nexport component PageEnter ")
        .expect("page entry component");
    let (entry, _) = entry
        .split_once("\n}")
        .expect("end of page entry component");
    assert_eq!(
        binding(entry, "in property <color> veil-color"),
        "transparent"
    );
    assert_eq!(
        binding(entry, "property <bool> has-veil"),
        "root.veil-color.alpha > 0"
    );
    let (_, content) = entry
        .split_once("\n    Rectangle {")
        .expect("translated content");
    let (content, veil) = content.split_once("\n    }").expect("end of content");
    assert!(
        content.contains("@children"),
        "page content is nested in the translation"
    );
    let (warm_offset, entry_offset) = binding(content, "y")
        .strip_prefix("root.warming ? ")
        .and_then(|binding| binding.split_once(" : "))
        .expect("separate warmup and entry positions");
    assert_eq!(warm_offset, "-root.absolute-position.y - root.height - 1px");
    assert_eq!(entry_offset, "root.slide * (1 - root.progress)");
    assert_eq!(binding(content, "clip"), "root.warming");
    assert_eq!(
        binding(content, "opacity"),
        "root.warming ? 0 : root.has-veil ? 1 : root.progress"
    );
    assert_eq!(
        binding(content, "visible"),
        "root.warming || self.opacity > 0"
    );

    let veil = veil
        .trim()
        .strip_prefix("Rectangle {")
        .and_then(|body| body.strip_suffix('}'))
        .expect("veil is the final sibling of the content");
    assert!(
        !veil.contains('{'),
        "veil has no children or input handlers"
    );
    assert_eq!(binding(veil, "x"), "0px");
    assert_eq!(binding(veil, "y"), "0px");
    assert_eq!(binding(veil, "width"), "root.width");
    assert_eq!(binding(veil, "height"), "root.height");
    assert_eq!(binding(veil, "background"), "root.veil-color");
    assert_eq!(binding(veil, "opacity"), "1 - root.progress");
    assert_eq!(
        binding(veil, "visible"),
        "root.active && root.has-veil && root.progress < 1"
    );
}
