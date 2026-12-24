//! Shared tray menu model and action dispatch (decision `gui/tray-menu-shared-core`).
//!
//! The Linux and macOS backends render these lines in their native menus
//! and carry out the effects of clicks.

use wlr_control::protocol::Request;

use super::{Action, MenuEntry, Summary};
use crate::service::{Action as ServiceAction, ServiceText, ServiceView};

/// What a click on a menu line asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Click {
    /// Open the picker, control the wallpapers or quit the tray.
    Tray(Action),
    /// An action on the OS service that runs the manager.
    Service(ServiceAction),
}

/// One line of the menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Line {
    /// A separator.
    Separator,
    /// An inactive line that explains why there is nothing to control.
    Note(&'static str),
    /// A clickable line.
    Item {
        /// The line's text.
        label: &'static str,
        /// Whether the item can be clicked.
        enabled: bool,
        /// What a click does.
        click: Click,
    },
    /// A line that opens a submenu with one confirming item.
    Confirm {
        /// The line's text.
        label: &'static str,
        /// Whether the submenu can be opened.
        enabled: bool,
        /// The text of the confirming item.
        confirm: &'static str,
        /// What a click on the confirming item does.
        click: Click,
    },
}

impl From<MenuEntry> for Line {
    fn from(entry: MenuEntry) -> Self {
        match entry {
            MenuEntry::Action(action) => Self::Item {
                label: action.label(),
                enabled: true,
                click: Click::Tray(action),
            },
            MenuEntry::Note(text) => Self::Note(text),
            MenuEntry::Separator => Self::Separator,
        }
    }
}

/// The ordered lines rendered by a tray backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Menu {
    /// Menu lines, including notes and separators.
    pub lines: Vec<Line>,
}

impl Menu {
    /// Builds the menu from the manager summary and, when available, the service view.
    /// Service lines go before the last separator or at the end when there is none.
    pub fn of(summary: &Summary, service: Option<&ServiceView>) -> Self {
        let mut lines: Vec<Line> = summary.menu().into_iter().map(Line::from).collect();
        if let Some(view) = service {
            let tail = lines
                .iter()
                .rposition(|line| *line == Line::Separator)
                .unwrap_or(lines.len());
            drop(lines.splice(tail..tail, service_lines(view, !summary.mood.is_offline())));
        }
        Self { lines }
    }

    /// Returns the action of an enabled line, or `None` for an inactive or absent line.
    /// For a confirming line, the action belongs to the confirming item in its submenu.
    pub fn click(&self, index: usize) -> Option<Click> {
        match *self.lines.get(index)? {
            Line::Item { enabled, click, .. } | Line::Confirm { enabled, click, .. } => {
                enabled.then_some(click)
            }
            Line::Note(_) | Line::Separator => None,
        }
    }
}

/// The service section, with the start item visible only while disconnected.
fn service_lines(view: &ServiceView, connected: bool) -> Vec<Line> {
    let mut lines = vec![Line::Separator];
    if !connected {
        lines.push(Line::Item {
            label: if view.busy == Some(ServiceAction::Start) {
                ServiceText::Starting
            } else {
                ServiceText::Start
            }
            .get(),
            enabled: view.can_start(connected),
            click: Click::Service(ServiceAction::Start),
        });
    }
    lines.push(Line::Confirm {
        label: if view.busy == Some(ServiceAction::Stop) {
            ServiceText::Stopping
        } else {
            ServiceText::Stop
        }
        .get(),
        enabled: view.can_stop(connected),
        confirm: ServiceText::StopConfirm.get(),
        click: Click::Service(ServiceAction::Stop),
    });
    lines
}

/// What the tray backend should do for a tray action.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Open the picker with this `--page` argument.
    OpenPicker(&'static str),
    /// Send a request to the wallpaper manager.
    Manager(Request),
    /// Remove the tray icon and exit.
    Quit,
}

/// Translates a tray action into the effect its backend carries out.
pub fn effect(action: Action) -> Effect {
    match action {
        Action::OpenPicker => Effect::OpenPicker("catalog"),
        Action::OpenSettings => Effect::OpenPicker("settings"),
        Action::Pause => Effect::Manager(Request::Pause { outputs: None }),
        Action::Resume => Effect::Manager(Request::Resume { outputs: None }),
        Action::Start | Action::StartStopped => Effect::Manager(Request::Start { outputs: None }),
        Action::Stop => Effect::Manager(Request::Stop { outputs: None }),
        Action::Quit => Effect::Quit,
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        link::Offline,
        model::Activity,
        service::UnitState,
        tray::{Mood, Text},
    };

    use super::*;

    fn clicks(menu: &Menu) -> Vec<Click> {
        (0..menu.lines.len())
            .filter_map(|index| menu.click(index))
            .collect()
    }

    fn service_items(menu: &Menu) -> Vec<Line> {
        menu.lines
            .iter()
            .copied()
            .filter(|line| {
                matches!(
                    line,
                    Line::Item {
                        click: Click::Service(_),
                        ..
                    } | Line::Confirm {
                        click: Click::Service(_),
                        ..
                    }
                )
            })
            .collect()
    }

    fn start_line(text: ServiceText, enabled: bool) -> Line {
        Line::Item {
            label: text.get(),
            enabled,
            click: Click::Service(ServiceAction::Start),
        }
    }

    fn stop_line(text: ServiceText, enabled: bool) -> Line {
        Line::Confirm {
            label: text.get(),
            enabled,
            confirm: ServiceText::StopConfirm.get(),
            click: Click::Service(ServiceAction::Stop),
        }
    }

    fn connected(mood: Mood, activity: Activity) -> Summary {
        Summary {
            mood,
            activity,
            ..Summary::offline()
        }
    }

    fn running() -> Summary {
        connected(
            Mood::Running,
            Activity {
                assigned: 1,
                showing: 1,
                ..Activity::default()
            },
        )
    }

    #[test]
    fn a_line_index_maps_back_to_the_clicked_action_only() {
        let menu = Menu {
            lines: vec![
                MenuEntry::Action(Action::OpenPicker).into(),
                MenuEntry::Action(Action::OpenSettings).into(),
                Line::Separator,
                Line::Note(Text::ReconfiguringNote.get()),
                MenuEntry::Action(Action::Pause).into(),
                start_line(ServiceText::Start, false),
                stop_line(ServiceText::Stop, true),
                Line::Separator,
                MenuEntry::Action(Action::Quit).into(),
            ],
        };
        assert_eq!(menu.click(0), Some(Click::Tray(Action::OpenPicker)));
        assert_eq!(menu.click(1), Some(Click::Tray(Action::OpenSettings)));
        assert_eq!(menu.click(4), Some(Click::Tray(Action::Pause)));
        assert_eq!(menu.click(6), Some(Click::Service(ServiceAction::Stop)));
        assert_eq!(menu.click(8), Some(Click::Tray(Action::Quit)));
        for index in [2, 3, 5, 7, 9, usize::MAX] {
            assert_eq!(menu.click(index), None, "index {index}");
        }
    }

    #[test]
    fn offline_offers_the_picker_settings_and_quit() {
        let menu = Menu::of(&Summary::offline(), None);
        assert_eq!(
            clicks(&menu),
            [
                Click::Tray(Action::OpenPicker),
                Click::Tray(Action::OpenSettings),
                Click::Tray(Action::Quit),
            ]
        );
        assert!(menu.lines.contains(&Line::Note(Text::Offline.get())));
    }

    #[test]
    fn no_service_capability_means_no_service_items() {
        for summary in [Summary::offline(), running()] {
            let menu = Menu::of(&summary, None);
            assert!(service_items(&menu).is_empty());
        }
    }

    #[test]
    fn an_inactive_or_unknown_service_enables_start_only() {
        for state in [Some(UnitState::Inactive), Some(UnitState::Failed), None] {
            let service = ServiceView { busy: None, state };
            let menu = Menu::of(&Summary::offline(), Some(&service));
            assert_eq!(
                service_items(&menu),
                [
                    start_line(ServiceText::Start, true),
                    stop_line(ServiceText::Stop, false),
                ],
                "{service:?}"
            );
            let active = clicks(&menu);
            assert!(
                active.contains(&Click::Service(ServiceAction::Start)),
                "{service:?}"
            );
            assert!(
                !active.contains(&Click::Service(ServiceAction::Stop)),
                "{service:?}"
            );
        }
    }

    #[test]
    fn a_connected_manager_offers_turning_the_service_off() {
        let mut service = ServiceView::default();
        service.connection(true);
        let menu = Menu::of(&running(), Some(&service));
        assert_eq!(service_items(&menu), [stop_line(ServiceText::Stop, true)]);
        assert!(clicks(&menu).contains(&Click::Service(ServiceAction::Stop)));
    }

    #[test]
    fn an_activating_service_enables_stop_only() {
        let service = ServiceView {
            busy: None,
            state: Some(UnitState::Activating),
        };
        let menu = Menu::of(&Summary::offline(), Some(&service));
        assert_eq!(
            service_items(&menu),
            [
                start_line(ServiceText::Start, false),
                stop_line(ServiceText::Stop, true),
            ]
        );
    }

    #[test]
    fn an_action_in_flight_names_itself_and_blocks_both_items() {
        let mut service = ServiceView::default();
        for (action, start, stop) in [
            (
                ServiceAction::Start,
                ServiceText::Starting,
                ServiceText::Stop,
            ),
            (
                ServiceAction::Stop,
                ServiceText::Start,
                ServiceText::Stopping,
            ),
        ] {
            service.begin(action);
            let menu = Menu::of(&Summary::offline(), Some(&service));
            assert_eq!(
                service_items(&menu),
                [start_line(start, false), stop_line(stop, false)]
            );
            assert!(
                !clicks(&menu)
                    .iter()
                    .any(|click| matches!(click, Click::Service(_)))
            );
        }

        service.connection(true);
        service.begin(ServiceAction::Stop);
        let menu = Menu::of(&running(), Some(&service));
        assert_eq!(
            service_items(&menu),
            [stop_line(ServiceText::Stopping, false)]
        );
    }

    #[test]
    fn service_items_sit_above_the_last_separator_after_their_own() {
        let menu = Menu::of(&Summary::offline(), Some(&ServiceView::default()));
        assert!(menu.lines.ends_with(&[
            Line::Note(Text::Offline.get()),
            Line::Separator,
            start_line(ServiceText::Start, true),
            stop_line(ServiceText::Stop, false),
            Line::Separator,
            MenuEntry::Action(Action::Quit).into(),
        ]));
    }

    #[test]
    fn without_service_the_menu_matches_every_summary_state() {
        let summaries = [
            Summary::offline(),
            Summary::offline_of(Offline::OtherVersion),
            connected(Mood::Idle, Activity::default()),
            connected(
                Mood::Idle,
                Activity {
                    assigned: 1,
                    stopped: 1,
                    ..Activity::default()
                },
            ),
            connected(
                Mood::Idle,
                Activity {
                    assigned: 1,
                    waiting: vec!["A".into()],
                    ..Activity::default()
                },
            ),
            running(),
            connected(
                Mood::Running,
                Activity {
                    assigned: 2,
                    showing: 1,
                    stopped: 1,
                    ..Activity::default()
                },
            ),
            connected(
                Mood::Paused,
                Activity {
                    all_paused: true,
                    ..running().activity
                },
            ),
            Summary {
                failures: vec![("A".into(), String::new())],
                ..connected(
                    Mood::Error,
                    Activity {
                        assigned: 1,
                        failed: 1,
                        ..Activity::default()
                    },
                )
            },
            Summary {
                reconfiguring: vec!["A".into()],
                restarts_itself: Vec::new(),
                ..running()
            },
        ];

        for summary in summaries {
            let menu = Menu::of(&summary, None);
            let entries = summary.menu();
            assert_eq!(menu.lines.len(), entries.len(), "{summary:?}");
            for (line, entry) in menu.lines.into_iter().zip(entries) {
                let expected = match entry {
                    MenuEntry::Separator => Line::Separator,
                    MenuEntry::Note(text) => Line::Note(text),
                    MenuEntry::Action(action) => Line::Item {
                        label: action.label(),
                        enabled: true,
                        click: Click::Tray(action),
                    },
                };
                assert_eq!(line, expected, "{summary:?}");
            }
        }
    }

    #[test]
    fn every_tray_action_has_the_expected_effect() {
        for action in [
            Action::OpenPicker,
            Action::OpenSettings,
            Action::Pause,
            Action::Resume,
            Action::Start,
            Action::StartStopped,
            Action::Stop,
            Action::Quit,
        ] {
            let expected = match action {
                Action::OpenPicker => Effect::OpenPicker("catalog"),
                Action::OpenSettings => Effect::OpenPicker("settings"),
                Action::Pause => Effect::Manager(Request::Pause { outputs: None }),
                Action::Resume => Effect::Manager(Request::Resume { outputs: None }),
                Action::Start | Action::StartStopped => {
                    Effect::Manager(Request::Start { outputs: None })
                }
                Action::Stop => Effect::Manager(Request::Stop { outputs: None }),
                Action::Quit => Effect::Quit,
            };
            assert_eq!(effect(action), expected, "{action:?}");
        }
    }
}
