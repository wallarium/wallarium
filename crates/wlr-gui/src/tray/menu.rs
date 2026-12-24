//! Shared tray menu model and action dispatch (decision `gui/tray-menu-shared-core`).
//!
//! The Linux and macOS backends render these lines in their native menus
//! and carry out the effects of clicks.

use wlr_control::protocol::Request;

use super::{Action, MenuEntry, Summary, Text};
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
    /// An inactive line: what happens, or what is wrong and what to do.
    Note(Text),
    /// A clickable line.
    Item {
        /// The line's text.
        label: &'static str,
        /// Whether the item can be clicked.
        enabled: bool,
        /// What a click does.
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
    /// Builds the menu from the manager summary and, when available, the service
    /// view: the wallpapers, the start of the service while nothing answers, and
    /// the way out at the end.
    pub fn of(summary: &Summary, service: Option<&ServiceView>) -> Self {
        let connected = !summary.mood.is_offline();
        let mut lines: Vec<Line> = summary.menu().into_iter().map(Line::from).collect();
        if let Some(view) = service
            && !connected
        {
            lines.push(start_line(view));
        }
        lines.push(Line::Separator);
        lines.extend(service.and_then(leaving).map(Line::Note));
        // A manager that is not our service goes on after us: no "Quit" then.
        let label = if service.is_some() || !connected {
            Text::Quit
        } else {
            Text::CloseOnly
        };
        lines.push(Line::Item {
            label: label.get(),
            enabled: service.is_none_or(|view| view.busy.is_none()),
            click: Click::Tray(Action::Quit),
        });
        Self { lines }
    }

    /// Returns the action of an enabled line, or `None` for an inactive or absent line.
    pub fn click(&self, index: usize) -> Option<Click> {
        match *self.lines.get(index)? {
            Line::Item { enabled, click, .. } => enabled.then_some(click),
            Line::Note(_) | Line::Separator => None,
        }
    }
}

/// Tooltip body: the wallpapers, and how the way out goes.
pub fn description(summary: &Summary, service: Option<&ServiceView>) -> String {
    let mut text = summary.description();
    if let Some(note) = service.and_then(leaving) {
        text = format!("{}\n{text}", note.get());
    }
    text
}

/// How the way out goes; `None` when nobody has asked for it. The tray stops the
/// service only to leave.
pub fn leaving(view: &ServiceView) -> Option<Text> {
    match view.busy {
        Some(ServiceAction::Stop) => Some(Text::Leaving),
        None if view.stop_failed => Some(Text::NotLeft),
        _ => None,
    }
}

fn start_line(view: &ServiceView) -> Line {
    let label = if view.busy == Some(ServiceAction::Start) {
        ServiceText::Starting
    } else {
        ServiceText::Start
    };
    Line::Item {
        label: label.get(),
        enabled: view.can_start(false),
        click: Click::Service(ServiceAction::Start),
    }
}

/// What the tray backend should do for a tray action.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Open the picker with this `--page` argument.
    OpenPicker(&'static str),
    /// Send a request to the wallpaper manager.
    Manager(Request),
    /// Stop the service if it is ours, then [`super::leave::finish`] and exit.
    Quit,
}

/// Translates a tray action into the effect its backend carries out.
pub fn effect(action: Action) -> Effect {
    match action {
        Action::Choose => Effect::OpenPicker("catalog"),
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
        model::Activity,
        service::{ServiceError, UnitState},
        tray::Mood,
    };

    use super::*;

    fn running() -> Summary {
        Summary {
            mood: Mood::Running,
            activity: Activity {
                assigned: 1,
                showing: 1,
                ..Activity::default()
            },
            ..Summary::offline()
        }
    }

    fn item(label: &'static str, enabled: bool, click: Click) -> Line {
        Line::Item {
            label,
            enabled,
            click,
        }
    }

    fn quit(text: Text, enabled: bool) -> Line {
        item(text.get(), enabled, Click::Tray(Action::Quit))
    }

    fn start(text: ServiceText, enabled: bool) -> Line {
        item(text.get(), enabled, Click::Service(ServiceAction::Start))
    }

    /// What follows the lines about the wallpapers.
    fn tail(summary: &Summary, service: Option<&ServiceView>) -> Vec<Line> {
        let lines = Menu::of(summary, service).lines;
        let own: Vec<Line> = summary.menu().into_iter().map(Line::from).collect();
        assert_eq!(lines[..own.len()], own);
        lines[own.len()..].to_vec()
    }

    #[test]
    fn a_line_index_maps_back_to_the_clicked_action_only() {
        let menu = Menu {
            lines: vec![
                MenuEntry::Action(Action::Choose).into(),
                Line::Separator,
                Line::Note(Text::ReconfiguringNote),
                start(ServiceText::Start, false),
                quit(Text::Quit, true),
            ],
        };
        assert_eq!(menu.click(0), Some(Click::Tray(Action::Choose)));
        assert_eq!(menu.click(4), Some(Click::Tray(Action::Quit)));
        for index in [1, 2, 3, 5, usize::MAX] {
            assert_eq!(menu.click(index), None, "index {index}");
        }
    }

    #[test]
    fn the_way_out_is_the_last_line() {
        let service = ServiceView::default();
        assert_eq!(
            tail(&running(), Some(&service)),
            [Line::Separator, quit(Text::Quit, true)]
        );
        assert_eq!(
            tail(&Summary::offline(), None),
            [Line::Separator, quit(Text::Quit, true)],
            "nothing is left running"
        );
    }

    /// The manager was started by hand or by a program we do not know.
    #[test]
    fn quitting_is_not_promised_for_a_manager_that_goes_on() {
        assert_eq!(
            tail(&running(), None),
            [Line::Separator, quit(Text::CloseOnly, true)]
        );
    }

    #[test]
    fn a_service_that_does_not_answer_can_be_started() {
        for (state, enabled) in [
            (Some(UnitState::Inactive), true),
            (Some(UnitState::Failed), true),
            (None, true),
            (Some(UnitState::Activating), false),
        ] {
            let service = ServiceView {
                state,
                ..ServiceView::default()
            };
            assert_eq!(
                tail(&Summary::offline(), Some(&service)),
                [
                    start(ServiceText::Start, enabled),
                    Line::Separator,
                    quit(Text::Quit, true),
                ],
                "{service:?}"
            );
        }
        let mut service = ServiceView::default();
        service.begin(ServiceAction::Start);
        assert_eq!(
            tail(&Summary::offline(), Some(&service)),
            [
                start(ServiceText::Starting, false),
                Line::Separator,
                quit(Text::Quit, false),
            ]
        );
    }

    #[test]
    fn a_failed_way_out_is_said_and_can_be_tried_again() {
        let mut service = ServiceView::default();
        service.connection(true);
        service.begin(ServiceAction::Stop);
        assert_eq!(
            tail(&running(), Some(&service)),
            [
                Line::Separator,
                Line::Note(Text::Leaving),
                quit(Text::Quit, false),
            ]
        );
        let error = ServiceError::StillAnswers {
            unit: "test.service".into(),
        };
        assert!(service.finish(ServiceAction::Stop, Err(error)).is_some());
        assert_eq!(
            tail(&running(), Some(&service)),
            [
                Line::Separator,
                Line::Note(Text::NotLeft),
                quit(Text::Quit, true),
            ]
        );
        service.begin(ServiceAction::Stop);
        assert_eq!(leaving(&service), Some(Text::Leaving));
    }

    #[test]
    fn every_tray_action_has_the_expected_effect() {
        for (action, expected) in [
            (Action::Choose, Effect::OpenPicker("catalog")),
            (Action::OpenSettings, Effect::OpenPicker("settings")),
            (
                Action::Pause,
                Effect::Manager(Request::Pause { outputs: None }),
            ),
            (
                Action::Resume,
                Effect::Manager(Request::Resume { outputs: None }),
            ),
            (
                Action::Start,
                Effect::Manager(Request::Start { outputs: None }),
            ),
            (
                Action::StartStopped,
                Effect::Manager(Request::Start { outputs: None }),
            ),
            (
                Action::Stop,
                Effect::Manager(Request::Stop { outputs: None }),
            ),
            (Action::Quit, Effect::Quit),
        ] {
            assert_eq!(effect(action), expected, "{action:?}");
        }
    }
}
