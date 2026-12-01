//! The display settings of every checked monitor edited at once (decision
//! `gui/protocol-2-monitors-page`).
//!
//! The panel shows one set of fields for all checked monitors. A field whose
//! value differs between them is *mixed*: its control shows «different» and
//! the value of each monitor, and nothing is aligned silently — only a field
//! the user changes is written, into every monitor's own assignment, so the
//! other fields of each monitor stay as they were.

use std::collections::BTreeSet;

use wlr_control::protocol::{Assignment, FpsMode, PowerMode, PresentationMode};

use crate::{
    assign::{Settings, edited_policy},
    errors::{self, ErrorKey},
    inflight::{Gate, Key, Start},
    link::{Failure, Ticket},
    tr,
};

/// One setting of the monitor panel, as the user changes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Field {
    /// `fps_mode`, `fps` and `divisor` together: one frame-rate setting.
    FrameRate,
    /// `presentation_mode`.
    Presentation,
    /// `pointer` (whether this wallpaper can receive pointer input).
    Pointer,
    /// `video_color`.
    VideoColor,
    /// `power.occluded`.
    Occluded,
    /// `power.fullscreen`.
    Fullscreen,
    /// `fit` and `position`.
    Fit,
}

impl Field {
    /// Every field.
    pub const ALL: [Self; 7] = [
        Self::FrameRate,
        Self::Presentation,
        Self::Pointer,
        Self::VideoColor,
        Self::Occluded,
        Self::Fullscreen,
        Self::Fit,
    ];

    /// Copies this field of `from` into `to`.
    fn copy(self, from: &Settings, to: &mut Settings) {
        match self {
            Self::FrameRate => {
                to.fps_mode = from.fps_mode.clone();
                to.fps = from.fps;
                to.divisor = from.divisor;
            }
            Self::Presentation => to.presentation = from.presentation.clone(),
            Self::Pointer => to.pointer = from.pointer,
            Self::VideoColor => to.video_color = from.video_color.clone(),
            Self::Occluded => to.occluded = from.occluded.clone(),
            Self::Fullscreen => to.fullscreen = from.fullscreen.clone(),
            Self::Fit => to.fit = from.fit.clone(),
        }
    }

    /// Whether `a` and `b` send the same value of this field: compared as the
    /// wire carries it, so a value the wire does not carry (the cap in
    /// `refresh-divisor`, the slider of a `pause` policy) is no difference.
    pub fn same(self, a: &Settings, b: &Settings) -> bool {
        let written = |settings: &Settings| {
            let mut base = Settings::default();
            self.copy(settings, &mut base);
            let mut assignment = Assignment::new(String::new(), std::path::PathBuf::new());
            base.write_to(&mut assignment);
            assignment
        };
        written(a) == written(b)
    }
}

/// The fields whose values differ between `settings` (the checked monitors).
pub fn mixed<'a>(settings: impl IntoIterator<Item = &'a Settings> + Clone) -> BTreeSet<Field> {
    let mut all = settings.into_iter();
    let Some(first) = all.next() else {
        return BTreeSet::new();
    };
    let rest: Vec<&Settings> = all.collect();
    Field::ALL
        .into_iter()
        .filter(|field| rest.iter().any(|other| !field.same(first, other)))
        .collect()
}

/// The fields the user changed. A field that was mixed when the panel was
/// filled (`filled_mixed`) counts once its control dropped the mark
/// (`still_mixed` no longer has it): the user chose one value for all. Any
/// other field counts when its edited value differs from the filled one.
pub fn changed(
    loaded: &Settings,
    edited: &Settings,
    filled_mixed: &BTreeSet<Field>,
    still_mixed: &BTreeSet<Field>,
) -> BTreeSet<Field> {
    Field::ALL
        .into_iter()
        .filter(|field| {
            if filled_mixed.contains(field) {
                !still_mixed.contains(field)
            } else {
                !field.same(loaded, edited)
            }
        })
        .collect()
}

/// `own` (one monitor's settings) with the `changed` fields taken from
/// `edited`; every other field keeps the monitor's value.
pub fn merged(own: &Settings, edited: &Settings, changed: &BTreeSet<Field>) -> Settings {
    let mut out = own.clone();
    for field in changed {
        field.copy(edited, &mut out);
    }
    out
}

/// The value of `field` in `settings`, in words, for the «different» line.
pub fn value_text(field: Field, settings: &Settings) -> String {
    let on_off = |on: bool| if on { tr!("on") } else { tr!("off") }.to_owned();
    match field {
        Field::FrameRate => match settings.fps_mode {
            FpsMode::RefreshDivisor => format!("÷{}", settings.divisor),
            FpsMode::Cap => tr!("{} fps", settings.fps),
        },
        Field::Presentation => match &settings.presentation {
            PresentationMode::Source => tr!("On change").to_owned(),
            PresentationMode::Fixed => tr!("Constant").to_owned(),
        },
        Field::VideoColor => on_off(settings.video_color == wlr_control::protocol::VideoColor::Cpu),
        Field::Pointer => if settings.pointer {
            tr!("Reacts to the mouse")
        } else {
            tr!("Mouse goes to the desktop")
        }
        .to_owned(),
        Field::Occluded | Field::Fullscreen => {
            let policy = edited_policy(if field == Field::Occluded {
                settings.occluded.clone()
            } else {
                settings.fullscreen.clone()
            });
            match policy.mode {
                PowerMode::Off => tr!("As usual").to_owned(),
                PowerMode::Reduce => format!(
                    "{} {}",
                    tr!("Fewer frames"),
                    tr!("{} fps", policy.reduce_fps().unwrap_or_default())
                ),
                PowerMode::Pause => tr!("Pause").to_owned(),
            }
        }
        Field::Fit => match &settings.fit.mode {
            wlr_control::protocol::Fit::Cover => tr!("Fill").to_owned(),
            wlr_control::protocol::Fit::Contain => tr!("Fit").to_owned(),
            wlr_control::protocol::Fit::Stretch => tr!("Stretch").to_owned(),
        },
    }
}

/// «HDMI-A-1: 60 fps · DP-1: 30 fps»: the value of `field` on each monitor.
pub fn values_line(field: Field, monitors: &[(String, Settings)]) -> String {
    monitors
        .iter()
        .map(|(name, settings)| format!("{name}: {}", value_text(field, settings)))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// An action of the monitor panel on every checked monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// `pause`.
    Pause,
    /// `resume`.
    Resume,
    /// `stop`.
    Stop,
    /// `start`.
    Start,
    /// `recover`.
    Recover,
    /// `remove-assignment`.
    Remove,
    /// `forget-output` (disconnected monitors only).
    Forget,
}

/// The one command of `action` on `outputs` (`outputs: [..]`); `None` for no
/// output or a name the protocol refuses. A manager that cannot do several
/// outputs at once refuses it `not-supported`; the window does not split the
/// set (decision `gui/protocol-2-monitors-page`).
pub fn command(action: Action, outputs: &[String]) -> Option<wlr_control::protocol::Request> {
    use wlr_control::protocol::Request;
    let set = wlr_control::protocol::OutputSet::new(outputs.to_vec()).ok()?;
    Some(match action {
        Action::Pause => Request::Pause { outputs: Some(set) },
        Action::Resume => Request::Resume { outputs: Some(set) },
        Action::Stop => Request::Stop { outputs: Some(set) },
        Action::Start => Request::Start { outputs: Some(set) },
        Action::Recover => Request::Recover { outputs: Some(set) },
        Action::Remove => Request::RemoveAssignment { outputs: set },
        Action::Forget => Request::ForgetOutput { outputs: set },
    })
}

/// `forget-output` of `outputs` (name, connected now): a connected monitor
/// cannot be forgotten — the manager would refuse the whole set — so nothing
/// is sent and its names come back for the window to say so.
///
/// # Errors
///
/// The connected names among `outputs`.
pub fn forget_request(
    outputs: &[(String, bool)],
) -> Result<Option<wlr_control::protocol::Request>, Vec<String>> {
    let connected: Vec<String> = outputs
        .iter()
        .filter(|(_, connected)| *connected)
        .map(|(name, _)| name.clone())
        .collect();
    if !connected.is_empty() {
        return Err(connected);
    }
    let names: Vec<String> = outputs.iter().map(|(name, _)| name.clone()).collect();
    Ok(command(Action::Forget, &names))
}

/// The «Forget» question stays open from the first ask through the reply.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ForgetConfirm {
    #[default]
    Closed,
    Asking {
        outputs: Vec<String>,
        error: Option<ErrorKey>,
    },
    Sending {
        outputs: Vec<String>,
        offline: bool,
    },
    DemoSending {
        outputs: Vec<String>,
    },
}

impl ForgetConfirm {
    /// The user asked to forget `outputs` (name, connected now): the question
    /// to show («Forget DP-2?», «Forget 2 monitors? (DP-2, DP-3)»), or
    /// nothing for no output.
    ///
    /// # Errors
    ///
    /// The connected names: those cannot be forgotten, nothing is asked.
    pub fn ask(&mut self, outputs: &[(String, bool)]) -> Result<Option<String>, Vec<String>> {
        if self.is_sending() {
            return Ok(None);
        }
        *self = Self::Closed;
        if forget_request(outputs)?.is_none() {
            return Ok(None);
        }
        let names: Vec<String> = outputs.iter().map(|(name, _)| name.clone()).collect();
        let question = match names.as_slice() {
            [] => return Ok(None),
            [one] => tr!("Forget {}?", one),
            many => tr!(
                "Forget {}? ({})",
                crate::i18n::monitors(many.len()),
                many.join(", ")
            ),
        };
        *self = Self::Asking {
            outputs: names,
            error: None,
        };
        Ok(Some(question))
    }

    /// Shows a locked Forget question for a screenshot without building a command.
    pub fn show_sending_for_demo(&mut self, output: &str) -> Option<String> {
        if self.is_sending() {
            return None;
        }
        *self = Self::DemoSending {
            outputs: vec![output.to_owned()],
        };
        Some(tr!("Forget {}?", output))
    }

    /// Confirmed: build the command after checking the current connections.
    ///
    /// # Errors
    ///
    /// The monitors that are now connected.
    pub fn confirm(
        &mut self,
        connected: impl Fn(&str) -> bool,
    ) -> Result<Option<wlr_control::protocol::Request>, Vec<String>> {
        let Self::Asking { outputs, error } = self else {
            return Ok(None);
        };
        let connected: Vec<_> = outputs
            .iter()
            .filter(|name| connected(name))
            .cloned()
            .collect();
        if !connected.is_empty() {
            *error = Some(ErrorKey::OutputConnected);
            return Err(connected);
        }
        Ok(command(Action::Forget, outputs))
    }

    /// Locks the question after sending or reports that the manager is unavailable.
    pub fn record_start(&mut self, start: Start) {
        let Self::Asking { outputs, error } = self else {
            return;
        };
        match start {
            Start::Sent => {
                *self = Self::Sending {
                    outputs: std::mem::take(outputs),
                    offline: false,
                };
            }
            Start::NotSent => *error = Some(ErrorKey::ManagerUnavailable),
            Start::Ignored => {}
        }
    }

    /// Shows that the link is unavailable while the sent command is still outstanding.
    pub fn link_offline(&mut self) {
        if let Self::Sending { offline, .. } = self {
            *offline = true;
        }
    }

    /// Frees the action for this ticket and settles its Forget question from the outcome.
    pub fn finish_action(
        &mut self,
        gate: &mut Gate<Ticket>,
        ticket: Ticket,
        result: Result<(), &Failure>,
    ) -> Option<Key> {
        let key = gate.finish(&ticket)?;
        if key == Key::Forget
            && let Self::Sending { outputs, .. } = self
        {
            *self = match result {
                Ok(()) => Self::Closed,
                Err(failure) => {
                    let error = match errors::failure_key(failure) {
                        // The manager accepted the request, but its reply never arrived.
                        ErrorKey::None => ErrorKey::ResultLost,
                        key => key,
                    };
                    Self::Asking {
                        outputs: std::mem::take(outputs),
                        error: Some(error),
                    }
                }
            };
        }
        Some(key)
    }

    /// Cancelled (button or Esc): nothing is sent.
    pub fn cancel(&mut self) {
        if matches!(self, Self::Asking { .. }) {
            *self = Self::Closed;
        }
    }

    /// Whether the question is locked with a spinner.
    pub fn is_sending(&self) -> bool {
        matches!(self, Self::Sending { .. } | Self::DemoSending { .. })
    }

    /// The asked monitors, while the question is open.
    pub fn pending(&self) -> Option<&[String]> {
        match self {
            Self::Closed => None,
            Self::Asking { outputs, .. }
            | Self::Sending { outputs, .. }
            | Self::DemoSending { outputs } => Some(outputs),
        }
    }

    /// The reason shown while offline or after a failed attempt.
    pub fn error(&self) -> Option<ErrorKey> {
        match self {
            Self::Asking { error, .. } => *error,
            Self::Sending { offline: true, .. } => Some(ErrorKey::ManagerUnavailable),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use wlr_control::protocol::{ErrorCode, PowerPolicy};

    use super::*;
    use crate::link::FailureKind;

    fn at(fps: u32) -> Settings {
        Settings {
            fps,
            ..Settings::default()
        }
    }

    #[test]
    fn a_field_that_differs_is_mixed_and_nothing_else() {
        let a = at(60);
        let b = Settings {
            pointer: false,
            ..at(30)
        };
        let mixed = mixed([&a, &b]);
        assert_eq!(mixed, BTreeSet::from([Field::FrameRate, Field::Pointer]));
        assert!(super::mixed([&a]).is_empty(), "one monitor is never mixed");
        // The cap a divisor does not carry is no difference.
        let d1 = Settings {
            fps_mode: FpsMode::RefreshDivisor,
            divisor: 2,
            ..at(60)
        };
        let d2 = Settings {
            fps: 30,
            ..d1.clone()
        };
        assert!(super::mixed([&d1, &d2]).is_empty());
        // Nor the hidden slider of a pause policy.
        let p1 = Settings {
            occluded: PowerPolicy {
                fps: Some(5),
                ..PowerPolicy::PAUSE
            },
            ..at(60)
        };
        let p2 = Settings {
            occluded: PowerPolicy::PAUSE,
            ..at(60)
        };
        assert!(super::mixed([&p1, &p2]).is_empty());
    }

    #[test]
    fn mixed_pointer_values_are_preserved_until_the_user_sets_them() {
        let on = Assignment::new("HDMI-A-1", "/w/scene");
        let mut off = Assignment::new("DP-1", "/w/scene");
        off.pointer = Some(false);
        let (on, off) = (Settings::of(&on), Settings::of(&off));
        let filled = mixed([&on, &off]);
        assert_eq!(filled, BTreeSet::from([Field::Pointer]));
        assert_eq!(
            values_line(
                Field::Pointer,
                &[
                    ("HDMI-A-1".into(), on.clone()),
                    ("DP-1".into(), off.clone())
                ],
            ),
            "HDMI-A-1: Reacts to the mouse · DP-1: Mouse goes to the desktop"
        );
        assert!(changed(&on, &on, &filled, &filled).is_empty());
        let fields = changed(&on, &on, &filled, &BTreeSet::new());
        assert_eq!(fields, filled);
        assert_eq!(merged(&off, &on, &fields).pointer, on.pointer);
    }

    /// The model of a mixed control: filled, it picks no value — nothing is
    /// changed and each monitor keeps its own; once the user moves it, the
    /// one value goes to every monitor.
    #[test]
    fn a_mixed_field_changes_only_when_the_user_sets_it() {
        let hdmi = at(60);
        let dp = at(30);
        let filled = mixed([&hdmi, &dp]);
        // The fields show the lead monitor's values; the frame rate is mixed.
        let loaded = hdmi.clone();
        let untouched = loaded.clone();
        assert!(changed(&loaded, &untouched, &filled, &filled).is_empty());
        // Another field changed: the frame rates stay each monitor's own.
        let pointer_off = Settings {
            pointer: false,
            ..loaded.clone()
        };
        let fields = changed(&loaded, &pointer_off, &filled, &filled);
        assert_eq!(fields, BTreeSet::from([Field::Pointer]));
        let edited_dp = merged(&dp, &pointer_off, &fields);
        assert_eq!(edited_dp.fps, 30);
        assert!(!edited_dp.pointer);
        // The user moved the frame-rate slider: one value for all, even the
        // lead's own value.
        let still = BTreeSet::new();
        let fields = changed(&loaded, &loaded, &filled, &still);
        assert_eq!(fields, BTreeSet::from([Field::FrameRate]));
        assert_eq!(merged(&dp, &loaded, &fields).fps, 60);
        assert_eq!(merged(&hdmi, &loaded, &fields).fps, 60);
    }

    /// «Pause» on two checked monitors is one `pause` with both.
    #[test]
    fn an_action_on_the_checked_monitors_is_one_command_with_all() {
        let checked = vec!["HDMI-A-1".to_owned(), "DP-1".to_owned()];
        let pause = command(Action::Pause, &checked).expect("a command");
        let wire = serde_json::to_value(&pause).expect("serializes");
        assert_eq!(
            wire,
            serde_json::json!({"type": "pause", "outputs": ["HDMI-A-1", "DP-1"]})
        );
        let forget = command(Action::Forget, &["DP-2".to_owned()]).expect("a command");
        assert_eq!(
            serde_json::to_value(&forget).expect("serializes"),
            serde_json::json!({"type": "forget-output", "outputs": ["DP-2"]})
        );
        assert_eq!(command(Action::Stop, &[]), None, "nothing checked");
    }

    /// A monitor that is connected again is not sent to `forget-output`:
    /// the window names it instead.
    #[test]
    fn a_connected_monitor_is_not_forgotten() {
        let gone = ("DP-2".to_owned(), false);
        let back = ("HDMI-A-1".to_owned(), true);
        assert_eq!(
            forget_request(&[gone.clone(), back]),
            Err(vec!["HDMI-A-1".to_owned()])
        );
        assert!(matches!(
            forget_request(&[gone]),
            Ok(Some(wlr_control::protocol::Request::ForgetOutput { .. }))
        ));
    }

    /// Without the confirmation no `forget-output` is sent; after it, one
    /// with every asked disconnected monitor.
    #[test]
    fn forget_waits_for_the_confirmation() {
        let asked = [("DP-2".to_owned(), false), ("DP-3".to_owned(), false)];
        let mut confirm = ForgetConfirm::default();
        let question = confirm
            .ask(&asked)
            .expect("disconnected")
            .expect("a question");
        assert_eq!(question, "Forget 2 monitors? (DP-2, DP-3)");
        confirm.cancel();
        assert_eq!(
            confirm.confirm(|_| false),
            Ok(None),
            "cancelled: nothing sent"
        );
        confirm.ask(&asked).expect("disconnected");
        let request = confirm
            .confirm(|_| false)
            .expect("disconnected")
            .expect("confirmed");
        assert_eq!(
            serde_json::to_value(&request).expect("serializes"),
            serde_json::json!({"type": "forget-output", "outputs": ["DP-2", "DP-3"]})
        );
        let mut gate = Gate::default();
        confirm.record_start(gate.start(Key::Forget, || Some(Ticket(1))));
        assert_eq!(confirm.confirm(|_| false), Ok(None), "sent once");
        assert_eq!(
            confirm.finish_action(&mut gate, Ticket(1), Ok(())),
            Some(Key::Forget)
        );
        let one = confirm.ask(&asked[..1]).expect("ok").expect("a question");
        assert_eq!(one, "Forget DP-2?");
        assert_eq!(
            confirm.ask(&[("HDMI-A-1".to_owned(), true)]),
            Err(vec!["HDMI-A-1".to_owned()])
        );
        assert_eq!(confirm.pending(), None, "nothing asked for a connected one");
    }

    fn send_forget(
        dialog: &mut ForgetConfirm,
        gate: &mut Gate<Ticket>,
        send: impl FnOnce() -> Option<Ticket>,
    ) {
        if dialog.confirm(|_| false).unwrap().is_some() {
            dialog.record_start(gate.start(Key::Forget, send));
        }
    }

    #[test]
    fn forget_stays_locked_after_offline_until_its_successful_done() {
        let asked = [("DP-2".to_owned(), false)];
        let mut dialog = ForgetConfirm::default();
        let mut gate = Gate::default();
        let sends = Cell::new(0);
        let send = || {
            sends.set(sends.get() + 1);
            Some(Ticket(sends.get()))
        };
        assert!(dialog.ask(&asked).unwrap().is_some());
        send_forget(&mut dialog, &mut gate, send);
        dialog.link_offline();
        send_forget(&mut dialog, &mut gate, send);
        dialog.cancel();
        assert_eq!(dialog.ask(&[("DP-3".to_owned(), false)]), Ok(None));
        assert_eq!(sends.get(), 1);
        assert!(gate.busy(Key::Forget));
        assert!(dialog.is_sending());
        assert_eq!(dialog.pending(), Some(&["DP-2".to_owned()][..]));
        assert_eq!(dialog.error(), Some(ErrorKey::ManagerUnavailable));
        assert_eq!(dialog.finish_action(&mut gate, Ticket(99), Ok(())), None);
        assert!(gate.busy(Key::Forget));
        assert!(dialog.is_sending());

        assert_eq!(
            dialog.finish_action(&mut gate, Ticket(1), Ok(())),
            Some(Key::Forget)
        );
        assert!(!gate.busy(Key::Forget));
        assert_eq!(dialog, ForgetConfirm::Closed);
    }

    #[test]
    fn forget_can_retry_after_offline_only_when_its_failure_arrives() {
        let asked = [("DP-2".to_owned(), false)];
        let mut dialog = ForgetConfirm::default();
        let mut gate = Gate::default();
        let sends = Cell::new(0);
        let send = || {
            sends.set(sends.get() + 1);
            Some(Ticket(sends.get()))
        };
        assert!(dialog.ask(&asked).unwrap().is_some());
        send_forget(&mut dialog, &mut gate, send);
        assert_eq!(sends.get(), 1);
        dialog.link_offline();
        assert!(dialog.is_sending());
        assert_eq!(dialog.error(), Some(ErrorKey::ManagerUnavailable));

        // A reconnected link can send again, but this command still owns the key.
        send_forget(&mut dialog, &mut gate, send);
        assert_eq!(gate.start(Key::Forget, send), Start::Ignored);
        assert_eq!(sends.get(), 1);

        let failure = Failure {
            kind: FailureKind::Refused,
            code: Some(ErrorCode::OutputConnected),
            rejection: None,
            message: String::new(),
            current: None,
            audio: None,
        };
        assert_eq!(
            dialog.finish_action(&mut gate, Ticket(1), Err(&failure)),
            Some(Key::Forget)
        );
        assert!(!gate.busy(Key::Forget));
        assert!(!dialog.is_sending());
        assert_eq!(dialog.error(), Some(ErrorKey::OutputConnected));
        assert_eq!(dialog.pending(), Some(&["DP-2".to_owned()][..]));

        send_forget(&mut dialog, &mut gate, send);
        assert_eq!(sends.get(), 2);
        assert!(gate.busy(Key::Forget));
        assert_eq!(dialog.error(), None);
        let pending = Failure {
            kind: FailureKind::Pending { revision: 2 },
            code: None,
            ..failure
        };
        assert_eq!(
            dialog.finish_action(&mut gate, Ticket(2), Err(&pending)),
            Some(Key::Forget)
        );
        assert!(!gate.busy(Key::Forget));
        assert!(!dialog.is_sending());
        assert_eq!(dialog.error(), Some(ErrorKey::ResultLost));
        assert!(dialog.ask(&asked).unwrap().is_some());
        assert_eq!(dialog.error(), None);
        dialog.cancel();
        assert_eq!(dialog, ForgetConfirm::Closed);
    }

    #[test]
    fn remove_stays_busy_after_offline_until_its_own_done() {
        let mut dialog = ForgetConfirm::default();
        let mut gate = Gate::default();
        let sends = Cell::new(0);
        let send = || {
            sends.set(sends.get() + 1);
            Some(Ticket(sends.get()))
        };
        assert_eq!(gate.start(Key::Remove, send), Start::Sent);
        dialog.link_offline();
        assert!(gate.busy(Key::Remove));
        assert_eq!(gate.start(Key::Remove, send), Start::Ignored);
        assert_eq!(sends.get(), 1);
        assert_eq!(dialog.finish_action(&mut gate, Ticket(99), Ok(())), None);
        assert!(gate.busy(Key::Remove));
        assert_eq!(
            dialog.finish_action(&mut gate, Ticket(1), Ok(())),
            Some(Key::Remove)
        );
        assert!(!gate.busy(Key::Remove));
        assert_eq!(gate.start(Key::Remove, send), Start::Sent);
        assert_eq!(sends.get(), 2);
    }

    #[test]
    fn forget_demo_stays_sending_without_a_request_or_ticket() {
        let mut dialog = ForgetConfirm::default();
        let mut gate = Gate::default();
        assert_eq!(
            dialog.show_sending_for_demo("DP-2").as_deref(),
            Some("Forget DP-2?")
        );
        assert_eq!(dialog.pending(), Some(&["DP-2".to_owned()][..]));
        assert_eq!(dialog.confirm(|_| false), Ok(None));
        dialog.cancel();
        dialog.link_offline();
        assert_eq!(dialog.finish_action(&mut gate, Ticket(1), Ok(())), None);
        assert!(dialog.is_sending());
        assert_eq!(dialog.error(), None);
        for key in [Key::Forget, Key::Remove, Key::RunChecked, Key::RunAll] {
            assert!(!gate.busy(key));
        }
    }

    #[test]
    fn the_values_line_names_each_monitor() {
        let monitors = vec![("HDMI-A-1".to_owned(), at(60)), ("DP-1".to_owned(), at(30))];
        assert_eq!(
            values_line(Field::FrameRate, &monitors),
            "HDMI-A-1: 60 fps · DP-1: 30 fps"
        );
        let divisor = Settings {
            fps_mode: FpsMode::RefreshDivisor,
            divisor: 2,
            ..at(60)
        };
        assert_eq!(value_text(Field::FrameRate, &divisor), "÷2");
    }
}
