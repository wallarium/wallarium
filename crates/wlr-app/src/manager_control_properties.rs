//! Previews of property values (`preview-properties`, `revert-preview`) over the
//! manager's property entry points (`manager_properties.rs`), and their coalescing
//! in front of the queue. What is saved is changed by `change`.
//!
//! * A preview sends values to running workers without saving them.
//!   [`Previews`] merges consecutive previews of the same output set by
//!   name and answers replaced requests `superseded`.
//! * Worker results become `property-applied` events.

use std::{
    collections::{BTreeMap, HashMap},
    os::unix::net::UnixStream,
    sync::mpsc::TrySendError,
    sync::{Arc, Mutex},
    time::Instant,
};

use anyhow::{Context, Result};
use wlr_content::{AppliedNote, ApplyOutcome, PropertyRejection, RejectionCode};
use wlr_control::protocol;

use super::super::properties::PropertyPreview;
use super::{
    ControlConn, ControlSender, ErrorCode, Event, Incoming, Peer, Queued, Refusal, Reply,
    ReplyKind, Server, WRITE_WAIT, refuse_busy, write_error, write_reply,
};
use crate::config;

type StoreValues = BTreeMap<String, wlr_content::PropertyValue>;

impl ControlConn<'_> {
    /// Sends a property result to the requesting peer.
    fn property(
        &mut self,
        outcome: protocol::PropertyOutcome,
        revisions: BTreeMap<String, u64>,
    ) -> Result<()> {
        let (stream, id) = self.peer()?;
        write_reply(
            Peer::release(stream),
            id,
            Reply::Property { outcome, revisions },
        )
    }
}

impl Server {
    /// Shows `values` on every output of the set, or on none. A preview goes to each
    /// process once: an output of a Shared process shows it on all of the process's
    /// monitors (transition 3 of decision `shared/auto-topology`).
    fn preview(
        &mut self,
        conn: &mut ControlConn<'_>,
        outputs: &protocol::OutputSet,
        values: &BTreeMap<String, protocol::PropertyValue>,
    ) -> Result<()> {
        let subjects = self.property_subjects(outputs)?;
        let values = store_values(values.clone());
        for subject in &subjects {
            self.validate_property_values(&subject.output, &values)?
                .map_err(rejected)?;
        }
        let revisions = self.preview_set(&subjects, &values)?;
        conn.property(protocol::PropertyOutcome::Applied, revisions)
    }

    /// Takes the previews of the set back.
    pub(super) fn revert_preview(
        &mut self,
        conn: &mut ControlConn<'_>,
        outputs: &protocol::OutputSet,
    ) -> Result<()> {
        let subjects = self.property_subjects(outputs)?;
        self.restore_set_previews(conn, &subjects)
    }

    fn property_subjects(&self, outputs: &protocol::OutputSet) -> Result<Vec<PropertySubject>> {
        let outputs = outputs.as_slice().iter();
        outputs
            .map(|output| self.property_subject(output))
            .collect()
    }

    /// Plans every worker's preview before sending to any of them.
    fn preview_set(
        &mut self,
        subjects: &[PropertySubject],
        values: &StoreValues,
    ) -> Result<BTreeMap<String, u64>> {
        let workers = property_workers(subjects);
        let mut plans = Vec::with_capacity(workers.len());
        for (key, subject) in workers {
            let output = &subject.output;
            let plan = if subject.group.is_some() {
                self.plan_group_preview(&key, output, values)?
            } else {
                self.plan_separate_preview(output, values)?
                    .map_err(rejected)?
            };
            plans.push((key, plan));
        }
        let mut revisions = BTreeMap::new();
        for (key, plan) in plans {
            self.send_previews(&key, plan, &mut revisions)?;
        }
        Ok(revisions)
    }

    /// Plans the live changes, including any preview returning to a saved value.
    fn plan_group_preview(
        &self,
        key: &str,
        output: &str,
        values: &StoreValues,
    ) -> Result<PropertyPreview> {
        let current = self
            .desired
            .get(output)
            .context("Shared process output without assignment")?;
        let mut next = current.clone();
        next.properties.extend(values.clone());
        let mut changes = super::super::group_runtime::transitions::live_property_changes(
            current, &next,
        )?
        .ok_or_else(|| {
            rejected(PropertyRejection::new(
                RejectionCode::NotSupported,
                "these values need a new preparation of the wallpaper; commit instead of preview",
            ))
        })?;
        anyhow::ensure!(
            self.group_running(key),
            Refusal::new(
                ErrorCode::PropertyRejected,
                format!(
                    "the Shared process of output {output} has no running wallpaper to preview on"
                )
            )
        );
        changes.extend(
            values
                .iter()
                .filter(|(name, value)| {
                    current.properties.get(*name) == Some(*value) && self.is_previewed(key, name)
                })
                .map(|(name, value)| (name.clone(), value.clone())),
        );
        self.plan_preview(output, changes)
    }

    /// Shows the saved values again, once per worker.
    fn restore_set_previews(
        &mut self,
        conn: &mut ControlConn<'_>,
        subjects: &[PropertySubject],
    ) -> Result<()> {
        let mut revisions = BTreeMap::new();
        for (key, subject) in property_workers(subjects) {
            self.restore_previewed(&key, &subject.output, &mut revisions)?;
        }
        conn.property(protocol::PropertyOutcome::Applied, revisions)
    }

    /// Runs one coalesced preview and answers its latest waiter.
    pub(super) fn run_preview(&mut self, pending: PendingPreview) {
        let PendingPreview {
            outputs,
            values,
            stream,
            id,
        } = pending;
        if stream.set_write_timeout(Some(WRITE_WAIT)).is_err() {
            return;
        }
        let mut conn = ControlConn::with_kind(Peer::release(&stream), id, ReplyKind::Property);
        if let Err(error) = self.preview(&mut conn, &outputs, &values) {
            conn.fail(&error, self.uncertain);
        }
    }

    /// Resolves the output: `unknown-output` when it has no saved assignment.
    /// An output in a Shared process carries the process's internal group
    /// key: its properties go to that process (decision `shared/auto-topology`,
    /// transition 3).
    fn property_subject(&self, output: &str) -> Result<PropertySubject> {
        anyhow::ensure!(
            self.desired.contains_key(output),
            Refusal::new(
                ErrorCode::UnknownOutput,
                format!("no assignment for output {output}"),
            )
        );
        Ok(PropertySubject {
            output: output.to_owned(),
            group: self.desired_group_of(output),
        })
    }
}

/// An addressed output and the Shared process it belongs to, if any.
struct PropertySubject {
    output: String,
    group: Option<String>,
}

/// One representative output for each worker addressed by the command.
fn property_workers(subjects: &[PropertySubject]) -> BTreeMap<String, &PropertySubject> {
    let mut workers = BTreeMap::new();
    for subject in subjects {
        let key = match &subject.group {
            Some(group) => format!("@shared:{group}"),
            None => subject.output.clone(),
        };
        workers.entry(key).or_insert(subject);
    }
    workers
}

/// A `property-rejected` refusal carrying the rejection code.
fn rejected(rejection: PropertyRejection) -> anyhow::Error {
    let mut refusal = Refusal::new(ErrorCode::PropertyRejected, rejection.message);
    refusal.rejection = Some(rejection_code(rejection.code));
    refusal.into()
}

fn rejection_code(code: RejectionCode) -> protocol::RejectionCode {
    match code {
        RejectionCode::UnknownProperty => protocol::RejectionCode::UnknownProperty,
        RejectionCode::TypeMismatch => protocol::RejectionCode::TypeMismatch,
        RejectionCode::OutOfRange => protocol::RejectionCode::OutOfRange,
        RejectionCode::NoSuchOption => protocol::RejectionCode::NoSuchOption,
        RejectionCode::UnknownPreset => protocol::RejectionCode::UnknownPreset,
        RejectionCode::NotSupported => protocol::RejectionCode::NotSupported,
    }
}

fn store_values(values: BTreeMap<String, protocol::PropertyValue>) -> StoreValues {
    values
        .into_iter()
        .map(|(name, value)| (name, config::property_from_wire(value)))
        .collect()
}

/// The `property-applied` event of `output` for a worker's result. `sent` is
/// the value and preview flag the manager remembered for that revision.
pub(in super::super) fn property_applied(
    output: &str,
    result: &super::super::properties::WorkerPropertyResult,
    sent: Option<(&wlr_content::PropertyValue, bool)>,
) -> Result<Event> {
    let outcome = match &result.outcome {
        ApplyOutcome::Applied { note } => protocol::LiveOutcome::Applied {
            note: note.map(|AppliedNote::NoConsumer| protocol::AppliedNote::NoConsumer),
        },
        ApplyOutcome::Rejected { reason } => protocol::LiveOutcome::Rejected {
            code: rejection_code(reason.code),
            message: reason.message.clone(),
        },
        ApplyOutcome::NeedsReprepare => protocol::LiveOutcome::NeedsReprepare {},
    };
    let value = sent.map(|(value, _)| config::property_to_wire(value));
    let target = protocol::Target::Output(output.to_owned());
    Ok(Event::PropertyApplied {
        target,
        revision: result.revision,
        name: result.name.clone(),
        value,
        preview: sent.is_some_and(|(_, preview)| preview),
        outcome,
    })
}

// ---------------------------------------------------------------------------
// Preview coalescing.

/// Previews waiting for dispatch, with only the queue tail open for merging.
///
/// Consecutive previews of the same set merge by name, regardless of output
/// order. A queued command or a different set seals the tail under the same
/// lock: even disjoint output sets can address the same Shared worker.
/// Every pending entry has a marker in the bounded queue.
#[derive(Default)]
pub(in super::super) struct Previews {
    state: Mutex<PreviewState>,
}

#[derive(Default)]
struct PreviewState {
    next: u64,
    open: Option<u64>,
    pending: HashMap<u64, PendingPreview>,
}

/// Merged values of one output set and its most recent waiter.
pub(in super::super) struct PendingPreview {
    pub(in super::super) outputs: protocol::OutputSet,
    pub(in super::super) values: BTreeMap<String, protocol::PropertyValue>,
    pub(in super::super) stream: UnixStream,
    pub(in super::super) id: u64,
}

impl Previews {
    fn lock(&self) -> std::sync::MutexGuard<'_, PreviewState> {
        self.state
            .lock()
            .expect("preview holders never panic while holding the lock")
    }

    /// Queues a preview of `outputs` or merges it into the open one.
    pub(in super::super) fn coalesce(
        self: &Arc<Self>,
        stream: UnixStream,
        id: u64,
        outputs: protocol::OutputSet,
        values: BTreeMap<String, protocol::PropertyValue>,
        queue: &ControlSender,
    ) {
        let mut names: Vec<String> = outputs.into();
        names.sort_unstable();
        let outputs =
            protocol::OutputSet::new(names).expect("sorting preserves a valid output set");
        let mut state = self.lock();
        let open = state.open;
        if let Some(pending) = open
            .and_then(|ticket| state.pending.get_mut(&ticket))
            .filter(|pending| pending.outputs == outputs)
        {
            pending.values.extend(values);
            let replaced = std::mem::replace(&mut pending.stream, stream);
            let replaced_id = std::mem::replace(&mut pending.id, id);
            drop(state);
            let _ = write_reply(
                Peer::release(&replaced),
                replaced_id,
                Reply::Property {
                    outcome: protocol::PropertyOutcome::Superseded,
                    revisions: BTreeMap::new(),
                },
            );
            return;
        }
        let marker_stream = match stream.try_clone() {
            Ok(clone) => clone,
            Err(error) => {
                drop(state);
                write_error(
                    Peer::release(&stream),
                    Some(id),
                    protocol::ErrorBody::new(ErrorCode::Internal, format!("socket clone: {error}")),
                );
                return;
            }
        };
        state.next += 1;
        let ticket = state.next;
        let queued = Queued {
            stream: marker_stream,
            since: Instant::now(),
            incoming: Incoming::Preview {
                previews: Arc::clone(self),
                ticket,
            },
        };
        if queue.try_send(queued).is_err() {
            drop(state);
            refuse_busy(
                Peer::release(&stream),
                id,
                "manager busy: control queue is full",
            );
            return;
        }
        // Dispatch takes the same lock before looking up the marker's ticket.
        state.open = Some(ticket);
        state.pending.insert(
            ticket,
            PendingPreview {
                outputs,
                values,
                stream,
                id,
            },
        );
    }

    /// Removes the entry of `ticket` for execution or refusal.
    pub(in super::super) fn take(&self, ticket: u64) -> Option<PendingPreview> {
        let mut state = self.lock();
        let pending = state.pending.remove(&ticket)?;
        if state.open == Some(ticket) {
            state.open = None;
        }
        Some(pending)
    }

    /// Removes the entry of `ticket` and returns only its waiter.
    pub(in super::super) fn take_waiter(&self, ticket: u64) -> Option<(UnixStream, u64)> {
        self.take(ticket)
            .map(|pending| (pending.stream, pending.id))
    }

    /// Seals open previews and queues an ordinary command in one lock scope.
    /// Returns the command to its caller if the queue is full.
    pub(in super::super) fn enqueue(
        &self,
        queue: &ControlSender,
        queued: Queued,
    ) -> Option<Queued> {
        let mut state = self.lock();
        state.open = None;
        match queue.try_send(queued) {
            Err(TrySendError::Full(queued)) => Some(queued),
            Ok(()) | Err(TrySendError::Disconnected(_)) => None,
        }
    }
}
