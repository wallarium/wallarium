//! How a change of wallpapers ends on each of its monitors, for `--put`
//! (decision `gui/picker-commands-without-a-window`).
//!
//! The judgement is [`Feedback`]'s, the window's own. It is asked about each
//! monitor apart, and only after the manager accepted the change: what the
//! subscription brought before waits until then, so no event comes early.
//! Where the window has nothing to say, the state tells why.

use std::collections::BTreeMap;

use serde::Serialize;
use wlr_control::protocol::{Assignment, Event, OutputStatus, Stage, Status};

use crate::apply_truth::{Batch, Feedback, Kind, Notice, Sent, Transaction};

/// How the change ended on one monitor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "kebab-case")]
pub enum Outcome {
    /// The wallpaper is on screen.
    Shown,
    /// It is kept for a monitor that is not there or shows nothing now.
    Saved,
    /// It did not come up.
    Failed {
        /// Why, for people.
        message: String,
    },
    /// Another change took over first.
    Replaced,
    /// The service went away or took too long: the state tells.
    Unknown,
}

impl Outcome {
    /// Whether the wallpaper stays chosen as asked.
    pub fn is_done(&self) -> bool {
        matches!(self, Self::Shown | Self::Saved)
    }
}

/// The monitors of one accepted change, each until its outcome.
pub struct Outcomes {
    feedback: Feedback,
    /// What the change asked for, as the service holds it.
    sent: Option<Sent>,
    revision: u64,
    status: Status,
    waiting: BTreeMap<String, Batch>,
    ended: BTreeMap<String, Outcome>,
}

impl Outcomes {
    /// Follows a choice of the `wanted` wallpapers, accepted at `revision`.
    /// `status` is the state right after it and `touched` the outputs that each
    /// end in a `transaction`, both from the reply.
    pub fn new(wanted: &Sent, touched: &[String], revision: u64, status: Status) -> Self {
        let mut outcomes = Self {
            feedback: Feedback::default(),
            sent: Sent::held(&status, wanted.outputs().cloned()),
            revision,
            status,
            waiting: BTreeMap::new(),
            ended: BTreeMap::new(),
        };
        for assignment in wanted.assignments() {
            let name = &assignment.output;
            let connected = outcomes.output(name).is_some_and(|output| output.connected);
            let connected = connected.then(|| name.clone());
            let batch = outcomes
                .feedback
                .begin(name.clone(), Kind::Wallpaper, connected);
            outcomes.waiting.insert(name.clone(), batch);
        }
        for assignment in wanted.assignments() {
            let batch = outcomes.waiting[&assignment.output];
            let one = Sent::wanted([assignment]);
            let notices =
                outcomes
                    .feedback
                    .changed_in(batch, &one, touched, revision, &outcomes.status);
            outcomes.conclude(&notices);
        }
        outcomes
    }

    fn output(&self, name: &str) -> Option<&OutputStatus> {
        let mut outputs = self.status.outputs.iter();
        outputs.find(|output| output.name == name)
    }

    /// Takes the next event of the subscription.
    pub fn event(&mut self, event: Event) {
        let notices = match event {
            Event::Snapshot { status, .. } | Event::StatusChanged { status, .. } => {
                self.status = status;
                let notices = self.feedback.snapshot(&self.status);
                self.release_unplugged();
                notices
            }
            Event::Lagged {} => {
                self.feedback.lagged();
                return;
            }
            Event::Transaction {
                output,
                phase,
                revision,
                message,
                code,
                ..
            } => self.feedback.transaction(
                Some(&self.status),
                Transaction {
                    output: &output,
                    phase,
                    revision,
                    message: message.as_deref(),
                    code,
                },
            ),
            _ => return,
        };
        self.conclude(&notices);
    }

    /// Whether every monitor has its outcome.
    pub fn is_finished(&self) -> bool {
        self.waiting.is_empty()
    }

    /// The outcomes, `Unknown` where none came.
    pub fn finish(mut self) -> BTreeMap<String, Outcome> {
        let left = self.waiting.into_keys();
        self.ended.extend(left.map(|name| (name, Outcome::Unknown)));
        self.ended
    }

    /// A monitor unplugged on the way gives no event until it is back.
    fn release_unplugged(&mut self) {
        if self.status.revision < self.revision {
            return;
        }
        for (name, batch) in &self.waiting {
            let output = self.status.outputs.iter().find(|o| o.name == *name);
            if !output.is_some_and(|output| output.connected) {
                self.feedback.refused(*batch);
            }
        }
    }

    /// Settles the monitors [`Feedback`] stopped waiting for. A notice about a
    /// monitor it still waits for is about somebody else's change.
    fn conclude(&mut self, notices: &[Notice]) {
        let feedback = &self.feedback;
        let ended: Vec<String> = self
            .waiting
            .iter()
            .filter(|(_, batch)| !feedback.is_waiting(**batch))
            .map(|(name, _)| name.clone())
            .collect();
        for name in ended {
            self.waiting.remove(&name);
            let outcome = notices
                .iter()
                .find_map(|notice| told(notice, &name))
                .unwrap_or_else(|| self.unsaid(&name));
            self.ended.insert(name, outcome);
        }
    }

    /// The outcome on `name` where the window would stay silent.
    fn unsaid(&self, name: &str) -> Outcome {
        let output = self.output(name);
        let mut sent = self.sent.iter().flat_map(Sent::assignments);
        let ours = sent.find(|sent| sent.output == name);
        let is_ours = |assignment: &Option<Assignment>| {
            assignment.as_ref().zip(ours).is_some_and(|(kept, sent)| {
                kept.project == sent.project && kept.preset == sent.preset
            })
        };
        match output {
            Some(output) if is_ours(&output.desired) => {
                if !(output.connected && output.enabled) {
                    Outcome::Saved
                } else if output.stage == Stage::Active && is_ours(&output.confirmed) {
                    Outcome::Shown
                } else {
                    // Interrupted while our wallpaper is chosen: the service ends.
                    Outcome::Unknown
                }
            }
            _ => Outcome::Replaced,
        }
    }
}

/// What `notice` says about `monitor`.
fn told(notice: &Notice, monitor: &str) -> Option<Outcome> {
    let (about, outcome) = match notice {
        Notice::Applied { label, .. } => (label, Outcome::Shown),
        Notice::Deferred { label } => (label, Outcome::Saved),
        Notice::Unknown { label } => (label, Outcome::Unknown),
        Notice::NotApplied {
            output, message, ..
        }
        | Notice::NotStarted {
            output, message, ..
        } => (
            output,
            Outcome::Failed {
                message: message.clone(),
            },
        ),
        Notice::NotFound {
            output,
            wallpaper,
            why,
        } => {
            let name = wallpaper.as_deref().unwrap_or("chosen");
            let message = format!(
                "the service did not find wallpaper {name}: check that its folder is still there and \
                 that the folder it lies in is one of the library folders in the settings"
            );
            let reason = why.as_ref().and_then(|why| why.reason.clone());
            let message = reason.unwrap_or(message);
            (output, Outcome::Failed { message })
        }
    };
    (about == monitor).then_some(outcome)
}

#[cfg(test)]
mod tests {
    use wlr_control::protocol::{
        AbsentCode, AbsentWallpaper, Applied, RejectedAssignment, RejectedCode, Target,
        TransactionPhase,
    };

    use super::*;

    const REVISION: u64 = 11;

    fn monitor(name: &str, wallpaper: &str, stage: Stage) -> OutputStatus {
        let assignment = Assignment::new(name, wallpaper);
        OutputStatus {
            name: name.into(),
            connected: true,
            enabled: true,
            stage,
            confirmed: (stage == Stage::Active).then(|| assignment.clone()),
            desired: Some(assignment),
            ..OutputStatus::default()
        }
    }

    fn state(revision: u64, outputs: Vec<OutputStatus>) -> Status {
        Status {
            revision,
            outputs,
            ..crate::test_support::empty_status()
        }
    }

    fn changed(revision: u64, outputs: Vec<OutputStatus>) -> Event {
        Event::StatusChanged {
            seq: 0,
            status: state(revision, outputs),
        }
    }

    fn ended(output: &str, revision: u64, code: Option<RejectedCode>) -> Event {
        Event::Transaction {
            output: output.into(),
            phase: if code.is_some() {
                TransactionPhase::Failed
            } else {
                TransactionPhase::Committed
            },
            revision,
            message: code.map(|_| "no such shader".into()),
            code,
            applied: code.is_none().then_some(Applied::FirstFrame),
        }
    }

    /// `wallpaper` taken back at `revision`, the old one shown again.
    fn taken_back(name: &str, wallpaper: &str, revision: u64) -> OutputStatus {
        OutputStatus {
            last_rejected: Some(RejectedAssignment {
                target: Target::Output(name.into()),
                project: wallpaper.into(),
                preset: None,
                code: RejectedCode::ActivationFailed,
                message: "no such shader".into(),
                revision,
                since_ms: 0,
            }),
            ..monitor(name, "/w/old", Stage::Active)
        }
    }

    fn wanted(outputs: &[&str]) -> Sent {
        let assignments: Vec<_> = outputs
            .iter()
            .map(|name| Assignment::new(*name, "/w/new"))
            .collect();
        Sent::wanted(&assignments)
    }

    fn names(outputs: &[&str]) -> Vec<String> {
        outputs.iter().map(|name| (*name).to_owned()).collect()
    }

    /// `/w/new` accepted at [`REVISION`] for `outputs`, which showed `/w/old`.
    fn change(outputs: &[&str]) -> Outcomes {
        let chosen = |name: &&str| OutputStatus {
            confirmed: Some(Assignment::new(*name, "/w/old")),
            ..monitor(name, "/w/new", Stage::Preparing)
        };
        let after = state(REVISION, outputs.iter().map(chosen).collect());
        Outcomes::new(&wanted(outputs), &names(outputs), REVISION, after)
    }

    /// The outcomes after `events`, in the words of the output.
    fn outcome(outputs: &[&str], events: Vec<Event>) -> Vec<String> {
        let mut outcomes = change(outputs);
        for event in events {
            outcomes.event(event);
        }
        outcomes
            .finish()
            .into_iter()
            .map(|(name, outcome)| {
                let told = serde_json::to_value(outcome).unwrap();
                format!("{name} {}", told["outcome"].as_str().unwrap())
            })
            .collect()
    }

    fn preparing() -> Event {
        changed(REVISION, vec![monitor("A", "/w/new", Stage::Preparing)])
    }

    fn failed() -> Option<RejectedCode> {
        Some(RejectedCode::ActivationFailed)
    }

    fn superseded() -> Option<RejectedCode> {
        Some(RejectedCode::Superseded)
    }

    #[test]
    fn the_first_frame_is_shown() {
        let shown = changed(REVISION, vec![monitor("A", "/w/new", Stage::Active)]);
        let events = vec![preparing(), shown, ended("A", REVISION, None)];
        assert_eq!(outcome(&["A"], events), ["A shown"]);
        // A recent wallpaper is back before the reply is even read.
        assert_eq!(
            outcome(&["A"], vec![ended("A", REVISION, None)]),
            ["A shown"]
        );
    }

    /// The end of an earlier change of somebody else, read after our reply, is
    /// neither our success nor our failure.
    #[test]
    fn an_earlier_change_of_another_program_is_not_ours() {
        for earlier in [None, failed(), superseded()] {
            let events = vec![
                ended("A", REVISION - 2, earlier),
                preparing(),
                ended("A", REVISION, None),
            ];
            assert_eq!(outcome(&["A"], events), ["A shown"], "{earlier:?}");
        }
    }

    /// Another program changes the same monitor after us, before and after our
    /// wallpaper came up, and its own change comes up or is taken back.
    #[test]
    fn a_later_change_of_another_program() {
        let theirs = |stage| changed(REVISION + 1, vec![monitor("A", "/w/other", stage)]);
        let before_ours = vec![
            preparing(),
            theirs(Stage::Preparing),
            ended("A", REVISION, superseded()),
            theirs(Stage::Active),
            ended("A", REVISION + 1, None),
        ];
        assert_eq!(outcome(&["A"], before_ours), ["A replaced"]);

        let taken = changed(
            REVISION + 2,
            vec![taken_back("A", "/w/other", REVISION + 2)],
        );
        let before_ours_and_failed = vec![
            preparing(),
            theirs(Stage::Preparing),
            ended("A", REVISION, superseded()),
            taken.clone(),
            ended("A", REVISION + 2, failed()),
        ];
        assert_eq!(outcome(&["A"], before_ours_and_failed), ["A replaced"]);

        let after_ours = vec![
            preparing(),
            ended("A", REVISION, None),
            theirs(Stage::Preparing),
            taken,
            ended("A", REVISION + 2, failed()),
        ];
        assert_eq!(outcome(&["A"], after_ours), ["A shown"]);
    }

    #[test]
    fn a_failure_says_why() {
        let rolled = changed(REVISION + 1, vec![taken_back("A", "/w/new", REVISION + 1)]);
        let mut outcomes = change(&["A"]);
        outcomes.event(preparing());
        outcomes.event(rolled);
        outcomes.event(ended("A", REVISION + 1, failed()));
        assert!(outcomes.is_finished());
        let message = "no such shader".to_owned();
        let expected = Outcome::Failed { message };
        assert_eq!(outcomes.finish()["A"], expected);
        assert_eq!(
            serde_json::to_value(expected).unwrap(),
            serde_json::json!({"outcome":"failed","message":"no such shader"})
        );

        // Nothing to go back to: the event has our own revision.
        let events = vec![preparing(), ended("A", REVISION, failed())];
        assert_eq!(outcome(&["A"], events), ["A failed"]);
    }

    /// One process for several monitors ends the change of each by itself.
    #[test]
    fn every_monitor_has_its_own_outcome() {
        let new = |name| monitor(name, "/w/new", Stage::Active);
        let events = vec![
            changed(REVISION, vec![new("A"), new("B")]),
            ended("B", REVISION, None),
            ended("A", REVISION, None),
        ];
        assert_eq!(outcome(&["A", "B"], events), ["A shown", "B shown"]);

        let other = monitor("B", "/w/other", Stage::Preparing);
        let events = vec![
            changed(REVISION + 1, vec![new("A"), other]),
            ended("B", REVISION, superseded()),
            ended("A", REVISION, None),
        ];
        assert_eq!(outcome(&["A", "B"], events), ["A shown", "B replaced"]);
    }

    #[test]
    fn a_monitor_that_is_away_keeps_the_wallpaper() {
        let away = |name| OutputStatus {
            connected: false,
            ..monitor(name, "/w/new", Stage::WaitingForOutput)
        };
        // Unplugged on the way.
        let events = vec![preparing(), changed(REVISION, vec![away("A")])];
        assert_eq!(outcome(&["A"], events), ["A saved"]);
        // Unplugged from the start.
        let after = state(REVISION, vec![away("A")]);
        let outcomes = Outcomes::new(&wanted(&["A"]), &[], REVISION, after);
        assert!(outcomes.is_finished());
        assert_eq!(outcomes.finish()["A"], Outcome::Saved);
    }

    /// The reply names the monitors that will say how it ends; one that shows
    /// the wallpaper already is not waited for.
    #[test]
    fn a_monitor_the_change_does_not_touch_is_not_waited_for() {
        let shown = state(REVISION, vec![monitor("A", "/w/new", Stage::Active)]);
        let outcomes = Outcomes::new(&wanted(&["A"]), &[], REVISION, shown.clone());
        assert!(outcomes.is_finished());
        assert_eq!(outcomes.finish()["A"], Outcome::Shown);
        let again = Outcomes::new(&wanted(&["A"]), &names(&["A"]), REVISION, shown);
        assert!(!again.is_finished(), "a new try ends by itself");
    }

    /// The settings name it, the machine does not have it: what was there stays,
    /// and that is not the wallpaper asked for.
    #[test]
    fn a_wallpaper_the_service_does_not_find_fails_by_its_name() {
        let absent = |code, reason: Option<&str>| AbsentWallpaper {
            code,
            base: None,
            reason: reason.map(str::to_owned),
        };
        for (absent, said) in [
            (absent(AbsentCode::NotFound, None), "wallpaper 123"),
            (absent(AbsentCode::Broken, Some("no scene")), "no scene"),
        ] {
            let kept = OutputStatus {
                wallpaper: Some("123".into()),
                absent: Some(absent),
                ..monitor("A", "/w/old", Stage::Active)
            };
            let after = state(REVISION, vec![kept]);
            let outcomes = Outcomes::new(&wanted(&["A"]), &[], REVISION, after);
            assert!(outcomes.is_finished());
            let Outcome::Failed { message } = &outcomes.finish()["A"] else {
                panic!("the old wallpaper is not the new one");
            };
            assert!(message.contains(said), "{message}");
        }
    }

    /// Events lost on the way: the state after them tells.
    #[test]
    fn lost_events_are_made_up_from_the_state() {
        let after = |revision, output| {
            let snapshot = Event::Snapshot {
                seq: 9,
                status: state(revision, vec![output]),
            };
            outcome(&["A"], vec![preparing(), Event::Lagged {}, snapshot])
        };
        let ours = monitor("A", "/w/new", Stage::Active);
        assert_eq!(after(REVISION, ours.clone()), ["A shown"]);
        // Something else was saved meanwhile; ours is on screen all the same.
        assert_eq!(after(REVISION + 3, ours), ["A shown"]);
        let back = taken_back("A", "/w/new", REVISION + 1);
        assert_eq!(after(REVISION + 1, back), ["A failed"]);
        let other = monitor("A", "/w/other", Stage::Active);
        assert_eq!(after(REVISION + 1, other), ["A replaced"]);
    }

    /// The service ends in the middle: it interrupts the change and says so,
    /// or just goes away. Nobody knows how it ends.
    #[test]
    fn the_end_of_the_service_leaves_it_unknown() {
        assert_eq!(outcome(&["A"], vec![preparing()]), ["A unknown"]);
        let interrupted = vec![preparing(), ended("A", REVISION, superseded())];
        assert_eq!(outcome(&["A"], interrupted), ["A unknown"]);
    }
}
