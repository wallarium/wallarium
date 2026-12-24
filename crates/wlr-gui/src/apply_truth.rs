//! What the window says after "Apply": only what the manager has shown.
//!
//! `accepted` confirms the saved intent (`docs/behavior/control.md`,
//! «Admission и activation»). The wallpaper's first frame is reported by
//! a `committed` transaction. A `failed` transaction reports a failure,
//! with `last_rejected` in the status when the manager rolled back.
//!
//! [`Feedback`] turns those signals into notices (decision
//! `gui/apply-toast-on-committed`):
//!
//! - "applied" once every connected monitor has committed. After a lost
//!   event or reply, a snapshot can confirm an active assignment at the
//!   accepted revision. A match at a later revision ends the watch quietly
//!   because the assignment may come from another request.
//! - "saved until connected" for a request to disconnected monitors only.
//!   An `accepted` reply confirms the save immediately. With a missing
//!   result, a snapshot at or after the accepted revision must confirm every
//!   desired assignment. A different desired assignment ends the watch quietly.
//! - one notice per failure, using the monitor banner's text ([`crate::rejected`]).
//!   A `failed` with code `superseded` ends the watch quietly.
//!
//! Events are matched by their `output`; the window knows no groups.
//!
//! The subscription and the command run on different connections, so a
//! `committed` or `failed` may arrive before the `accepted` reply. Keep
//! terminal events in arrival order to match the first outcome of the command.
//! A watch with a missing command result stays eligible for its own outcome
//! even after another request starts. It reports "unknown" if its deadline
//! checks leave the outcome unresolved or the subscription disconnects.

use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use wlr_control::protocol::{
    AbsentWallpaper, Assignment, OutputStatus, RejectedAssignment, RejectedCode, Stage, Status,
    TransactionPhase,
};

use crate::rejected::{self, Rejection};

/// The wallpaper of each monitor of one accepted assignment request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    assignments: BTreeMap<String, Assignment>,
}

impl Sent {
    /// What the user wants, before the service answers: enough to know the
    /// monitors and the wallpapers. The settings of a wallpaper may be others.
    pub fn wanted<'a>(assignments: impl IntoIterator<Item = &'a Assignment>) -> Self {
        let assignments = assignments.into_iter();
        Self {
            assignments: assignments
                .map(|a| (a.output.clone(), a.clone().canonical()))
                .collect(),
        }
    }

    /// What a change asks for on `outputs`, as the service holds it in the
    /// `status` of its reply. `None`: a wallpaper on none of them.
    pub fn held(status: &Status, outputs: impl IntoIterator<Item = String>) -> Option<Self> {
        let assignments: BTreeMap<_, _> = outputs
            .into_iter()
            .filter_map(|name| {
                let desired = output_status(Some(status), &name)?.desired.clone()?;
                Some((name, desired.canonical()))
            })
            .collect();
        (!assignments.is_empty()).then_some(Self { assignments })
    }

    /// What the request assigns.
    pub fn assignments(&self) -> impl Iterator<Item = &Assignment> {
        self.assignments.values()
    }

    /// The outputs the request changes.
    pub fn outputs(&self) -> impl Iterator<Item = &String> {
        self.assignments.keys()
    }
}

/// What an accepted request changed, for the words of its success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// "Apply" (a new wallpaper): "Wallpaper applied".
    Wallpaper,
    /// The first-run wizard's own wallpaper request.
    FirstWallpaper,
    /// The settings of the wallpaper shown: "Settings applied".
    Settings,
}

/// The requests of one "Apply" (or one settings save), followed together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Batch(u64);

// Allow for the manager's 90 s Web worker preparation budget plus content
// preparation and activation before asking it to confirm the accepted revision.
const ACCEPTED_PENDING_LIMIT: Duration = Duration::from_secs(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchMode {
    Events,
    Reconcile,
    AcceptedPending {
        revision: u64,
        deadline: Instant,
        rechecked: bool,
    },
}

/// One "Apply" waiting for first frames or confirmation of a disconnected save.
#[derive(Debug, Clone)]
struct Watch {
    batch: Batch,
    label: String,
    kind: Kind,
    /// Sent assignments for connected outputs, or all of a disconnected-only
    /// request awaiting confirmation of the save.
    sent: BTreeMap<String, Assignment>,
    mode: WatchMode,
    /// Monitors that have not committed yet, with the revision of their
    /// accepted request (`None` until its `accepted` arrives).
    waiting: BTreeMap<String, Option<u64>>,
}

impl Watch {
    /// The revision `output` waits for, once accepted.
    fn revision(&self, output: &str) -> Option<u64> {
        self.waiting.get(output).copied().flatten()
    }

    fn applied(&self) -> Notice {
        Notice::Applied {
            kind: self.kind,
            label: self.label.clone(),
        }
    }
}

/// What the window says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// The window could not establish the fate of an accepted request.
    Unknown {
        /// The request's label.
        label: String,
    },
    /// The change is saved for monitors that are all disconnected: it
    /// applies when they come back; nothing runs on them now, so no
    /// «applied» will come.
    Deferred {
        /// The request's label.
        label: String,
    },
    /// Every monitor of the request reached the screen.
    Applied {
        /// What the request changed.
        kind: Kind,
        /// The request's label ("title → outputs", or the output).
        label: String,
    },
    /// The manager rolled back an accepted assignment of `output`.
    NotApplied {
        /// The monitor.
        output: String,
        /// The rejected wallpaper, when this window sent it.
        project: Option<PathBuf>,
        /// Its preset.
        preset: Option<PathBuf>,
        /// The manager's reason (`transaction.message`).
        message: String,
        /// `transaction.code`.
        code: Option<RejectedCode>,
    },
    /// The service cannot show the chosen wallpaper; the one before stays.
    NotFound {
        /// The monitor.
        output: String,
        /// The wallpaper as the settings file names it.
        wallpaper: Option<String>,
        /// Why it cannot be shown.
        why: Option<AbsentWallpaper>,
    },
    /// A change failed without a rollback. The event and status describe the cause.
    NotStarted {
        /// The monitor.
        output: String,
        /// The manager's reason.
        message: String,
        /// The transaction's code or `RecoveryRequired` from a status snapshot.
        code: Option<RejectedCode>,
    },
}

/// Accepted requests followed to their outcome.
#[derive(Debug, Clone, Default)]
pub struct Feedback {
    watches: Vec<Watch>,
    next: u64,
    early: VecDeque<Terminal>,
    // A failure shown from status may be followed by its `transaction` event.
    snapshot_failures: BTreeMap<String, u64>,
    // A rollback record can outlive the watch that reported it.
    reported_rejections: BTreeMap<String, u64>,
}

/// Terminal events waiting for a command reply on the other connection.
const EARLY_EVENTS: usize = 128;

#[derive(Debug, Clone)]
struct Terminal {
    output: String,
    phase: TransactionPhase,
    revision: u64,
    code: Option<RejectedCode>,
    // A rollback publishes its own revision. Match it to the attempted assignment.
    rollback: Option<(String, Option<PathBuf>)>,
}

impl Terminal {
    fn could_be_rollback(&self) -> bool {
        self.phase == TransactionPhase::Failed
            && !matches!(
                self.code,
                Some(RejectedCode::Superseded | RejectedCode::RecoveryRequired)
            )
    }

    fn matches(&self, sent: &Assignment, accepted: u64) -> bool {
        self.output == sent.output
            && (self.revision == accepted
                || (self.revision > accepted
                    && self.rollback.as_ref().is_some_and(|(project, preset)| {
                        Path::new(project) == sent.project && *preset == sent.preset
                    })))
    }

    fn is_failure_of(&self, sent: &Sent, revision: u64) -> bool {
        self.phase == TransactionPhase::Failed
            && sent
                .assignments
                .get(&self.output)
                .is_some_and(|assignment| self.matches(assignment, revision))
    }
}

/// Terminal failures from the subscription that ended while command replies were due.
#[derive(Debug)]
pub struct EarlyFailures(VecDeque<Terminal>);

impl EarlyFailures {
    /// Whether every monitor of this command already has a failure or was
    /// superseded. One failed monitor says nothing about the others.
    pub fn cover(&self, sent: &Sent, revision: u64) -> bool {
        sent.outputs().all(|output| {
            self.0
                .iter()
                .any(|event| &event.output == output && event.is_failure_of(sent, revision))
        })
    }
}

/// The `last_rejected` record of `output` in `status`.
fn record<'a>(status: Option<&'a Status>, output: &str) -> Option<&'a RejectedAssignment> {
    output_status(status, output)?.last_rejected.as_ref()
}

fn output_status<'a>(status: Option<&'a Status>, output: &str) -> Option<&'a OutputStatus> {
    status?.outputs.iter().find(|o| o.name == output)
}

fn confirms(candidate: Option<&Assignment>, sent: &Assignment) -> bool {
    candidate.is_some_and(|candidate| candidate == sent || candidate.clone().canonical() == *sent)
}

fn rejection_matches(record: &RejectedAssignment, sent: &Assignment, revision: u64) -> bool {
    record.revision >= revision
        && Path::new(&record.project) == sent.project
        && record.preset == sent.preset
}

impl Feedback {
    /// Starts watching an "Apply" or settings save to the connected `outputs`.
    /// An overlapping event or reconciliation watch is superseded once all
    /// command replies arrived. A watch with a reply still due or a missing
    /// command result continues to wait for its own outcome.
    pub fn begin(
        &mut self,
        label: String,
        kind: Kind,
        outputs: impl IntoIterator<Item = String>,
    ) -> Batch {
        let waiting: BTreeMap<String, Option<u64>> =
            outputs.into_iter().map(|output| (output, None)).collect();
        self.watches.retain(|watch| {
            matches!(watch.mode, WatchMode::AcceptedPending { .. })
                || watch.waiting.values().any(Option::is_none)
                || watch
                    .waiting
                    .keys()
                    .all(|output| !waiting.contains_key(output))
        });
        let batch = Batch(self.next);
        self.next += 1;
        self.watches.push(Watch {
            batch,
            label,
            kind,
            sent: BTreeMap::new(),
            mode: WatchMode::Events,
            waiting,
        });
        batch
    }

    /// One request of `batch` was refused or lost: the "Apply" will not be
    /// shown as a whole, its wait ends (the error says why).
    pub fn refused(&mut self, batch: Batch) {
        self.watches.retain(|w| w.batch != batch);
    }

    /// Records the `changed` reply to what was `wanted`. Each of the `touched`
    /// monitors ends in a `transaction`; the others have it already. What was
    /// asked for is in the `status` of the reply.
    pub fn changed_in(
        &mut self,
        batch: Batch,
        wanted: &Sent,
        touched: &[String],
        revision: u64,
        status: &Status,
    ) -> Vec<Notice> {
        // A monitor whose wallpaper is not found keeps the one before, so its
        // assignment is not what was asked for.
        let choice = self
            .watches
            .iter()
            .any(|watch| watch.batch == batch && watch.kind != Kind::Settings);
        let absent = |output: &String| {
            let output = output_status(Some(status), output).filter(|_| choice);
            output.and_then(|output| output.absent.clone())
        };
        let found = wanted.outputs().filter(|output| absent(output).is_none());
        let held = Sent::held(status, found.cloned());
        let holds = |output: &String| {
            let held = held.as_ref();
            held.is_some_and(|held| held.assignments.contains_key(output))
        };
        let mut notices: Vec<_> = wanted
            .outputs()
            .filter(|output| !holds(output))
            .map(|output| Notice::NotFound {
                output: output.clone(),
                wallpaper: output_status(Some(status), output)
                    .and_then(|output| output.wallpaper.clone()),
                why: absent(output),
            })
            .collect();
        let watch = self.watches.iter_mut().find(|watch| watch.batch == batch);
        let (Some(held), Some(watch)) = (&held, watch) else {
            self.refused(batch);
            return notices;
        };
        let waited = !watch.waiting.is_empty();
        watch
            .waiting
            .retain(|output, _| touched.contains(output) && holds(output));
        if waited && watch.waiting.is_empty() {
            notices.push(watch.applied());
            self.refused(batch);
            return notices;
        }
        notices.extend(self.accepted_in(batch, held, revision));
        notices
    }

    /// Records the `accepted` reply for `sent` at `revision`.
    /// A disconnected-only batch emits "saved until connected" unless
    /// a terminal failure already ended the request.
    /// A batch with connected monitors waits for each of them to commit.
    pub fn accepted_in(&mut self, batch: Batch, sent: &Sent, revision: u64) -> Vec<Notice> {
        let Some(at) = self.watches.iter().position(|w| w.batch == batch) else {
            return Vec::new();
        };
        if self.watches[at].waiting.is_empty() {
            if self.take_early_failure(sent, revision) {
                self.watches.remove(at);
                return Vec::new();
            }
            let watch = self.watches.remove(at);
            return vec![Notice::Deferred { label: watch.label }];
        }
        let watch = &mut self.watches[at];
        for (output, assignment) in &sent.assignments {
            if !watch.waiting.contains_key(output) {
                continue;
            }
            // In arrival order: a later commit cannot replace an early failure.
            if let Some(at_event) = self
                .early
                .iter()
                .position(|e| e.matches(assignment, revision))
            {
                let terminal = self.early.remove(at_event).map(|event| event.phase);
                if terminal == Some(TransactionPhase::Failed) {
                    // The failure was shown when the event arrived.
                    self.watches.remove(at);
                    return Vec::new();
                }
                watch.waiting.remove(output);
            } else {
                watch.waiting.insert(output.clone(), Some(revision));
                watch.sent.insert(output.clone(), assignment.clone());
            }
        }
        if watch.waiting.is_empty() {
            let notice = watch.applied();
            self.watches.remove(at);
            return vec![notice];
        }
        Vec::new()
    }

    /// Follows an accepted request whose result did not arrive.
    /// Terminal events and snapshots can settle the watch. A disconnected-only
    /// batch keeps its sent assignments until a snapshot confirms the save,
    /// shows a different assignment, or the deadline checks end the wait.
    pub fn accepted_pending_in(
        &mut self,
        batch: Batch,
        sent: &Sent,
        revision: u64,
        now: Instant,
    ) -> Vec<Notice> {
        let Some(at) = self.watches.iter().position(|watch| watch.batch == batch) else {
            return Vec::new();
        };
        let disconnected_only = self.watches[at].waiting.is_empty();
        if disconnected_only && self.take_early_failure(sent, revision) {
            self.watches.remove(at);
            return Vec::new();
        }
        let watch = &mut self.watches[at];
        watch.mode = WatchMode::AcceptedPending {
            revision,
            deadline: now + ACCEPTED_PENDING_LIMIT,
            rechecked: false,
        };
        if disconnected_only {
            watch.sent.clone_from(&sent.assignments);
            return Vec::new();
        }
        self.accepted_in(batch, sent, revision)
    }

    fn take_early_failure(&mut self, sent: &Sent, revision: u64) -> bool {
        let at = self
            .early
            .iter()
            .position(|event| event.is_failure_of(sent, revision));
        at.and_then(|at| self.early.remove(at)).is_some()
    }

    /// [`Self::begin`] and [`Self::accepted_in`] of a single request.
    pub fn accepted(
        &mut self,
        label: String,
        kind: Kind,
        sent: &Sent,
        revision: u64,
    ) -> Vec<Notice> {
        let batch = self.begin(label, kind, sent.outputs().cloned());
        self.accepted_in(batch, sent, revision)
    }

    /// Whether this batch still waits for the manager.
    pub fn is_waiting(&self, batch: Batch) -> bool {
        self.watches.iter().any(|watch| watch.batch == batch)
    }

    /// Whether to show progress after a missing command result. An already
    /// reported failure may belong to this watch at a rollback revision that
    /// the current status has yet to reach.
    pub fn should_show_progress(&self, batch: Batch, status: Option<&Status>) -> bool {
        self.watches.iter().any(|watch| {
            watch.batch == batch
                && !self.early.iter().any(|event| {
                    event.could_be_rollback()
                        && event.rollback.is_none()
                        && watch
                            .revision(&event.output)
                            .is_some_and(|revision| event.revision > revision)
                        && status.is_none_or(|status| status.revision < event.revision)
                })
        })
    }

    /// Whether a batch of this kind still waits after a missing result.
    pub fn has_accepted_pending(&self, kind: Kind) -> bool {
        self.watches.iter().any(|watch| {
            watch.kind == kind && matches!(watch.mode, WatchMode::AcceptedPending { .. })
        })
    }

    /// When to request a fresh snapshot for this batch, if still pending.
    pub fn pending_deadline(&self, batch: Batch) -> Option<Instant> {
        match self.watches.iter().find(|watch| watch.batch == batch)?.mode {
            WatchMode::AcceptedPending { deadline, .. } => Some(deadline),
            _ => None,
        }
    }

    /// Reconciles a due batch with the freshly requested status, if available.
    /// A visible revision can still be activating. It gets one more interval
    /// to report an outcome before the watch ends.
    pub fn expire(&mut self, batch: Batch, now: Instant, status: Option<&Status>) -> Vec<Notice> {
        if self
            .pending_deadline(batch)
            .is_none_or(|deadline| now < deadline)
        {
            return Vec::new();
        }
        let mut notices = status.map_or_else(Vec::new, |status| self.snapshot(status));
        let Some(at) = self.watches.iter().position(|watch| watch.batch == batch) else {
            return notices;
        };
        let watch = &mut self.watches[at];
        if let WatchMode::AcceptedPending {
            revision,
            deadline,
            rechecked,
        } = &mut watch.mode
        {
            if !*rechecked && status.is_some_and(|status| status.revision >= *revision) {
                *deadline = now + ACCEPTED_PENDING_LIMIT;
                *rechecked = true;
            } else {
                let watch = self.watches.remove(at);
                notices.push(Notice::Unknown { label: watch.label });
            }
        }
        notices
    }

    /// A lost subscription event can be reconciled from the following status snapshots.
    pub fn lagged(&mut self) {
        for watch in &mut self.watches {
            if watch.mode == WatchMode::Events {
                watch.mode = WatchMode::Reconcile;
            }
        }
    }

    /// Without a reply, the first status that has the change says with which
    /// settings the wallpaper was asked for.
    fn learn_what_was_asked(&mut self, status: &Status) {
        for watch in &mut self.watches {
            let WatchMode::AcceptedPending { revision, .. } = watch.mode else {
                continue;
            };
            if status.revision < revision {
                continue;
            }
            for (output, wanted) in &mut watch.sent {
                let desired = output_status(Some(status), output).and_then(|o| o.desired.as_ref());
                if let Some(desired) = desired
                    && (&desired.project, &desired.preset) == (&wanted.project, &wanted.preset)
                {
                    *wanted = desired.clone().canonical();
                }
            }
        }
    }

    /// Matches previously reported failures to their rollback records.
    /// Also reconciles outcomes after `lagged` or a missing command result.
    /// For connected monitors, matching active assignments confirm success at
    /// the accepted revision. A later matching snapshot leaves success ambiguous.
    /// Matching `last_rejected`, `Failed` or `RecoveryRequired` still report failure.
    /// For a disconnected-only pending save, every desired assignment must match
    /// at or after the accepted revision. Superseded watches end quietly.
    pub fn snapshot(&mut self, status: &Status) -> Vec<Notice> {
        self.learn_what_was_asked(status);
        // Rollback records can carry a new revision and only name the project
        // and preset. Prefer the closest accepted revision, including an exact
        // match, when two requests could both account for one record.
        let rejection_owners: BTreeMap<_, _> = status
            .outputs
            .iter()
            .filter_map(|output| {
                let record = output.last_rejected.as_ref()?;
                let (_, batch) = self
                    .watches
                    .iter()
                    .filter_map(|watch| {
                        let revision = watch.revision(&output.name)?;
                        let sent = watch.sent.get(&output.name)?;
                        (revision <= status.revision && rejection_matches(record, sent, revision))
                            .then_some((revision, watch.batch))
                    })
                    .max_by_key(|(revision, _)| *revision)?;
                Some((output.name.as_str(), batch))
            })
            .collect();
        let mut notices = Vec::new();
        self.watches.retain_mut(|watch| {
            let reconcile = watch.mode != WatchMode::Events;
            if watch.waiting.is_empty() {
                let WatchMode::AcceptedPending { revision, .. } = watch.mode else {
                    return true;
                };
                if status.revision < revision {
                    return true;
                }
                let mut all_confirmed = true;
                for (output, sent) in &watch.sent {
                    let desired =
                        output_status(Some(status), output).and_then(|o| o.desired.as_ref());
                    if desired.is_none() {
                        // Without a desired assignment the save remains unconfirmed.
                        all_confirmed = false;
                    } else if !confirms(desired, sent) {
                        return false;
                    }
                }
                if all_confirmed {
                    notices.push(Notice::Deferred {
                        label: watch.label.clone(),
                    });
                }
                return !all_confirmed;
            }
            let mut done = Vec::new();
            let mut ambiguous = false;
            for (output, revision) in &watch.waiting {
                let Some(revision) = *revision else {
                    continue;
                };
                if status.revision < revision {
                    continue;
                }
                let Some(sent) = watch.sent.get(output) else {
                    continue;
                };
                let Some(o) = output_status(Some(status), output) else {
                    if reconcile {
                        return false;
                    }
                    continue;
                };
                if let Some(r) = o
                    .last_rejected
                    .as_ref()
                    .filter(|r| rejection_matches(r, sent, revision))
                {
                    if self.reported_rejections.get(output) == Some(&r.revision) {
                        return false;
                    }
                    // An unmatched failure was already shown. The record
                    // identifies its request now, even for an ordinary `accepted`.
                    if let Some(at) = self.early.iter().position(|event| {
                        event.output == *output
                            && event.revision == r.revision
                            && event.could_be_rollback()
                    }) {
                        self.early.remove(at);
                        self.reported_rejections.insert(output.clone(), r.revision);
                        return false;
                    }
                    if reconcile {
                        if rejection_owners.get(output.as_str()) == Some(&watch.batch) {
                            self.reported_rejections.insert(output.clone(), r.revision);
                            notices.push(Notice::NotApplied {
                                output: output.clone(),
                                project: Some(sent.project.clone()),
                                preset: sent.preset.clone(),
                                message: r.message.clone(),
                                code: Some(r.code),
                            });
                        }
                        return false;
                    }
                }
                if !reconcile {
                    continue;
                }
                // A stopped output can keep the accepted desired assignment.
                if !o.enabled {
                    return false;
                }
                match o.stage {
                    Stage::Active if confirms(o.confirmed.as_ref(), sent) => {
                        if status.revision == revision {
                            done.push(output.clone());
                        } else {
                            ambiguous = true;
                        }
                    }
                    // The outcome is still open: it shows, or the manager gives up.
                    Stage::Failed
                        if crate::model::restarts_itself(o)
                            && confirms(o.desired.as_ref(), sent) => {}
                    _ if crate::model::failed(o) && confirms(o.desired.as_ref(), sent) => {
                        self.snapshot_failures.insert(output.clone(), revision);
                        notices.push(Notice::NotStarted {
                            output: output.clone(),
                            message: o
                                .last_failure
                                .as_ref()
                                .and_then(|p| p.message.clone())
                                .unwrap_or_default(),
                            code: (o.stage == Stage::RecoveryRequired)
                                .then_some(RejectedCode::RecoveryRequired),
                        });
                        return false;
                    }
                    Stage::WaitingForOutput if !o.connected => return false,
                    _ if !confirms(o.desired.as_ref(), sent) => return false,
                    _ => {}
                }
            }
            if ambiguous {
                return false;
            }
            for output in done {
                watch.waiting.remove(&output);
            }
            if watch.waiting.is_empty() {
                notices.push(watch.applied());
                return false;
            }
            true
        });
        notices
    }

    /// A `transaction` event.
    pub fn transaction(&mut self, status: Option<&Status>, event: Transaction<'_>) -> Vec<Notice> {
        let output = event.output;
        let rolled_back = record(status, output).filter(|r| {
            !matches!(
                event.code,
                Some(RejectedCode::Superseded | RejectedCode::RecoveryRequired)
            ) && r.revision >= event.revision
        });
        let terminal = Terminal {
            output: output.to_owned(),
            phase: event.phase,
            revision: event.revision,
            code: event.code,
            rollback: rolled_back
                .filter(|r| event.phase == TransactionPhase::Failed && r.revision == event.revision)
                .map(|r| (r.project.clone(), r.preset.clone())),
        };
        let ours = |watch: &Watch| {
            let revision = match watch.mode {
                WatchMode::AcceptedPending { revision, .. }
                    if event.phase == TransactionPhase::Failed && watch.waiting.is_empty() =>
                {
                    Some(revision)
                }
                _ => watch.revision(output),
            };
            revision
                .zip(watch.sent.get(output))
                .is_some_and(|(revision, sent)| terminal.matches(sent, revision))
        };
        match event.phase {
            TransactionPhase::Committed => {
                let mut notices = Vec::new();
                let mut taken = false;
                self.watches.retain_mut(|watch| {
                    if !ours(watch) {
                        return true;
                    }
                    taken = true;
                    watch.waiting.remove(output);
                    if watch.waiting.is_empty() {
                        notices.push(watch.applied());
                        return false;
                    }
                    true
                });
                if !taken {
                    self.keep_early(terminal);
                }
                notices
            }
            TransactionPhase::Failed => {
                if self.reported_rejections.get(output) == Some(&event.revision) {
                    return Vec::new();
                }
                if self.snapshot_failures.get(output) == Some(&event.revision) {
                    self.snapshot_failures.remove(output);
                    return Vec::new();
                }
                // A rollback has a record in the status published just before
                // the event (decision `protocol/status-published-before-reply`).
                // The failed request will not commit: it says nothing more,
                // and a later `committed` of the restored assignment is not
                // its success.
                let mut sent = None;
                self.watches.retain_mut(|watch| {
                    let hit = ours(watch);
                    if hit && sent.is_none() {
                        sent = watch.sent.remove(output);
                    }
                    !hit
                });
                if sent.is_none() {
                    self.keep_early(terminal);
                }
                // A newer accepted change took over: the window says nothing,
                // also when the event comes before `accepted` (the early
                // queue ends the watch without a notice).
                if event.code == Some(RejectedCode::Superseded) {
                    return Vec::new();
                }
                let message = event.message.unwrap_or_default().to_owned();
                if rolled_back.is_none() {
                    return vec![Notice::NotStarted {
                        output: output.to_owned(),
                        message,
                        code: event.code,
                    }];
                }
                if rolled_back.is_some_and(|record| record.revision == event.revision) {
                    self.reported_rejections
                        .insert(output.to_owned(), event.revision);
                }
                let (project, preset) = sent.map_or((None, None), |a| (Some(a.project), a.preset));
                vec![Notice::NotApplied {
                    output: output.to_owned(),
                    project,
                    preset,
                    message,
                    code: event.code,
                }]
            }
            TransactionPhase::Offered => Vec::new(),
        }
    }

    fn keep_early(&mut self, terminal: Terminal) {
        if self.early.len() == EARLY_EVENTS {
            self.early.pop_front();
        }
        self.early.push_back(terminal);
    }

    /// Preserves unmatched failures for late replies to commands of this subscription.
    pub fn take_early_failures(&mut self) -> EarlyFailures {
        self.early
            .retain(|event| event.phase == TransactionPhase::Failed);
        EarlyFailures(std::mem::take(&mut self.early))
    }

    /// Ends watches because the next subscription may be to a different manager.
    /// Returns an `Unknown` notice for each missing command result.
    pub fn disconnected(&mut self) -> Vec<Notice> {
        self.early.clear();
        self.snapshot_failures.clear();
        self.reported_rejections.clear();
        self.watches
            .drain(..)
            .filter(|watch| matches!(watch.mode, WatchMode::AcceptedPending { .. }))
            .map(|watch| Notice::Unknown { label: watch.label })
            .collect()
    }
}

/// The fields of a `transaction` event.
#[derive(Debug, Clone, Copy)]
pub struct Transaction<'a> {
    pub output: &'a str,
    pub phase: TransactionPhase,
    pub revision: u64,
    pub message: Option<&'a str>,
    /// `failed`: why (`activation-failed`, `activation-timeout`, …).
    pub code: Option<RejectedCode>,
}

/// The banner form of a [`Notice::NotApplied`], for the toast: the wallpaper
/// this window sent, else the one the status record of the monitor names
/// (empty when neither is known yet); the text by the event's `code`, else by
/// the record's, else as `activation-failed` (what a `failed` event means).
/// The output's last failure can supply a more specific activation failure.
pub fn rejection(
    status: Option<&Status>,
    output: &str,
    project: Option<&Path>,
    preset: Option<&Path>,
    message: &str,
    code: Option<RejectedCode>,
) -> Rejection {
    let entry = output_status(status, output);
    let record = entry.and_then(|o| o.last_rejected.as_ref());
    let cause = entry
        .and_then(|o| o.last_failure.as_ref())
        .map(|problem| &problem.code);
    let code = code
        .or(record.map(|r| r.code))
        .unwrap_or(RejectedCode::ActivationFailed);
    let (project, preset) = match (project, record) {
        (Some(project), _) => (project.to_path_buf(), preset.map(Path::to_path_buf)),
        (None, Some(record)) => (PathBuf::from(&record.project), record.preset.clone()),
        (None, None) => (PathBuf::new(), None),
    };
    Rejection {
        output: output.to_owned(),
        project,
        preset,
        key: rejected::key(code, cause),
        message: message.to_owned(),
        revision: record.map_or(0, |r| r.revision),
    }
}

#[cfg(test)]
mod tests {
    use wlr_control::protocol::{
        Assignment, OutputStatus, Problem, ProblemCode, RejectedAssignment,
    };

    use super::*;
    use crate::rejected::RejectedKey;

    const CANDIDATE_EXITED: &str = "candidate root exited before its generation was committed";

    fn output(name: &str) -> OutputStatus {
        OutputStatus {
            name: name.into(),
            stage: Stage::Active,
            enabled: true,
            desired: Some(Assignment::new(name, "/w/old")),
            ..Default::default()
        }
    }

    /// eDP-1, HDMI-A-1 and DP-2 showing /w/old.
    fn desk() -> Status {
        Status {
            revision: 10,
            outputs: vec![output("eDP-1"), output("HDMI-A-1"), output("DP-2")],
            ..crate::test_support::empty_status()
        }
    }

    fn to(output: &str, project: &str) -> Sent {
        to_all(&[output], project)
    }

    /// `project` for every one of `outputs`.
    fn to_all(outputs: &[&str], project: &str) -> Sent {
        let assignments: Vec<_> = outputs
            .iter()
            .map(|output| Assignment::new(*output, project))
            .collect();
        Sent::wanted(&assignments)
    }

    fn event<'a>(
        output: &'a str,
        phase: TransactionPhase,
        revision: u64,
        message: Option<&'a str>,
    ) -> Transaction<'a> {
        Transaction {
            output,
            phase,
            revision,
            message,
            code: None,
        }
    }

    const LABEL: &str = "Knight → eDP-1, HDMI-A-1";

    fn applied() -> Notice {
        Notice::Applied {
            kind: Kind::Wallpaper,
            label: LABEL.into(),
        }
    }

    /// What the window says, step by step.
    #[derive(Default)]
    struct Window {
        feedback: Feedback,
        notices: Vec<Notice>,
    }

    impl Window {
        /// One "Apply" of `project` to `outputs`: one request, accepted at
        /// `revision`.
        fn apply(&mut self, outputs: &[&str], project: &str, revision: u64) -> Batch {
            let batch = self.begin(outputs);
            self.accepted_in(batch, &to_all(outputs, project), revision);
            batch
        }
        fn begin(&mut self, outputs: &[&str]) -> Batch {
            self.feedback.begin(
                LABEL.into(),
                Kind::Wallpaper,
                outputs.iter().map(|o| (*o).to_owned()),
            )
        }
        fn accepted_in(&mut self, batch: Batch, sent: &Sent, revision: u64) {
            let notices = self.feedback.accepted_in(batch, sent, revision);
            self.notices.extend(notices);
        }
        fn accepted_pending(&mut self, batch: Batch, sent: &Sent, revision: u64, now: Instant) {
            let notices = self
                .feedback
                .accepted_pending_in(batch, sent, revision, now);
            self.notices.extend(notices);
        }
        fn transaction(&mut self, status: &Status, event: Transaction<'_>) {
            let notices = self.feedback.transaction(Some(status), event);
            self.notices.extend(notices);
        }
    }

    /// Only disconnected monitors in the command: nothing to wait for, and
    /// no «applied» on `accepted` — «applies when connected».
    #[test]
    fn only_disconnected_monitors_never_say_applied() {
        for kind in [Kind::Wallpaper, Kind::Settings] {
            let mut window = Window::default();
            let batch = window.feedback.begin(LABEL.into(), kind, Vec::new());
            window.accepted_in(batch, &to("DP-9", "/w/new"), 11);
            assert_eq!(
                window.notices,
                [Notice::Deferred {
                    label: LABEL.into()
                }],
                "{kind:?}"
            );
        }
    }

    #[test]
    fn early_failure_ends_a_disconnected_only_apply_for_either_reply() {
        let now = Instant::now();
        let st = desk();
        let request = to("HDMI-A-1", "/w/new");
        for pending in [false, true] {
            for code in [RejectedCode::Superseded, RejectedCode::ActivationFailed] {
                let mut window = Window::default();
                let batch = window.begin(&[]);
                window.transaction(
                    &st,
                    Transaction {
                        code: Some(code),
                        ..event("HDMI-A-1", TransactionPhase::Failed, 11, Some("failed"))
                    },
                );
                if pending {
                    window.accepted_pending(batch, &request, 11, now);
                } else {
                    window.accepted_in(batch, &request, 11);
                }

                assert!(
                    !window.feedback.is_waiting(batch),
                    "pending={pending}, {code:?}"
                );
                assert!(
                    window
                        .feedback
                        .expire(batch, now + ACCEPTED_PENDING_LIMIT, None)
                        .is_empty()
                );
                if code == RejectedCode::Superseded {
                    assert!(window.notices.is_empty());
                } else {
                    assert_eq!(
                        window.notices,
                        [Notice::NotStarted {
                            output: "HDMI-A-1".into(),
                            message: "failed".into(),
                            code: Some(code),
                        }]
                    );
                }
            }
        }
    }

    #[test]
    fn accepted_without_committed_says_nothing() {
        let mut window = Window::default();
        window.apply(&["eDP-1"], "/w/new", 11);
        assert_eq!(window.notices, [], "accepted is saved, not shown");
    }

    #[test]
    fn disconnected_apply_defers_only_after_a_snapshot_confirms_the_save() {
        let mut window = Window::default();
        let batch = window.begin(&[]);
        window.accepted_pending(batch, &to("DP-9", "/w/new"), 11, Instant::now());
        assert!(window.notices.is_empty(), "the save is still unconfirmed");
        assert!(window.feedback.has_accepted_pending(Kind::Wallpaper));
        assert!(window.feedback.is_waiting(batch));

        let mut status = Status {
            revision: 10,
            outputs: vec![OutputStatus {
                connected: false,
                stage: Stage::WaitingForOutput,
                ..output("DP-9")
            }],
            ..crate::test_support::empty_status()
        };
        assert!(window.feedback.snapshot(&status).is_empty());
        assert!(window.feedback.has_accepted_pending(Kind::Wallpaper));
        assert!(window.feedback.is_waiting(batch));

        status.revision = 11;
        status.outputs[0].desired = Some(Assignment::new("DP-9", "/w/new"));
        assert_eq!(
            window.feedback.snapshot(&status),
            [Notice::Deferred {
                label: LABEL.into()
            }]
        );
        assert!(!window.feedback.is_waiting(batch));
        assert!(!window.feedback.has_accepted_pending(Kind::Wallpaper));
        assert!(window.feedback.snapshot(&status).is_empty());
    }

    #[test]
    fn disconnected_apply_without_a_confirming_snapshot_ends_unknown() {
        let mut window = Window::default();
        let batch = window.begin(&[]);
        let now = Instant::now();
        window.accepted_pending(batch, &to("DP-9", "/w/new"), 11, now);

        assert_eq!(
            window
                .feedback
                .expire(batch, now + ACCEPTED_PENDING_LIMIT, None),
            [Notice::Unknown {
                label: LABEL.into()
            }]
        );
        assert!(!window.feedback.is_waiting(batch));
        assert!(!window.feedback.has_accepted_pending(Kind::Wallpaper));
    }

    fn active_dp1_status(revision: u64, project: &str) -> Status {
        let assignment = Assignment::new("DP-1", project);
        Status {
            revision,
            outputs: vec![OutputStatus {
                name: "DP-1".into(),
                connected: true,
                enabled: true,
                stage: Stage::Active,
                desired: Some(assignment.clone()),
                confirmed: Some(assignment),
                ..OutputStatus::default()
            }],
            ..crate::test_support::empty_status()
        }
    }

    #[test]
    fn refused_settings_save_leaves_pending_apply_waiting_for_its_own_outcome() {
        let mut window = Window::default();
        let apply = window.begin(&["DP-1"]);
        window.accepted_pending(apply, &to("DP-1", "/w/new"), 11, Instant::now());
        let settings = window
            .feedback
            .begin("DP-1".into(), Kind::Settings, ["DP-1".into()]);
        window.feedback.refused(settings);

        assert!(!window.feedback.is_waiting(settings));
        assert!(window.feedback.has_accepted_pending(Kind::Wallpaper));
        assert!(window.feedback.is_waiting(apply));

        let superseded = active_dp1_status(12, "/w/other");
        assert!(window.feedback.snapshot(&superseded).is_empty());
        assert!(!window.feedback.is_waiting(apply));
        assert!(!window.feedback.has_accepted_pending(Kind::Wallpaper));
    }

    #[test]
    fn overlapping_settings_save_keeps_apply_whose_reply_is_in_flight() {
        let mut window = Window::default();
        let apply = window.begin(&["DP-1"]);
        let settings = window
            .feedback
            .begin("DP-1".into(), Kind::Settings, ["DP-1".into()]);

        window.accepted_pending(apply, &to("DP-1", "/w/new"), 11, Instant::now());
        assert!(window.feedback.has_accepted_pending(Kind::Wallpaper));
        window.transaction(
            &desk(),
            event("DP-1", TransactionPhase::Committed, 11, None),
        );
        assert_eq!(window.notices, [applied()]);
        assert!(!window.feedback.is_waiting(apply));
        assert!(window.feedback.is_waiting(settings));
    }

    #[test]
    fn pending_apply_ends_quietly_when_a_later_client_restores_its_wallpaper() {
        let mut window = Window::default();
        let batch = window.begin(&["DP-1"]);
        window.accepted_pending(batch, &to("DP-1", "/w/a"), 11, Instant::now());
        assert!(window.feedback.is_waiting(batch));

        // Another client saved /w/b at 12 and /w/a again at 13.
        let restored = active_dp1_status(13, "/w/a");
        assert!(window.feedback.snapshot(&restored).is_empty());
        assert!(!window.feedback.is_waiting(batch));
    }

    #[test]
    fn lagged_apply_ends_quietly_when_a_later_client_restores_its_wallpaper() {
        let mut window = Window::default();
        let batch = window.begin(&["DP-1"]);
        window.feedback.lagged();
        window.accepted_in(batch, &to("DP-1", "/w/a"), 11);
        assert!(window.feedback.is_waiting(batch));

        // Another client saved /w/b at 12 and /w/a again at 13.
        let restored = active_dp1_status(13, "/w/a");
        assert!(window.feedback.snapshot(&restored).is_empty());
        assert!(!window.feedback.is_waiting(batch));
    }

    #[test]
    fn accepted_pending_apply_waits_for_committed() {
        let outputs = ["eDP-1", "HDMI-A-1"];
        let st = desk();
        let request = to_all(&outputs, "/w/new");
        let first = event("eDP-1", TransactionPhase::Committed, 11, None);
        let second = event("HDMI-A-1", TransactionPhase::Committed, 11, None);
        for first_commit_is_early in [false, true] {
            let mut window = Window::default();
            let batch = window.begin(&outputs);
            if first_commit_is_early {
                window.transaction(&st, first);
            }
            window.accepted_pending(batch, &request, 11, Instant::now());
            assert!(window.feedback.is_waiting(batch));

            if !first_commit_is_early {
                window.transaction(&st, first);
            }
            assert!(window.feedback.is_waiting(batch));
            assert!(window.notices.is_empty());
            window.transaction(&st, second);
            assert!(!window.feedback.is_waiting(batch));
            assert_eq!(window.notices, [applied()]);
        }
    }

    #[test]
    fn accepted_pending_apply_with_failed_event_says_not_applied() {
        let outputs = ["eDP-1", "HDMI-A-1"];
        let mut window = Window::default();
        let batch = window.begin(&outputs);
        let st = rolled("HDMI-A-1", 12);
        window.accepted_pending(batch, &to_all(&outputs, "/w/new"), 11, Instant::now());
        window.transaction(
            &st,
            event(
                "HDMI-A-1",
                TransactionPhase::Failed,
                12,
                Some(CANDIDATE_EXITED),
            ),
        );
        window.transaction(
            &st,
            event("HDMI-A-1", TransactionPhase::Committed, 12, None),
        );
        assert!(!window.feedback.is_waiting(batch));
        assert_eq!(
            window.notices,
            [Notice::NotApplied {
                output: "HDMI-A-1".into(),
                project: Some("/w/new".into()),
                preset: None,
                message: CANDIDATE_EXITED.into(),
                code: None,
            }]
        );
    }

    #[test]
    fn accepted_pending_apply_settles_from_snapshot() {
        let mut window = Window::default();
        let batch = window.begin(&["eDP-1"]);
        let request = to("eDP-1", "/w/new");
        let now = Instant::now();
        window.accepted_pending(batch, &request, 11, now);

        let mut st = desk();
        assert!(window.feedback.snapshot(&st).is_empty());
        assert!(
            window.feedback.is_waiting(batch),
            "snapshot predates acceptance"
        );

        st.revision = 11;
        st.outputs[0].desired = Some(Assignment::new("eDP-1", "/w/new"));
        assert!(window.feedback.snapshot(&st).is_empty());
        assert!(
            window.feedback.is_waiting(batch),
            "desired is still unconfirmed"
        );
        st.outputs[0].confirmed = Some(Assignment::new("eDP-1", "/w/new"));
        assert_eq!(window.feedback.snapshot(&st), [applied()]);
        assert!(!window.feedback.is_waiting(batch));

        let batch = window.begin(&["eDP-1"]);
        window.accepted_pending(batch, &request, 12, now);
        st.revision = 13;
        st.outputs[0].desired = Some(Assignment::new("eDP-1", "/w/other"));
        st.outputs[0].confirmed = Some(Assignment::new("eDP-1", "/w/other"));
        assert!(window.feedback.snapshot(&st).is_empty());
        assert!(
            !window.feedback.is_waiting(batch),
            "superseded by the snapshot"
        );
    }

    #[test]
    fn accepted_pending_without_visible_revision_ends_unknown_at_deadline() {
        let mut window = Window::default();
        let batch = window.begin(&["eDP-1"]);
        let now = Instant::now();
        window.accepted_pending(batch, &to("eDP-1", "/w/new"), 11, now);
        let deadline = now + ACCEPTED_PENDING_LIMIT;
        let st = desk();

        assert_eq!(window.feedback.pending_deadline(batch), Some(deadline));
        assert!(
            window
                .feedback
                .expire(batch, deadline - Duration::from_millis(1), Some(&st))
                .is_empty()
        );
        assert!(window.feedback.is_waiting(batch));

        assert_eq!(
            window.feedback.expire(batch, deadline, Some(&st)),
            [Notice::Unknown {
                label: LABEL.into()
            }]
        );
        assert!(!window.feedback.is_waiting(batch));
        assert!(
            window
                .feedback
                .expire(batch, deadline, Some(&st))
                .is_empty()
        );
    }

    #[test]
    fn disconnect_ends_accepted_pending_before_a_reused_revision_can_confirm_it() {
        let mut window = Window::default();
        let batch = window.begin(&["DP-1"]);
        let now = Instant::now();
        window.accepted_pending(batch, &to("DP-1", "/w/new"), 11, now);

        assert_eq!(
            window.feedback.disconnected(),
            [Notice::Unknown {
                label: LABEL.into()
            }]
        );
        assert!(!window.feedback.is_waiting(batch));
        assert!(!window.feedback.has_accepted_pending(Kind::Wallpaper));
        assert!(window.feedback.pending_deadline(batch).is_none());
        let restarted = active_dp1_status(11, "/w/new");
        assert!(window.feedback.snapshot(&restarted).is_empty());
        window.transaction(
            &restarted,
            event("DP-1", TransactionPhase::Committed, 11, None),
        );
        assert!(window.notices.is_empty());
        assert!(
            window
                .feedback
                .expire(batch, now + ACCEPTED_PENDING_LIMIT, None)
                .is_empty()
        );
    }

    #[test]
    fn accepted_pending_settled_by_fresh_status_at_deadline() {
        let mut window = Window::default();
        let batch = window.begin(&["eDP-1"]);
        let now = Instant::now();
        window.accepted_pending(batch, &to("eDP-1", "/w/new"), 11, now);
        let mut st = desk();
        st.revision = 11;
        st.outputs[0].connected = true;
        st.outputs[0].desired = Some(Assignment::new("eDP-1", "/w/new"));
        st.outputs[0].confirmed = st.outputs[0].desired.clone();

        assert_eq!(
            window
                .feedback
                .expire(batch, now + ACCEPTED_PENDING_LIMIT, Some(&st)),
            [applied()]
        );
        assert!(!window.feedback.is_waiting(batch));
    }

    #[test]
    fn accepted_pending_stopped_output_ends_quietly() {
        let mut window = Window::default();
        let batch = window.begin(&["eDP-1"]);
        window.accepted_pending(batch, &to("eDP-1", "/w/new"), 11, Instant::now());
        let mut st = desk();
        st.revision = 11;
        st.outputs[0].connected = true;
        st.outputs[0].desired = Some(Assignment::new("eDP-1", "/w/new"));
        st.outputs[0].stage = Stage::Stopped;
        st.outputs[0].enabled = false;

        assert!(window.feedback.snapshot(&st).is_empty());
        assert!(!window.feedback.is_waiting(batch));
    }

    #[test]
    fn accepted_pending_waiting_candidate_on_connected_output_keeps_waiting() {
        let mut window = Window::default();
        let batch = window.begin(&["eDP-1"]);
        let now = Instant::now();
        window.accepted_pending(batch, &to("eDP-1", "/w/new"), 11, now);
        let mut st = desk();
        st.revision = 11;
        st.outputs[0].desired = Some(Assignment::new("eDP-1", "/w/new"));
        st.outputs[0].stage = Stage::WaitingForOutput;
        st.outputs[0].connected = true;

        assert!(window.feedback.snapshot(&st).is_empty());
        assert!(window.feedback.is_waiting(batch));

        st.outputs[0].connected = false;
        assert!(window.feedback.snapshot(&st).is_empty());
        assert!(!window.feedback.is_waiting(batch));
    }

    #[test]
    fn accepted_pending_visible_without_outcome_ends_at_second_check() {
        let mut window = Window::default();
        let batch = window.begin(&["eDP-1"]);
        let now = Instant::now();
        window.accepted_pending(batch, &to("eDP-1", "/w/new"), 11, now);
        let mut st = desk();
        st.revision = 11;
        st.outputs[0].desired = Some(Assignment::new("eDP-1", "/w/new"));
        st.outputs[0].stage = Stage::WaitingForOutput;
        st.outputs[0].connected = true;

        let first_check = now + ACCEPTED_PENDING_LIMIT;
        assert!(
            window
                .feedback
                .expire(batch, first_check, Some(&st))
                .is_empty()
        );
        assert!(window.feedback.is_waiting(batch));

        let second_check = first_check + ACCEPTED_PENDING_LIMIT;
        assert_eq!(window.feedback.pending_deadline(batch), Some(second_check));
        assert_eq!(
            window.feedback.expire(batch, second_check, Some(&st)),
            [Notice::Unknown {
                label: LABEL.into()
            }]
        );
        assert!(!window.feedback.is_waiting(batch));
    }

    #[test]
    fn accepted_pending_snapshot_failure_is_shown_once() {
        let mut window = Window::default();
        let batch = window.begin(&["eDP-1"]);
        window.accepted_pending(batch, &to("eDP-1", "/w/new"), 11, Instant::now());

        let mut st = rolled("eDP-1", 12);
        st.revision = 12;
        let notices = window.feedback.snapshot(&st);
        assert!(matches!(notices.as_slice(), [Notice::NotApplied { .. }]));
        assert!(!window.feedback.is_waiting(batch));
        window.transaction(
            &st,
            event(
                "eDP-1",
                TransactionPhase::Failed,
                12,
                Some(CANDIDATE_EXITED),
            ),
        );
        assert!(window.notices.is_empty());
    }

    /// One "Apply" to two monitors is one change (one revision R)
    /// with a `transaction` per output: one "applied", only after both
    /// monitors committed with a revision ≥ R, whatever the manager made of
    /// them.
    #[test]
    fn one_apply_to_two_monitors_says_applied_once_after_both() {
        let mut window = Window::default();
        let st = desk();
        window.apply(&["eDP-1", "HDMI-A-1"], "/w/new", 11);
        // Ignore commits for different monitors and earlier revisions.
        window.transaction(&st, event("DP-2", TransactionPhase::Committed, 12, None));
        window.transaction(
            &st,
            event("HDMI-A-1", TransactionPhase::Committed, 10, None),
        );
        window.transaction(&st, event("eDP-1", TransactionPhase::Committed, 11, None));
        assert_eq!(window.notices, [], "HDMI-A-1 has not committed yet");
        window.transaction(
            &st,
            event("HDMI-A-1", TransactionPhase::Committed, 11, None),
        );
        assert_eq!(window.notices, [applied()]);
    }

    /// The same command on A and B: `failed` of B says B's refusal (its
    /// text), and no "applied" comes even after A committed.
    #[test]
    fn a_failed_output_of_one_command_says_its_refusal_and_no_applied() {
        let mut window = Window::default();
        let st = rolled("HDMI-A-1", 12);
        window.apply(&["eDP-1", "HDMI-A-1"], "/w/new", 11);
        window.transaction(&st, event("eDP-1", TransactionPhase::Committed, 11, None));
        window.transaction(
            &st,
            event(
                "HDMI-A-1",
                TransactionPhase::Failed,
                12,
                Some(CANDIDATE_EXITED),
            ),
        );
        assert_eq!(
            window.notices,
            [Notice::NotApplied {
                output: "HDMI-A-1".into(),
                project: Some("/w/new".into()),
                preset: None,
                message: CANDIDATE_EXITED.into(),
                code: None,
            }]
        );
    }

    /// A disconnected monitor in the command is not waited for: nothing
    /// runs on it until it comes back.
    #[test]
    fn a_disconnected_output_in_the_command_is_not_waited_for() {
        let mut window = Window::default();
        let st = desk();
        let batch = window.begin(&["eDP-1"]);
        window.accepted_in(batch, &to_all(&["eDP-1", "DP-9"], "/w/new"), 11);
        window.transaction(&st, event("eDP-1", TransactionPhase::Committed, 11, None));
        assert_eq!(window.notices, [applied()]);
    }

    #[test]
    fn the_second_request_of_a_batch_on_its_way_holds_the_notice() {
        let mut window = Window::default();
        let st = desk();
        let batch = window.begin(&["eDP-1", "HDMI-A-1"]);
        window.accepted_in(batch, &to("eDP-1", "/w/new"), 11);
        window.transaction(&st, event("eDP-1", TransactionPhase::Committed, 11, None));
        assert_eq!(window.notices, [], "HDMI-A-1 is not accepted yet");
        // Its commit comes before its `accepted`.
        window.transaction(
            &st,
            event("HDMI-A-1", TransactionPhase::Committed, 12, None),
        );
        window.accepted_in(batch, &to("HDMI-A-1", "/w/new"), 12);
        assert_eq!(window.notices, [applied()]);
    }

    #[test]
    fn a_refused_request_ends_the_batch_silently() {
        let mut window = Window::default();
        let st = desk();
        let batch = window.begin(&["eDP-1", "HDMI-A-1"]);
        window.accepted_in(batch, &to("eDP-1", "/w/new"), 11);
        window.feedback.refused(batch);
        window.transaction(&st, event("eDP-1", TransactionPhase::Committed, 11, None));
        assert_eq!(window.notices, []);
    }

    #[test]
    fn a_rolled_back_change_says_only_not_applied() {
        let mut window = Window::default();
        let st = rolled("eDP-1", 12);
        window.apply(&["eDP-1"], "/w/new", 11);
        window.transaction(
            &st,
            event(
                "eDP-1",
                TransactionPhase::Failed,
                12,
                Some(CANDIDATE_EXITED),
            ),
        );
        assert_eq!(
            window.notices,
            [Notice::NotApplied {
                output: "eDP-1".into(),
                project: Some("/w/new".into()),
                preset: None,
                message: CANDIDATE_EXITED.into(),
                code: None,
            }]
        );
        // The relaunched previous wallpaper commits again: not the rejected
        // wallpaper's success.
        window.transaction(&st, event("eDP-1", TransactionPhase::Committed, 12, None));
        assert_eq!(window.notices.len(), 1);
    }

    #[test]
    fn rollback_reports_one_outcome_in_every_delivery_order() {
        #[derive(Clone, Copy, Debug)]
        enum Delivery {
            Failed,
            Done,
            Status,
        }
        use Delivery::{Done, Failed, Status};

        let old = desk();
        let mut rollback = rolled("eDP-1", 12);
        rollback.revision = 12;
        let request = to("eDP-1", "/w/new");
        let failure = Transaction {
            code: Some(RejectedCode::ActivationFailed),
            ..event(
                "eDP-1",
                TransactionPhase::Failed,
                12,
                Some(CANDIDATE_EXITED),
            )
        };
        for pending in [true, false] {
            for (order, rollback_known_at_failure) in [
                ([Failed, Done, Status], false),
                ([Failed, Status, Done], false),
                ([Done, Failed, Status], false),
                ([Done, Status, Failed], true),
                ([Status, Failed, Done], true),
                ([Status, Done, Failed], true),
            ] {
                let mut window = Window::default();
                let batch = window.begin(&["eDP-1"]);
                let mut current = &old;
                for delivery in order {
                    match delivery {
                        Failed => window.transaction(current, failure),
                        Done => {
                            if pending {
                                window.accepted_pending(batch, &request, 11, Instant::now());
                            } else {
                                window.accepted_in(batch, &request, 11);
                            }
                            window.notices.extend(window.feedback.snapshot(current));
                            if pending && !window.notices.is_empty() {
                                assert!(
                                    !window.feedback.should_show_progress(batch, Some(current)),
                                    "progress after the outcome in {order:?}"
                                );
                            }
                        }
                        Status => {
                            current = &rollback;
                            window.notices.extend(window.feedback.snapshot(current));
                        }
                    }
                }
                assert!(
                    matches!(window.notices.as_slice(), [Notice::NotApplied { .. }])
                        || (!rollback_known_at_failure
                            && matches!(window.notices.as_slice(), [Notice::NotStarted { .. }])),
                    "pending={pending}, order={order:?}: {:?}",
                    window.notices
                );
                assert!(
                    !window.feedback.is_waiting(batch),
                    "pending={pending}, order={order:?}"
                );
            }
        }
    }

    #[test]
    fn a_failed_event_reads_as_the_monitor_banner() {
        let notice = Feedback::default().transaction(
            Some(&rolled("eDP-1", 12)),
            event(
                "eDP-1",
                TransactionPhase::Failed,
                12,
                Some(CANDIDATE_EXITED),
            ),
        );
        let [
            Notice::NotApplied {
                output,
                project,
                preset,
                message,
                ..
            },
        ] = notice.as_slice()
        else {
            panic!("one notice: {notice:?}");
        };
        let banner = rejection(
            Some(&desk()),
            output,
            project.as_deref(),
            preset.as_deref(),
            message,
            None,
        );
        assert_eq!(banner.output, "eDP-1");
        assert_eq!(banner.key, RejectedKey::ActivationFailed);
        assert_eq!(banner.message, CANDIDATE_EXITED);
        // Another client's assignment: the wallpaper comes from the record.
        let mut st = desk();
        st.outputs[0].last_rejected = Some(RejectedAssignment {
            project: "/w/other".into(),
            code: RejectedCode::ActivationTimeout,
            message: "timeout".into(),
            ..record_of(12, RejectedCode::ActivationTimeout)
        });
        let banner = rejection(Some(&st), output, None, None, "timeout", None);
        assert_eq!(banner.project, PathBuf::from("/w/other"));
        assert_eq!(banner.key, RejectedKey::ActivationTimeout);
    }

    #[test]
    fn a_failed_event_uses_the_last_failure_of_its_own_monitor() {
        let mut st = desk();
        st.outputs[0].last_failure = Some(Problem::bare(ProblemCode::ScriptWorkerMissing));
        let project = Some(Path::new("/w/new"));
        let message = "scene property modules require an explicit --script-worker";
        let banner = rejection(Some(&st), "eDP-1", project, None, message, None);
        assert_eq!(banner.key, RejectedKey::ScriptWorkerMissing);
        let banner = rejection(Some(&st), "HDMI-A-1", project, None, message, None);
        assert_eq!(banner.key, RejectedKey::ActivationFailed);
    }

    #[test]
    fn committed_before_accepted_says_applied() {
        let mut window = Window::default();
        let st = desk();
        window.transaction(&st, event("eDP-1", TransactionPhase::Committed, 11, None));
        assert_eq!(window.notices, []);
        window.apply(&["eDP-1"], "/w/new", 11);
        assert_eq!(window.notices, [applied()]);
        // An older commit of the monitor is not this request's.
        let mut window = Window::default();
        window.transaction(&st, event("eDP-1", TransactionPhase::Committed, 10, None));
        window.apply(&["eDP-1"], "/w/new", 11);
        assert_eq!(window.notices, []);
    }

    #[test]
    fn failed_before_accepted_says_not_applied_once() {
        let mut window = Window::default();
        let st = rolled("eDP-1", 12);
        window.transaction(
            &st,
            event(
                "eDP-1",
                TransactionPhase::Failed,
                12,
                Some(CANDIDATE_EXITED),
            ),
        );
        // An unrelated commit arrives before the reply too.
        window.transaction(&st, event("eDP-1", TransactionPhase::Committed, 13, None));
        window.apply(&["eDP-1"], "/w/new", 11);
        assert!(window.feedback.watches.is_empty());
        assert_eq!(
            window.notices,
            [Notice::NotApplied {
                output: "eDP-1".into(),
                project: None,
                preset: None,
                message: CANDIDATE_EXITED.into(),
                code: None,
            }]
        );
    }

    /// Supersession ends the watch quietly in either socket order (не запускался).
    #[test]
    fn superseded_ends_the_watch_without_a_notice() {
        for early in [false, true] {
            let mut window = Window::default();
            let st = desk();
            let batch = window.begin(&["eDP-1"]);
            let request = to("eDP-1", "/w/first");
            if !early {
                window.accepted_in(batch, &request, 11);
            }
            window.transaction(
                &st,
                Transaction {
                    code: Some(RejectedCode::Superseded),
                    ..event("eDP-1", TransactionPhase::Failed, 11, Some("superseded"))
                },
            );
            // The second change can finish before the first reply is read.
            window.transaction(&st, event("eDP-1", TransactionPhase::Committed, 12, None));
            if early {
                window.accepted_in(batch, &request, 11);
            }
            assert!(window.feedback.watches.is_empty(), "early: {early}");
            assert!(window.notices.is_empty(), "early: {early}");

            window.apply(&["eDP-1"], "/w/second", 12);
            assert_eq!(window.notices, [applied()], "early: {early}");
        }
    }

    #[test]
    fn the_early_event_queue_is_bounded() {
        let mut feedback = Feedback::default();
        for n in 0..(EARLY_EVENTS as u64 + 8) {
            let name = format!("OUT-{n}");
            feedback.transaction(None, event(&name, TransactionPhase::Committed, n, None));
        }
        assert_eq!(feedback.early.len(), EARLY_EVENTS);
        assert_ne!(feedback.early.front().unwrap().output, "OUT-0");
    }

    fn terminal() -> Window {
        Window::default()
    }

    /// The desk with a rollback of `output` saved at `revision` (published
    /// before its `failed` event).
    fn rolled(output: &str, revision: u64) -> Status {
        let mut st = desk();
        if let Some(o) = st.outputs.iter_mut().find(|o| o.name == output) {
            o.last_rejected = Some(RejectedAssignment {
                target: wlr_control::protocol::Target::Output(output.into()),
                ..record_of(revision, RejectedCode::ActivationFailed)
            });
        }
        st
    }

    fn record_of(revision: u64, code: RejectedCode) -> RejectedAssignment {
        RejectedAssignment {
            target: wlr_control::protocol::Target::Output("eDP-1".into()),
            project: "/w/new".into(),
            preset: None,
            code,
            message: CANDIDATE_EXITED.into(),
            revision,
            since_ms: 0,
        }
    }

    #[test]
    fn a_settings_change_on_two_monitors_says_applied_after_both() {
        let mut window = terminal();
        let sent = to_all(&["eDP-1", "HDMI-A-1"], "/w/old");
        let notices = window
            .feedback
            .accepted("eDP-1, HDMI-A-1".into(), Kind::Settings, &sent, 11);
        assert_eq!(notices, []);
        window.transaction(
            &desk(),
            event("eDP-1", TransactionPhase::Committed, 11, None),
        );
        assert_eq!(window.notices, [], "HDMI-A-1 is not shown yet");
        window.transaction(
            &desk(),
            event("HDMI-A-1", TransactionPhase::Committed, 11, None),
        );
        assert_eq!(
            window.notices,
            [Notice::Applied {
                kind: Kind::Settings,
                label: "eDP-1, HDMI-A-1".into()
            }]
        );
    }

    #[test]
    fn the_failed_code_comes_from_the_event() {
        let mut feedback = Feedback::default();
        let notices = feedback.transaction(
            Some(&rolled("eDP-1", 12)),
            Transaction {
                code: Some(RejectedCode::ActivationTimeout),
                ..event("eDP-1", TransactionPhase::Failed, 12, Some("timeout"))
            },
        );
        let [
            Notice::NotApplied {
                output,
                code,
                message,
                ..
            },
        ] = notices.as_slice()
        else {
            panic!("{notices:?}");
        };
        // No status record yet: the event alone names the cause.
        let banner = rejection(Some(&desk()), output, None, None, message, *code);
        assert_eq!(banner.key, RejectedKey::ActivationTimeout);
    }

    #[test]
    fn a_failed_without_a_rollback_says_did_not_start() {
        let mut window = terminal();
        window.apply(&["eDP-1"], "/w/new", 11);
        // Current revision, no `last_rejected`: nothing to roll back to.
        window.transaction(
            &desk(),
            event("eDP-1", TransactionPhase::Failed, 11, Some("no display")),
        );
        assert_eq!(
            window.notices,
            [Notice::NotStarted {
                output: "eDP-1".into(),
                message: "no display".into(),
                code: None,
            }]
        );
        // With the record in the status published before it: a rollback.
        let mut window = terminal();
        let mut st = desk();
        st.outputs[0].last_rejected = Some(record_of(12, RejectedCode::ActivationFailed));
        window.apply(&["eDP-1"], "/w/new", 11);
        window.transaction(
            &st,
            event(
                "eDP-1",
                TransactionPhase::Failed,
                12,
                Some(CANDIDATE_EXITED),
            ),
        );
        assert!(matches!(window.notices[..], [Notice::NotApplied { .. }]));
    }

    #[test]
    fn a_recovery_required_failure_preserves_its_code_for_the_notice() {
        let mut window = terminal();
        window.transaction(
            &desk(),
            Transaction {
                code: Some(RejectedCode::RecoveryRequired),
                ..event("eDP-1", TransactionPhase::Failed, 11, None)
            },
        );
        assert_eq!(
            window.notices,
            [Notice::NotStarted {
                output: "eDP-1".into(),
                message: String::new(),
                code: Some(RejectedCode::RecoveryRequired),
            }]
        );
    }

    #[test]
    fn after_lagged_recovery_required_closes_the_wait_with_its_code() {
        let mut window = terminal();
        let batch = window.apply(&["eDP-1"], "/w/new", 11);
        assert!(window.feedback.is_waiting(batch));
        window.feedback.lagged();

        let message = "display process cleanup is unconfirmed";
        let mut st = desk();
        st.revision = 11;
        let output = &mut st.outputs[0];
        output.stage = Stage::RecoveryRequired;
        output.desired = Some(Assignment::new("eDP-1", "/w/new"));
        output.last_failure = Some(Problem::new(ProblemCode::CleanupUnconfirmed, message));

        assert_eq!(
            window.feedback.snapshot(&st),
            [Notice::NotStarted {
                output: "eDP-1".into(),
                message: message.into(),
                code: Some(RejectedCode::RecoveryRequired),
            }]
        );
        assert!(!window.feedback.is_waiting(batch));
        assert!(window.feedback.snapshot(&st).is_empty());
    }

    #[test]
    fn a_failed_start_that_is_repeated_keeps_the_wait_open() {
        use wlr_control::protocol::RestartState;
        let mut window = terminal();
        let batch = window.apply(&["eDP-1"], "/w/new", 11);
        window.feedback.lagged();
        let mut st = desk();
        st.revision = 11;
        st.outputs[0].connected = true;
        st.outputs[0].stage = Stage::Failed;
        st.outputs[0].desired = Some(Assignment::new("eDP-1", "/w/new"));
        for state in [RestartState::Retiring, RestartState::Waiting] {
            st.outputs[0].process = Some(crate::test_support::restarting(state));
            assert_eq!(window.feedback.snapshot(&st), []);
            assert!(window.feedback.is_waiting(batch), "{state:?}");
        }
        // The manager gives up: the limit, or a process it cannot be sure of.
        for (stage, state) in [
            (Stage::RecoveryRequired, RestartState::Exhausted),
            (Stage::RecoveryRequired, RestartState::Blocked),
            (Stage::Failed, RestartState::Blocked),
            (Stage::Stopped, RestartState::Blocked),
        ] {
            let mut window = terminal();
            let batch = window.apply(&["eDP-1"], "/w/new", 11);
            window.feedback.lagged();
            st.outputs[0].stage = Stage::Failed;
            st.outputs[0].process = Some(crate::test_support::restarting(RestartState::Retiring));
            assert_eq!(window.feedback.snapshot(&st), []);
            st.outputs[0].stage = stage;
            st.outputs[0].process = Some(crate::test_support::restarting(state));
            assert!(matches!(
                window.feedback.snapshot(&st)[..],
                [Notice::NotStarted { .. }]
            ));
            assert!(!window.feedback.is_waiting(batch), "{stage:?} {state:?}");
        }
    }

    #[test]
    fn after_lagged_a_record_at_or_after_r_is_not_applied() {
        let mut window = terminal();
        window.apply(&["eDP-1"], "/w/new", 11);
        window.feedback.lagged();
        let mut st = desk();
        st.revision = 11;
        // Still preparing the new wallpaper; an older record is about an
        // earlier change.
        st.outputs[0].desired = Some(Assignment::new("eDP-1", "/w/new"));
        st.outputs[0].stage = Stage::Preparing;
        st.outputs[0].last_rejected = Some(record_of(10, RejectedCode::ActivationFailed));
        assert_eq!(window.feedback.snapshot(&st), []);
        // Rolled back: the old wallpaper is desired again, the record is newer.
        st.revision = 12;
        st.outputs[0].desired = Some(Assignment::new("eDP-1", "/w/old"));
        st.outputs[0].stage = Stage::Active;
        st.outputs[0].last_rejected = Some(record_of(12, RejectedCode::ActivationTimeout));
        assert_eq!(
            window.feedback.snapshot(&st),
            [Notice::NotApplied {
                output: "eDP-1".into(),
                project: Some("/w/new".into()),
                preset: None,
                message: CANDIDATE_EXITED.into(),
                code: Some(RejectedCode::ActivationTimeout),
            }]
        );
    }

    #[test]
    fn one_rollback_after_lagged_settles_apply_and_settings_once() {
        for rollback_revision in [12, 13] {
            let mut window = terminal();
            let request = to("eDP-1", "/w/new");
            let apply = window.begin(&["eDP-1"]);
            window.accepted_pending(apply, &request, 11, Instant::now());
            let settings = window
                .feedback
                .begin("eDP-1".into(), Kind::Settings, ["eDP-1".into()]);
            window.accepted_in(settings, &request, 12);
            window.feedback.lagged();

            let mut st = rolled("eDP-1", rollback_revision);
            st.revision = rollback_revision;
            window.notices.extend(window.feedback.snapshot(&st));
            assert!(matches!(
                window.notices.as_slice(),
                [Notice::NotApplied { .. }]
            ));
            assert!(!window.feedback.is_waiting(apply));
            assert!(!window.feedback.is_waiting(settings));

            window.transaction(
                &st,
                event(
                    "eDP-1",
                    TransactionPhase::Failed,
                    rollback_revision,
                    Some(CANDIDATE_EXITED),
                ),
            );
            assert!(window.feedback.snapshot(&st).is_empty());
            assert_eq!(window.notices.len(), 1);
        }
    }

    #[test]
    fn a_rollback_belongs_to_the_closest_accepted_revision() {
        let mut window = terminal();
        let request = to("eDP-1", "/w/new");
        let apply = window.begin(&["eDP-1"]);
        window.accepted_pending(apply, &request, 11, Instant::now());
        window.feedback.lagged();
        let settings = window
            .feedback
            .begin("eDP-1".into(), Kind::Settings, ["eDP-1".into()]);
        window.accepted_in(settings, &request, 12);

        let mut st = rolled("eDP-1", 13);
        st.revision = 13;
        assert!(window.feedback.snapshot(&st).is_empty());
        assert!(!window.feedback.is_waiting(apply));
        assert!(window.feedback.is_waiting(settings));
        window.transaction(
            &st,
            event(
                "eDP-1",
                TransactionPhase::Failed,
                13,
                Some(CANDIDATE_EXITED),
            ),
        );
        assert!(matches!(
            window.notices.as_slice(),
            [Notice::NotApplied { .. }]
        ));
        assert!(!window.feedback.is_waiting(settings));
    }

    #[test]
    fn after_lagged_recovery_required_says_did_not_start_and_ends_the_watch() {
        let mut window = terminal();
        let batch = window.apply(&["eDP-1"], "/w/new", 11);
        window.feedback.lagged();
        let mut st = desk();
        st.revision = 11;
        let output = &mut st.outputs[0];
        output.desired = Some(Assignment::new("eDP-1", "/w/new"));
        output.stage = Stage::RecoveryRequired;
        output.last_rejected = Some(record_of(10, RejectedCode::ActivationFailed));

        assert_eq!(
            window.feedback.snapshot(&st),
            [Notice::NotStarted {
                output: "eDP-1".into(),
                message: String::new(),
                code: Some(RejectedCode::RecoveryRequired),
            }]
        );
        assert!(!window.feedback.is_waiting(batch));
    }

    #[test]
    fn after_lagged_an_older_snapshot_cannot_confirm_the_request() {
        let mut window = terminal();
        window.apply(&["eDP-1", "HDMI-A-1"], "/w/new", 11);
        window.feedback.lagged();
        let mut st = desk();
        for output in &mut st.outputs[..2] {
            let shown = Assignment {
                fps: Some(Assignment::DEFAULT_FPS),
                ..Assignment::new(&output.name, "/w/new")
            };
            output.desired = Some(shown.clone());
            output.confirmed = Some(shown);
        }
        assert_eq!(window.feedback.snapshot(&st), [], "status revision 10");
        st.revision = 11;
        st.outputs[1].stage = Stage::Preparing;
        assert_eq!(window.feedback.snapshot(&st), [], "still preparing");
        st.outputs[1].stage = Stage::Active;
        assert_eq!(window.feedback.snapshot(&st), [applied()]);
    }

    #[test]
    fn after_lagged_the_old_preset_does_not_confirm_the_new_one() {
        let mut window = terminal();
        let mut st = desk();
        let out = &mut st.outputs[0];
        let mut sent = Assignment::new(&out.name, "/w/same");
        sent.preset = Some("/w/new-preset".into());
        out.desired = Some(sent.clone());
        out.confirmed = Some(Assignment {
            preset: Some("/w/old-preset".into()),
            ..sent.clone()
        });
        let request = Sent::wanted([&sent]);
        let batch = window.begin(&["eDP-1"]);
        window.feedback.lagged(); // the snapshot may arrive before the command reply
        st.revision = 11;
        assert_eq!(window.feedback.snapshot(&st), []);
        window.accepted_in(batch, &request, 11);
        assert_eq!(window.feedback.snapshot(&st), []);
        assert!(window.feedback.is_waiting(batch));
        st.outputs[0].confirmed = Some(sent);
        assert_eq!(window.feedback.snapshot(&st), [applied()]);
    }

    #[test]
    fn a_later_commit_on_the_same_monitor_does_not_complete_an_earlier_request() {
        let mut window = terminal();
        let batch = window.begin(&["eDP-1"]);
        window.transaction(
            &desk(),
            event("eDP-1", TransactionPhase::Committed, 12, None),
        );
        window.accepted_in(batch, &to("eDP-1", "/w/new"), 11);
        assert_eq!(window.notices, []);
        assert!(window.feedback.is_waiting(batch));
        window.transaction(
            &desk(),
            event("eDP-1", TransactionPhase::Committed, 11, None),
        );
        assert_eq!(window.notices, [applied()]);
    }

    #[test]
    fn a_newer_request_supersedes_the_watch_of_the_same_monitor() {
        let mut window = Window::default();
        window.apply(&["eDP-1"], "/w/first", 11);
        window.apply(&["eDP-1"], "/w/second", 12);
        window.transaction(
            &desk(),
            event("eDP-1", TransactionPhase::Committed, 12, None),
        );
        assert_eq!(window.notices, [applied()], "one notice, for the second");
    }

    /// The reply was lost after the save. The wallpaper has a speed of its own in
    /// the settings file, which the window did not ask for: it is ours all the same.
    #[test]
    fn a_lost_reply_is_made_up_with_the_settings_of_the_wallpaper() {
        let mut window = Window::default();
        let batch = window.begin(&["eDP-1"]);
        window.accepted_pending(batch, &to("eDP-1", "/w/new"), 11, Instant::now());
        let mut st = desk();
        st.revision = 11;
        let own = Assignment {
            playback_rate: crate::playback::field_of(150),
            ..Assignment::new("eDP-1", "/w/new")
        };
        st.outputs[0].desired = Some(own.clone());
        st.outputs[0].confirmed = Some(own);
        assert_eq!(window.feedback.snapshot(&st), [applied()]);
        assert!(!window.feedback.is_waiting(batch));
    }
}
