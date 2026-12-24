//! What the macOS menu-bar item shows, computed without AppKit.
//!
//! The shared tray menu supplies the lines and their click actions. This view
//! adds SF Symbols, the status-bar tooltip, and the mapping from NSMenu tags
//! to line indices. It builds on every OS.

use wlr_gui::{
    service::ServiceView,
    tray::{
        Mood, Summary, Text,
        leave::Way,
        menu::{self, Click, Menu},
    },
};

/// One state of the menu-bar item: menu lines, tooltip and icon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuBarView {
    /// The menu lines in order; the `NSMenuItem` tag of a line is its index.
    pub menu: Menu,
    /// The tooltip of the status-bar button.
    pub tooltip: String,
    /// The icon of the status-bar button.
    pub icon: Icon,
}

/// The icon of the status-bar button for one state.
///
/// The application icon is a filled rounded square: as a template image (the
/// menu bar uses only its alpha) it would be a plain blob, so the menu bar
/// shows SF Symbols instead, which follow the light and dark menu bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Icon {
    /// SF Symbols name (all exist since macOS 11).
    pub symbol: &'static str,
    /// Button title when the symbol cannot be loaded.
    pub fallback: &'static str,
    /// Drawn greyed out (`appearsDisabled`): the manager is not reachable.
    pub dimmed: bool,
}

impl MenuBarView {
    /// The view of a tray summary and, when the service capability is
    /// available, what is known about the service.
    pub fn of(summary: &Summary, service: Option<&ServiceView>, way: Way) -> Self {
        Self::new(
            Menu::of(summary, service, way),
            summary.mood,
            summary.is_restarting(),
            &menu::description(summary, way),
        )
    }

    /// The view of a menu, a mood and the tooltip body.
    pub fn new(menu: Menu, mood: Mood, reconfiguring: bool, description: &str) -> Self {
        Self {
            menu,
            tooltip: tooltip(description),
            icon: icon(mood, reconfiguring),
        }
    }

    /// What the clicked item with `tag` does; `None` for a note, a separator,
    /// a disabled line or a tag that is not in this menu.
    pub fn action(&self, tag: isize) -> Option<Click> {
        let index = usize::try_from(tag).ok()?;
        self.menu.click(index)
    }

    /// Whether `other` has the same menu lines: then the `NSMenu` stays as it
    /// is (an open menu does not flicker on every status snapshot) and only
    /// the tooltip and the icon are set.
    pub fn same_menu(&self, other: &Self) -> bool {
        self.menu == other.menu
    }
}

/// Title line, then the summary (the Linux tooltip has the same two parts).
fn tooltip(description: &str) -> String {
    if description.is_empty() {
        Text::Title.get().to_owned()
    } else {
        format!("{}\n{description}", Text::Title.get())
    }
}

/// The same precedence as the Linux badges: a failure first, then a rebuild
/// in progress, then the mood.
fn icon(mood: Mood, reconfiguring: bool) -> Icon {
    let (symbol, fallback) = match mood {
        Mood::Error => ("exclamationmark.triangle", "WL!"),
        _ if reconfiguring => ("arrow.triangle.2.circlepath", "WL…"),
        Mood::Paused => ("pause.rectangle", "WL‖"),
        Mood::Offline(_) | Mood::Idle | Mood::Running => ("photo.on.rectangle", "WL"),
    };
    Icon {
        symbol,
        fallback,
        dimmed: mood.is_offline(),
    }
}

#[cfg(test)]
mod tests {
    use wlr_gui::link::Offline;

    use super::*;

    #[test]
    fn the_icon_follows_the_linux_badge_precedence() {
        let symbol = |mood, reconfiguring| icon(mood, reconfiguring).symbol;
        assert_eq!(symbol(Mood::Error, true), "exclamationmark.triangle");
        assert_eq!(symbol(Mood::Paused, true), "arrow.triangle.2.circlepath");
        assert_eq!(symbol(Mood::Running, true), "arrow.triangle.2.circlepath");
        assert_eq!(symbol(Mood::Paused, false), "pause.rectangle");
        assert_eq!(symbol(Mood::Running, false), "photo.on.rectangle");
        assert_eq!(symbol(Mood::Idle, false), "photo.on.rectangle");
        for mood in [Mood::Idle, Mood::Running, Mood::Paused, Mood::Error] {
            assert!(!icon(mood, false).dimmed, "{mood:?}");
        }
        assert!(icon(Mood::Offline(Offline::NotRunning), false).dimmed);
    }

    #[test]
    fn the_tooltip_starts_with_the_title() {
        assert_eq!(tooltip(""), Text::Title.get());
        let paused = Text::Paused.get();
        let restarting = Text::ReconfiguringNote.get();
        assert_eq!(
            tooltip(&format!("{paused}\n{restarting}")),
            format!("{}\n{paused}\n{restarting}", Text::Title.get())
        );
    }

    #[test]
    fn the_offline_tooltip_shows_the_connection_failure() {
        for (offline, text) in [
            (Offline::NotRunning, Text::Offline),
            (Offline::Lost, Text::Lost),
            (Offline::OtherVersion, Text::OtherVersion),
            (Offline::NoAddress, Text::NoAddress),
        ] {
            let view = MenuBarView::of(&Summary::offline_of(offline), None, Way::Stays);
            assert_eq!(
                view.tooltip,
                format!("{}\n{}", Text::Title.get(), text.get())
            );
            assert!(view.icon.dimmed);
        }
    }

    #[test]
    fn only_new_menu_lines_rebuild_the_menu() {
        let summary = Summary::offline();
        let shown = MenuBarView::of(&summary, None, Way::Stays);
        let tooltip_only = MenuBarView::new(
            Menu::of(&summary, None, Way::Stays),
            summary.mood,
            summary.is_restarting(),
            Text::Stopped.get(),
        );
        assert!(shown.same_menu(&tooltip_only));
        assert_ne!(shown, tooltip_only, "the tooltip still changes");

        let other_version = MenuBarView::of(
            &Summary::offline_of(Offline::OtherVersion),
            None,
            Way::Stays,
        );
        assert!(!shown.same_menu(&other_version));
    }

    #[test]
    fn tags_outside_the_menu_do_nothing() {
        let view = MenuBarView::of(&Summary::offline(), None, Way::Stays);
        for tag in [-1, isize::MIN, isize::MAX] {
            assert_eq!(view.action(tag), None, "tag {tag}");
        }
    }
}
