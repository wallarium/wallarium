//! The window knows no monitor groups (decision `gui/no-groups-in-ui`): the
//! user picks a wallpaper and monitors, the manager decides which monitors
//! share a process. Nothing in the main flow builds, joins, detaches or
//! dissolves a group, switches "Separate / Shared" or explains a group.

use std::path::Path;

fn read(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Every `.slint` file of the window.
fn slint_sources() -> Vec<(String, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let mut files: Vec<(String, String)> = std::fs::read_dir(&dir)
        .expect("ui dir")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "slint"))
        .map(|path| {
            let name = path
                .file_name()
                .expect("file")
                .to_string_lossy()
                .into_owned();
            let text = std::fs::read_to_string(&path).expect("read slint");
            (name, text)
        })
        .collect();
    files.sort();
    assert!(files.len() > 10, "the scan found the UI");
    files
}

#[test]
fn the_ui_has_no_group_actions_switch_or_texts() {
    // Menu items, the layout switch, group texts of the card and the map,
    // the hints that sent the user to the group menu.
    let forbidden = [
        "Join into shared",
        "Detach monitor",
        "Dissolve group",
        "Add to group",
        "@tr(\"Shared\")",
        "@tr(\"Separate\")",
        "SharedLayoutChoice",
        "whole group",
        "Shared group",
        "shared group",
        "In shared mode",
        "group will be rebuilt",
        "Group actions",
        "GroupMenu",
    ];
    let mut found = Vec::new();
    for (name, text) in slint_sources() {
        for word in forbidden {
            if text.contains(word) {
                found.push(format!("{name}: {word}"));
            }
        }
    }
    assert!(found.is_empty(), "group UI left:\n{}", found.join("\n"));
}

#[test]
fn the_backend_has_no_group_properties_or_callbacks() {
    let backend = read("ui/backend.slint");
    let forbidden = [
        "shared-layout",
        "shared-block",
        "shared-possible",
        "property <[GroupData]>",
        "groups-editable",
        "join-mode",
        "callback join-",
        "callback group-",
        "callback retry-audio",
        "menu-index",
        "member-scope",
        "settings-impact",
        "apply-blank",
        "group-color",
    ];
    let found: Vec<&str> = forbidden
        .into_iter()
        .filter(|word| backend.contains(word))
        .collect();
    assert!(found.is_empty(), "backend.slint still has {found:?}");
}

#[test]
fn no_russian_text_speaks_of_groups() {
    // «Разъедините группу», «группа перестроится», «Выберите «Раздельно»»…
    let catalogue = read("translations/ru/LC_MESSAGES/wlr-gui.po");
    let found: Vec<&str> = catalogue
        .lines()
        .filter(|line| line.starts_with("msgstr"))
        .filter(|line| {
            let lower = line.to_lowercase();
            lower.contains("групп") || lower.contains("раздельно") || lower.contains("разъедин")
        })
        .collect();
    assert!(
        found.is_empty(),
        "Russian group texts left:\n{}",
        found.join("\n")
    );
}
