//! The display settings of every checked monitor edited at once (decision
//! `gui/protocol-2-monitors-page`).
//!
//! The panel shows one set of fields for all checked monitors. A field whose
//! value differs between them is *mixed*: its control shows «different» and
//! the value of each monitor, and nothing is aligned silently — only a field
//! the user changes is written, into every monitor's own assignment, so the
//! other fields of each monitor stay as they were.

use std::{collections::BTreeSet, time::Instant};

use wlr_control::protocol::{Assignment, FpsMode, PowerMode, PresentationMode, Request, Status};

use crate::{
    assign::{Settings, edited_policy},
    errors::{self, ErrorKey},
    inflight::Start,
    link::{Failure, FailureKind, Ticket},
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
    /// No wallpaper from now on.
    Remove,
    /// `forget-output` (disconnected monitors only).
    Forget,
}

/// The one command of `action` on `outputs` (`outputs: [..]`); `None` for no
/// output or a name the protocol refuses. A manager that cannot do several
/// outputs at once refuses it `not-supported`; the window does not split the
/// set (decision `gui/protocol-2-monitors-page`).
pub fn command(action: Action, outputs: &[String]) -> Option<wlr_control::protocol::Request> {
    use wlr_control::protocol::{Keys, MonitorsChange, Request, SettingsChange};
    let set = wlr_control::protocol::OutputSet::new(outputs.to_vec()).ok()?;
    Some(match action {
        Action::Pause => Request::Pause { outputs: Some(set) },
        Action::Resume => Request::Resume { outputs: Some(set) },
        Action::Stop => Request::Stop { outputs: Some(set) },
        Action::Start => Request::Start { outputs: Some(set) },
        Action::Recover => Request::Recover { outputs: Some(set) },
        Action::Remove => Request::Change(SettingsChange {
            monitors: vec![MonitorsChange {
                outputs: outputs.to_vec(),
                set: Keys::from([("wallpaper".to_owned(), "none".into())]),
            }],
            ..SettingsChange::default()
        }),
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

/// Keeps unanswered Forget commands across closing the dialog and reconnecting.
#[derive(Debug, Default)]
pub struct ForgetConfirm {
    dialog: ForgetDialog,
    unknown: Vec<ForgetWait>,
}

#[derive(Debug, Default)]
enum ForgetDialog {
    #[default]
    Closed,
    Asking {
        outputs: Vec<String>,
        error: Option<ForgetError>,
    },
    Sending {
        outputs: Vec<String>,
        ticket: Ticket,
        offline: bool,
    },
    DemoSending {
        outputs: Vec<String>,
    },
}

#[derive(Debug)]
struct ForgetError {
    key: ErrorKey,
    detail: String,
}

impl ForgetError {
    fn local(key: ErrorKey) -> Self {
        Self {
            key,
            detail: String::new(),
        }
    }
}

#[derive(Debug)]
struct ForgetWait {
    outputs: Vec<String>,
    accepted_revision: Option<u64>,
    deadline: Instant,
}

impl ForgetConfirm {
    /// The user asked to forget `outputs` (name, connected now).
    ///
    /// # Errors
    ///
    /// The connected names: those cannot be forgotten.
    pub fn ask(&mut self, outputs: &[(String, bool)]) -> Result<Option<String>, Vec<String>> {
        if self.is_sending() {
            return Ok(None);
        }
        self.dialog = ForgetDialog::Closed;
        let names: Vec<String> = outputs.iter().map(|(name, _)| name.clone()).collect();
        if !self.overlaps_unknown(&names) && forget_request(outputs)?.is_none() {
            return Ok(None);
        }
        self.dialog = ForgetDialog::Asking {
            outputs: names,
            error: None,
        };
        Ok(self.question())
    }

    /// Shows a locked Forget question for a screenshot without building a command.
    pub fn show_sending_for_demo(&mut self, output: &str) -> Option<String> {
        if self.is_sending() {
            return None;
        }
        self.dialog = ForgetDialog::DemoSending {
            outputs: vec![output.to_owned()],
        };
        self.question()
    }

    /// Confirmed: build the command after checking the current connections.
    ///
    /// # Errors
    ///
    /// The monitors that are now connected.
    pub fn confirm(
        &mut self,
        connected: impl Fn(&str) -> bool,
    ) -> Result<Option<Request>, Vec<String>> {
        if self.result_unknown() {
            return Ok(None);
        }
        let ForgetDialog::Asking { outputs, error } = &mut self.dialog else {
            return Ok(None);
        };
        let connected: Vec<_> = outputs
            .iter()
            .filter(|name| connected(name))
            .cloned()
            .collect();
        if !connected.is_empty() {
            *error = Some(ForgetError::local(ErrorKey::OutputConnected));
            return Err(connected);
        }
        Ok(command(Action::Forget, outputs))
    }

    /// Locks the question after sending or reports that the manager is unavailable.
    pub fn record_start(&mut self, start: Start<Ticket>) {
        let ForgetDialog::Asking { outputs, error } = &mut self.dialog else {
            return;
        };
        match start {
            Start::Sent(ticket) => {
                self.dialog = ForgetDialog::Sending {
                    outputs: std::mem::take(outputs),
                    ticket,
                    offline: false,
                };
            }
            Start::NotSent => *error = Some(ForgetError::local(ErrorKey::ManagerUnavailable)),
            Start::Ignored => {}
        }
    }

    /// Shows that the link is unavailable while the sent command is still outstanding.
    pub fn link_offline(&mut self) {
        if let ForgetDialog::Sending { offline, .. } = &mut self.dialog {
            *offline = true;
        }
    }

    /// Settles the matching Forget question. Returns whether it needs a status read.
    pub fn finish_action(
        &mut self,
        ticket: Ticket,
        result: Result<(), &Failure>,
        deadline: Instant,
    ) -> bool {
        let ForgetDialog::Sending {
            outputs,
            ticket: sent,
            ..
        } = &mut self.dialog
        else {
            return false;
        };
        if *sent != ticket {
            return false;
        }
        let Err(failure) = result else {
            self.dialog = ForgetDialog::Closed;
            return false;
        };
        // A bare Timeout can follow the request write, but Forget commits only
        // after accept. The client wraps any timeout after accept in AcceptedPending.
        let unknown_revision = match failure.kind {
            FailureKind::Pending { revision } => Some(Some(revision)),
            FailureKind::Lost => Some(None),
            _ => None,
        };
        let outputs = std::mem::take(outputs);
        if let Some(accepted_revision) = unknown_revision {
            self.unknown.push(ForgetWait {
                outputs: outputs.clone(),
                accepted_revision,
                deadline,
            });
            self.dialog = ForgetDialog::Asking {
                outputs,
                error: None,
            };
            return true;
        }
        let detail = if matches!(failure.kind, FailureKind::Refused | FailureKind::Failed) {
            failure.message.clone()
        } else {
            String::new()
        };
        self.dialog = ForgetDialog::Asking {
            outputs,
            error: Some(ForgetError {
                key: errors::failure_key(failure),
                detail,
            }),
        };
        false
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.unknown.iter().map(|wait| wait.deadline).min()
    }

    /// Settles disappeared monitors from status. A read requested after the
    /// deadline can also unlock a retry for monitors still listed.
    pub fn observe_status(
        &mut self,
        status: &Status,
        read_started_at: Option<Instant>,
    ) -> Vec<String> {
        let present = |name: &str| status.outputs.iter().any(|output| output.name == name);
        let mut gone = Vec::new();
        let mut completed_dialog = false;
        let mut expired_dialog = false;
        let asking = match &self.dialog {
            ForgetDialog::Asking { outputs, .. } => outputs.as_slice(),
            _ => &[],
        };
        self.unknown.retain_mut(|wait| {
            let forgotten = !wait.outputs.iter().any(|name| present(name));
            let expired = read_started_at.is_some_and(|started| started >= wait.deadline);
            if !forgotten && !expired {
                return true;
            }

            if asking.iter().any(|name| wait.outputs.contains(name)) {
                completed_dialog |= forgotten;
                expired_dialog |= expired && !forgotten;
            }
            if !forgotten {
                // A revision belongs to one manager instance. Use monitor
                // presence for the outcome even after the manager restarts.
                eprintln!(
                    "wallarium-picker: forget-output for {:?} is still unconfirmed (accepted revision: {:?})",
                    wait.outputs, wait.accepted_revision
                );
            }
            gone.extend(std::mem::take(&mut wait.outputs).into_iter().filter(|name| !present(name)));
            false
        });
        let mut close_dialog = false;
        if (completed_dialog || expired_dialog)
            && let ForgetDialog::Asking { outputs, error } = &mut self.dialog
        {
            outputs.retain(|name| !gone.contains(name) && (!expired_dialog || present(name)));
            if expired_dialog {
                *error = Some(ForgetError::local(ErrorKey::ResultLost));
            }
            // Monitors asked together with the forgotten ones stay in the question.
            close_dialog = outputs.is_empty();
        }
        if close_dialog {
            self.dialog = ForgetDialog::Closed;
        }
        gone
    }

    /// Cancelled (button or Esc): keeps any unresolved Forget commands.
    pub fn cancel(&mut self) {
        if matches!(self.dialog, ForgetDialog::Asking { .. }) {
            self.dialog = ForgetDialog::Closed;
        }
    }

    /// Whether the question is locked with a spinner.
    pub fn is_sending(&self) -> bool {
        matches!(
            self.dialog,
            ForgetDialog::Sending { .. } | ForgetDialog::DemoSending { .. }
        )
    }

    /// The asked monitors, while the question is open.
    pub fn pending(&self) -> Option<&[String]> {
        match &self.dialog {
            ForgetDialog::Closed => None,
            ForgetDialog::Asking { outputs, .. }
            | ForgetDialog::Sending { outputs, .. }
            | ForgetDialog::DemoSending { outputs } => Some(outputs),
        }
    }

    pub fn question(&self) -> Option<String> {
        match self.pending()? {
            [] => None,
            [one] => Some(tr!("Forget {}?", one)),
            many => Some(tr!(
                "Forget {}? ({})",
                crate::i18n::monitors(many.len()),
                many.join(", ")
            )),
        }
    }

    fn overlaps_unknown(&self, outputs: &[String]) -> bool {
        self.unknown
            .iter()
            .any(|wait| outputs.iter().any(|name| wait.outputs.contains(name)))
    }

    /// Whether the open question overlaps a command with an unknown result.
    pub fn result_unknown(&self) -> bool {
        self.pending()
            .is_some_and(|outputs| self.overlaps_unknown(outputs))
    }

    /// The reason shown while offline or after a failed attempt.
    pub fn error(&self) -> Option<ErrorKey> {
        if self.result_unknown() {
            return Some(ErrorKey::ResultLost);
        }
        match &self.dialog {
            ForgetDialog::Asking { error, .. } => error.as_ref().map(|error| error.key),
            ForgetDialog::Sending { offline: true, .. } => Some(ErrorKey::ManagerUnavailable),
            _ => None,
        }
    }

    /// The manager's text for a refusal or failure.
    pub fn detail(&self) -> Option<&str> {
        match &self.dialog {
            ForgetDialog::Asking {
                error: Some(error), ..
            } if !error.detail.is_empty() => Some(error.detail.as_str()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use wlr_control::protocol::{
        DesktopMode, DesktopPolicyStatus, ErrorCode, OutputStatus, PowerPolicy,
    };

    use super::*;
    use crate::inflight::Gate;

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
        confirm.record_start(Start::Sent(Ticket(1)));
        assert_eq!(confirm.confirm(|_| false), Ok(None), "sent once");
        assert!(!confirm.finish_action(Ticket(1), Ok(()), Instant::now()));
        assert_eq!(confirm.pending(), None);
        let one = confirm.ask(&asked[..1]).expect("ok").expect("a question");
        assert_eq!(one, "Forget DP-2?");
        assert_eq!(
            confirm.ask(&[("HDMI-A-1".to_owned(), true)]),
            Err(vec!["HDMI-A-1".to_owned()])
        );
        assert_eq!(confirm.pending(), None, "nothing asked for a connected one");
    }

    fn ask_and_send(dialog: &mut ForgetConfirm, names: &[&str], ticket: Ticket) {
        ask_forget(dialog, names);
        assert!(dialog.confirm(|_| false).unwrap().is_some());
        dialog.record_start(Start::Sent(ticket));
    }

    fn ask_forget(dialog: &mut ForgetConfirm, names: &[&str]) {
        let outputs: Vec<_> = names
            .iter()
            .map(|name| ((*name).to_owned(), false))
            .collect();
        assert!(dialog.ask(&outputs).unwrap().is_some());
    }

    fn status(revision: u64, names: &[&str]) -> Status {
        Status {
            revision,
            durability_unknown: false,
            previous_owner_unconfirmed: false,
            last_error: None,
            desktop_policy: DesktopPolicyStatus {
                mode: DesktopMode::Off,
            },
            wallpapers: Vec::new(),
            outputs: names
                .iter()
                .map(|name| OutputStatus {
                    name: (*name).to_owned(),
                    ..OutputStatus::default()
                })
                .collect(),
            settings: Default::default(),
            config: None,
            installation: Default::default(),
            diagnostics: None,
        }
    }

    fn uncertain_failure(kind: FailureKind) -> Failure {
        Failure {
            kind,
            code: None,
            rejection: None,
            message: "transport detail".into(),
            refused: Vec::new(),
        }
    }

    #[test]
    fn forget_stays_locked_after_offline_until_its_successful_done() {
        let mut dialog = ForgetConfirm::default();
        let mut gate = Gate::default();
        ask_forget(&mut dialog, &["DP-2"]);
        let request = dialog.confirm(|_| false).unwrap().unwrap();
        let ticket = Ticket(1);
        dialog.record_start(gate.start(request, |_| Some(ticket)));
        dialog.link_offline();
        assert_eq!(dialog.confirm(|_| false), Ok(None));
        dialog.cancel();
        assert_eq!(dialog.ask(&[("DP-3".to_owned(), false)]), Ok(None));
        assert!(gate.busy(dialog.pending()));
        assert!(dialog.is_sending());
        assert_eq!(dialog.pending(), Some(&["DP-2".to_owned()][..]));
        assert_eq!(dialog.error(), Some(ErrorKey::ManagerUnavailable));
        assert!(!gate.finish(&Ticket(99)));
        assert!(!dialog.finish_action(Ticket(99), Ok(()), Instant::now()));
        assert!(dialog.is_sending());

        assert!(gate.finish(&ticket));
        assert!(!dialog.finish_action(ticket, Ok(()), Instant::now()));
        assert!(!gate.busy(None));
        assert_eq!(dialog.pending(), None);
    }

    #[test]
    fn accepted_pending_forget_blocks_every_overlapping_retry_until_all_are_gone() {
        let mut dialog = ForgetConfirm::default();
        let ticket = Ticket(1);
        ask_and_send(&mut dialog, &["DP-2", "DP-3"], ticket);
        let pending = uncertain_failure(FailureKind::Pending { revision: 12 });
        let deadline = Instant::now() + Duration::from_secs(150);
        assert!(dialog.finish_action(ticket, Err(&pending), deadline));
        assert_eq!(dialog.unknown[0].accepted_revision, Some(12));
        assert!(dialog.result_unknown());
        assert_eq!(dialog.error(), Some(ErrorKey::ResultLost));
        assert_eq!(dialog.detail(), None);
        assert_eq!(dialog.confirm(|_| false), Ok(None));

        dialog.cancel();
        assert_eq!(dialog.pending(), None);
        dialog.link_offline();
        ask_forget(&mut dialog, &["DP-2", "DP-4"]);
        assert!(dialog.result_unknown());
        assert_eq!(dialog.confirm(|_| false), Ok(None));
        assert!(
            dialog
                .observe_status(&status(1, &["DP-3", "DP-4"]), None)
                .is_empty()
        );
        assert!(
            dialog.result_unknown(),
            "one member of the original request is still listed"
        );
        assert_eq!(dialog.confirm(|_| false), Ok(None));

        assert_eq!(
            dialog.observe_status(&status(2, &["DP-4"]), None),
            vec!["DP-2".to_owned(), "DP-3".to_owned()]
        );
        assert_eq!(dialog.next_deadline(), None);
        // DP-4 was never sent: it stays in the question and can be forgotten now.
        assert_eq!(dialog.pending(), Some(&["DP-4".to_owned()][..]));
        assert!(!dialog.result_unknown());
        assert_eq!(dialog.error(), None);
        let Some(Request::ForgetOutput { outputs }) = dialog.confirm(|_| false).unwrap() else {
            panic!("Forget should be allowed for the monitor that was not sent");
        };
        assert_eq!(outputs.single(), Some("DP-4"));
    }

    #[test]
    fn unknown_forget_can_retry_only_after_a_fresh_deadline_read() {
        for kind in [FailureKind::Pending { revision: 12 }, FailureKind::Lost] {
            let mut dialog = ForgetConfirm::default();
            let ticket = Ticket(1);
            ask_and_send(&mut dialog, &["DP-2", "DP-3"], ticket);
            let pending = uncertain_failure(kind);
            let now = Instant::now();
            let deadline = now + Duration::from_secs(150);
            assert!(dialog.finish_action(ticket, Err(&pending), deadline));

            // An unrelated question can proceed while the first result is unknown.
            dialog.cancel();
            ask_forget(&mut dialog, &["DP-4"]);
            assert!(!dialog.result_unknown());
            assert!(dialog.confirm(|_| false).unwrap().is_some());
            ask_forget(&mut dialog, &["DP-2", "DP-3"]);

            let remaining = status(3, &["DP-3"]);
            assert!(dialog.observe_status(&remaining, None).is_empty());
            assert!(dialog.observe_status(&remaining, Some(now)).is_empty());
            assert_eq!(dialog.confirm(|_| false), Ok(None));
            assert_eq!(
                dialog.observe_status(&remaining, Some(deadline)),
                vec!["DP-2".to_owned()]
            );
            assert!(!dialog.result_unknown());
            assert_eq!(dialog.next_deadline(), None);
            assert_eq!(dialog.error(), Some(ErrorKey::ResultLost));
            assert_eq!(dialog.detail(), None);
            let Some(Request::ForgetOutput { outputs }) = dialog.confirm(|_| false).unwrap() else {
                panic!("Forget should allow a retry for the remaining monitor");
            };
            assert_eq!(outputs.single(), Some("DP-3"));
        }
    }

    #[test]
    fn a_completed_forget_keeps_the_other_unknown_outputs_in_the_question() {
        let mut dialog = ForgetConfirm::default();
        let first = Ticket(1);
        let second = Ticket(2);
        let lost = uncertain_failure(FailureKind::Lost);
        let deadline = Instant::now() + Duration::from_secs(150);
        ask_and_send(&mut dialog, &["DP-2"], first);
        assert!(dialog.finish_action(first, Err(&lost), deadline));
        dialog.cancel();
        ask_and_send(&mut dialog, &["DP-3"], second);
        assert!(dialog.finish_action(second, Err(&lost), deadline));
        ask_forget(&mut dialog, &["DP-2", "DP-3"]);

        let remaining = status(3, &["DP-3"]);
        assert_eq!(
            dialog.observe_status(&remaining, None),
            vec!["DP-2".to_owned()]
        );
        assert_eq!(dialog.pending(), Some(&["DP-3".to_owned()][..]));
        assert_eq!(dialog.error(), Some(ErrorKey::ResultLost));
        assert_eq!(dialog.confirm(|_| false), Ok(None));

        assert!(dialog.observe_status(&remaining, Some(deadline)).is_empty());
        assert!(!dialog.result_unknown());
        assert_eq!(dialog.error(), Some(ErrorKey::ResultLost));
        assert!(dialog.confirm(|_| false).unwrap().is_some());
    }

    #[test]
    fn forget_timeout_before_accept_allows_retry_without_transport_details() {
        let mut dialog = ForgetConfirm::default();
        let ticket = Ticket(1);
        ask_and_send(&mut dialog, &["DP-2"], ticket);
        let timeout = uncertain_failure(FailureKind::TimedOut);
        assert!(!dialog.finish_action(ticket, Err(&timeout), Instant::now()));
        assert_eq!(dialog.next_deadline(), None);
        assert_eq!(dialog.error(), Some(ErrorKey::ManagerUnavailable));
        assert_eq!(dialog.detail(), None);
        assert!(dialog.confirm(|_| false).unwrap().is_some());
    }

    #[test]
    fn forget_refusal_allows_retry_and_exposes_only_the_managers_message() {
        for (message, expected) in [
            ("DP-2 is connected again", Some("DP-2 is connected again")),
            ("", None),
        ] {
            let mut dialog = ForgetConfirm::default();
            let ticket = Ticket(1);
            ask_and_send(&mut dialog, &["DP-2"], ticket);
            dialog.link_offline();
            let refusal = Failure {
                kind: FailureKind::Refused,
                code: Some(ErrorCode::OutputConnected),
                rejection: None,
                message: message.into(),
                refused: Vec::new(),
            };
            assert!(!dialog.finish_action(ticket, Err(&refusal), Instant::now()));
            assert!(!dialog.is_sending());
            assert!(!dialog.result_unknown());
            assert_eq!(dialog.pending(), Some(&["DP-2".to_owned()][..]));
            assert_eq!(dialog.error(), Some(ErrorKey::OutputConnected));
            assert_eq!(dialog.detail(), expected);
            assert!(dialog.confirm(|_| false).unwrap().is_some());
        }
    }

    #[test]
    fn forget_demo_stays_sending_without_a_request_or_ticket() {
        let mut dialog = ForgetConfirm::default();
        assert_eq!(
            dialog.show_sending_for_demo("DP-2").as_deref(),
            Some("Forget DP-2?")
        );
        assert_eq!(dialog.pending(), Some(&["DP-2".to_owned()][..]));
        assert_eq!(dialog.confirm(|_| false), Ok(None));
        dialog.cancel();
        dialog.link_offline();
        assert!(!dialog.finish_action(Ticket(1), Ok(()), Instant::now()));
        assert!(dialog.is_sending());
        assert_eq!(dialog.question().as_deref(), Some("Forget DP-2?"));
        assert_eq!(dialog.error(), None);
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
