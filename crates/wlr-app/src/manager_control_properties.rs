//! Property commands: `set-property`, `select-preset`,
//! `reset-properties`, `revert-preview` over the manager's property entry
//! points (`manager_properties.rs`), and the coalescing of previews in front
//! of the queue.
//!
//! * **Commit** validates and routes every value before the offer. In place:
//!   offer/accept, one Store write, each value sent to the running worker
//!   (`applied` with the sent revisions). Otherwise the saved assignment with
//!   the values is applied through the ordinary `apply` transaction
//!   (`reprepared`). A preset always takes the transaction.
//! * **Reset** removes user values and takes the commit path: the running
//!   wallpaper gets the preset or default value in place (`applied`), or the
//!   saved assignment without them is applied (`reprepared`).
//! * **Preview** sends values to running workers without saving them.
//!   [`Previews`] merges consecutive previews of the same output set by
//!   name and answers replaced requests `superseded`.
//! * **Worker results** become `property-applied` events.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    os::unix::net::UnixStream,
    sync::mpsc::TrySendError,
    sync::{Arc, Mutex},
    time::Instant,
};

use anyhow::{Context, Result};
use serde_json::json;
use wlr_content::{AppliedNote, ApplyOutcome, PropertyRejection, RejectionCode};
use wlr_control::protocol;

use super::super::properties::PropertyPreview;
use super::super::rejection::process_changes;
use super::{
    ApplyOrigin, ControlConn, ControlSender, ErrorCode, Event, Incoming, ManagerCommand, Peer,
    Queued, Refusal, Reply, ReplyKind, Request, Server, WIRE_VERSION, WRITE_WAIT, refuse_busy,
    write_error, write_reply,
};
use crate::config::{self, Assignment};

type StoreValues = BTreeMap<String, wlr_content::PropertyValue>;

enum SetEdit<'a> {
    Property,
    Preset,
    Reset(Option<&'a [String]>),
}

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
    /// Executes a queued property command.
    pub(super) fn property_command(
        &mut self,
        conn: &mut ControlConn<'_>,
        request: Request,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        // A set of several outputs: the whole set or nothing, one revision
        // (decision `protocol/v2-without-groups`).
        if let Some(outputs) = property_outputs(&request).filter(|set| set.single().is_none()) {
            let subjects = outputs
                .as_slice()
                .iter()
                .map(|output| self.property_subject(output))
                .collect::<Result<Vec<_>>>()?;
            return self.property_set(conn, request, &subjects, stop);
        }
        match request {
            Request::SetProperty {
                outputs,
                values,
                mode,
            } => {
                let subject = self.property_subject(one(&outputs))?;
                let values = store_values(values);
                self.validate_property_values(&subject.output, &values)?
                    .map_err(rejected)?;
                if mode == protocol::ApplyMode::Preview {
                    let revisions = self.preview_set(&[subject], &values)?;
                    return conn.property(protocol::PropertyOutcome::Applied, revisions);
                }
                if let Some(group) = &subject.group {
                    // A commit changes only this output's assignment; its
                    // recipe differs from the others' then, and the plan
                    // gives it a process of its own (transitions 2 and 3).
                    let mut next = self.saved(&subject.output)?;
                    if values
                        .iter()
                        .all(|(name, value)| next.properties.get(name) == Some(value))
                    {
                        return self.restore_set_previews(
                            conn,
                            std::slice::from_ref(&subject),
                            |name| values.contains_key(name),
                            mode,
                        );
                    }
                    next.properties.extend(values);
                    return self.commit_member(conn, group, &subject.output, &next, stop);
                }
                self.commit_properties(conn, &subject.output, values, stop)
            }
            Request::SelectPreset {
                outputs,
                preset,
                mode,
            } => {
                let subject = self.property_subject(one(&outputs))?;
                let output = subject.output.clone();
                anyhow::ensure!(
                    mode == protocol::ApplyMode::Commit,
                    Refusal::new(
                        ErrorCode::NotSupported,
                        "a preset always re-prepares the wallpaper; select it with mode commit",
                    )
                );
                let assignment = self.select_preset(&output, preset)?.map_err(rejected)?;
                // An output of a Shared process too: its own assignment
                // changes, and the plan says where it runs (transition 3).
                self.reprepare(conn, &output, &assignment, stop)
            }
            Request::ResetProperties { outputs, names } => {
                let subject = self.property_subject(one(&outputs))?;
                let current = self
                    .desired
                    .get(&subject.output)
                    .cloned()
                    .context("property target without assignment")?;
                let next = without_user_values(&current, names.as_deref());
                if next.properties == current.properties {
                    return self.restore_set_previews(
                        conn,
                        &[subject],
                        |name| reset_includes(names.as_deref(), name),
                        protocol::ApplyMode::Commit,
                    );
                }
                if let Some(group) = &subject.group {
                    // Transition 3: the output's own assignment changes, the
                    // plan says where it runs.
                    return self.commit_member(conn, group, &subject.output, &next, stop);
                }
                self.commit_reset(conn, &current, &next, names.as_deref(), stop)
            }
            Request::RevertPreview { outputs } => {
                let subject = self.property_subject(one(&outputs))?;
                self.restore_set_previews(conn, &[subject], |_| true, protocol::ApplyMode::Preview)
            }
            other => Err(Refusal::new(
                ErrorCode::Internal,
                format!("{} is not a property command", other.kind()),
            )
            .into()),
        }
    }

    /// A property command on a set of several outputs (`subjects`, every
    /// one with an assignment). Each output is checked before anything
    /// changes; a commit is one accepted revision. A preview goes to each
    /// process once: an output of a Shared process shows it on all of the
    /// process's monitors (transition 3 of decision `shared/auto-topology`).
    /// A commit that every output takes in place (no Shared process, every
    /// value live) is one Store write with the values sent live; otherwise
    /// the outputs' next assignments go through one `apply` transaction, and
    /// the plan decides where they run: outputs of one Shared process that
    /// all change alike stay together and take the values live, one that
    /// differs from its peers afterwards gets a process of its own.
    fn property_set(
        &mut self,
        conn: &mut ControlConn<'_>,
        request: Request,
        subjects: &[PropertySubject],
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        let groups: Vec<String> = {
            let mut groups: Vec<String> = subjects
                .iter()
                .filter_map(|subject| subject.group.clone())
                .collect();
            groups.sort();
            groups.dedup();
            groups
        };
        let independent: Vec<&str> = subjects
            .iter()
            .filter(|subject| subject.group.is_none())
            .map(|subject| subject.output.as_str())
            .collect();
        match request {
            Request::SetProperty { values, mode, .. } => {
                let values = store_values(values);
                for subject in subjects {
                    self.validate_property_values(&subject.output, &values)?
                        .map_err(rejected)?;
                }
                if mode == protocol::ApplyMode::Preview {
                    let revisions = self.preview_set(subjects, &values)?;
                    return conn.property(protocol::PropertyOutcome::Applied, revisions);
                }
                if groups.is_empty() {
                    let mut in_place = true;
                    for output in &independent {
                        match self.plan_properties(output, &values)?.map_err(rejected)? {
                            super::super::properties::PropertyPlan::InPlace => {}
                            super::super::properties::PropertyPlan::Reprepare { .. } => {
                                in_place = false;
                            }
                        }
                    }
                    if in_place {
                        self.offer_next_revision(conn, stop)?;
                        let revisions = self.commit_in_place_set(&independent, &values)?;
                        return conn.property(protocol::PropertyOutcome::Applied, revisions);
                    }
                }
                let next = subjects
                    .iter()
                    .map(|subject| {
                        let mut next = self.saved(&subject.output)?;
                        next.properties.extend(values.clone());
                        Ok(next)
                    })
                    .collect::<Result<Vec<_>>>()?;
                if next
                    .iter()
                    .all(|next| self.desired.get(&next.output) == Some(next))
                {
                    return self.restore_set_previews(
                        conn,
                        subjects,
                        |name| values.contains_key(name),
                        mode,
                    );
                }
                self.reprepare_set(conn, &next, &groups, SetEdit::Property, stop)
            }
            Request::SelectPreset { preset, mode, .. } => {
                anyhow::ensure!(
                    mode == protocol::ApplyMode::Commit,
                    Refusal::new(
                        ErrorCode::NotSupported,
                        "a preset always re-prepares the wallpaper; select it with mode commit",
                    )
                );
                let next = subjects
                    .iter()
                    .map(|subject| {
                        self.select_preset(&subject.output, preset.clone())?
                            .map_err(rejected)
                    })
                    .collect::<Result<Vec<_>>>()?;
                self.reprepare_set(conn, &next, &groups, SetEdit::Preset, stop)
            }
            Request::ResetProperties { names, .. } => {
                let next = subjects
                    .iter()
                    .map(|subject| {
                        Ok(without_user_values(
                            &self.saved(&subject.output)?,
                            names.as_deref(),
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?;
                if next
                    .iter()
                    .all(|next| self.desired.get(&next.output) == Some(next))
                {
                    return self.restore_set_previews(
                        conn,
                        subjects,
                        |name| reset_includes(names.as_deref(), name),
                        protocol::ApplyMode::Commit,
                    );
                }
                self.reprepare_set(conn, &next, &groups, SetEdit::Reset(names.as_deref()), stop)
            }
            Request::RevertPreview { .. } => {
                self.restore_set_previews(conn, subjects, |_| true, protocol::ApplyMode::Preview)
            }
            other => Err(Refusal::new(
                ErrorCode::Internal,
                format!("{} is not a property command", other.kind()),
            )
            .into()),
        }
    }

    /// The saved assignment of `output`.
    fn saved(&self, output: &str) -> Result<Assignment> {
        self.desired
            .get(output)
            .cloned()
            .with_context(|| format!("property target {output} without assignment"))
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

    /// Restores only the selected names, once per worker, without saving.
    fn restore_set_previews(
        &mut self,
        conn: &mut ControlConn<'_>,
        subjects: &[PropertySubject],
        includes: impl Fn(&str) -> bool,
        mode: protocol::ApplyMode,
    ) -> Result<()> {
        let mut revisions = BTreeMap::new();
        for (key, subject) in property_workers(subjects) {
            self.restore_previewed(&key, &subject.output, &includes, mode, &mut revisions)?;
        }
        conn.property(protocol::PropertyOutcome::Applied, revisions)
    }

    /// Applies the `next` assignments of several outputs through one `apply`
    /// transaction (one revision; offer/accept inside); its reply is
    /// `reprepared`. An unchanged output that keeps its process only has a
    /// transaction to complete if its preview needs restoration.
    fn reprepare_set(
        &mut self,
        conn: &mut ControlConn<'_>,
        next: &[Assignment],
        groups: &[String],
        edit: SetEdit<'_>,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        let includes = |name: &str| match edit {
            SetEdit::Reset(names) => reset_includes(names, name),
            SetEdit::Property | SetEdit::Preset => true,
        };
        let (mut apply, unchanged): (Vec<_>, Vec<_>) = next
            .iter()
            .partition(|assignment| self.desired.get(&assignment.output) != Some(*assignment));
        let mut restore = BTreeSet::new();
        if matches!(edit, SetEdit::Preset) {
            apply = next.iter().collect();
        } else if !unchanged.is_empty() {
            let mut assignments = self.desired.clone();
            let mut enabled = self.enabled.clone();
            for assignment in &apply {
                assignments.insert(assignment.output.clone(), (*assignment).clone());
                enabled.insert(assignment.output.clone());
            }
            let planned = self.planned_with(
                &assignments,
                &enabled,
                self.desktop.manager(),
                &self.renewed_outputs(&assignments),
            );
            let current = self.desired_edit();
            let mut affected = process_changes(&current, &planned, &enabled);
            affected.extend(apply.iter().map(|assignment| assignment.output.clone()));
            let relaunches = self.relaunch_outputs(&current, &planned, &enabled, &affected);
            affected.extend(relaunches);
            for &assignment in &unchanged {
                let output = &assignment.output;
                if affected.contains(output) {
                    apply.push(assignment);
                    continue;
                }
                let key = self
                    .desired_group_of(output)
                    .map(|group| format!("@shared:{group}"));
                // A live send by apply can clear this preview. Take the
                // selection now and report a resolution error during restore.
                if self
                    .previewed_values(key.as_deref().unwrap_or(output), assignment, includes)
                    .map_or(true, |values| !values.is_empty())
                {
                    restore.insert(output.clone());
                }
            }
        }
        let mut values = Vec::with_capacity(apply.len());
        for assignment in &apply {
            values.push(assignment.value()?);
        }
        let outputs = apply
            .iter()
            .map(|assignment| assignment.output.clone())
            .collect();
        // Apply saves intent before sending to workers. Finish here so both
        // paths contribute their live sends to the same reply.
        let accepted = self
            .revision
            .checked_add(1)
            .context("manager revision exhausted")?;
        let mut deferred = conn.defer_property_reply();
        let restore = self.hold_property_transactions(restore, accepted, |server| {
            server.request_with(
                &mut deferred,
                ManagerCommand::Apply {
                    config: json!({"version":WIRE_VERSION,"assignments":values}),
                    outputs: Some(outputs),
                    origin: ApplyOrigin::Requested,
                    removed: BTreeSet::new(),
                    chosen: BTreeSet::new(),
                },
                stop,
            )
        })?;

        let mut revisions = deferred
            .deferred_property_revisions
            .take()
            .unwrap_or_default();
        for assignment in apply {
            let output = &assignment.output;
            if matches!(edit, SetEdit::Preset)
                && unchanged.contains(&assignment)
                && self.active.contains_key(output)
            {
                if let Err(error) = self.restore_previewed(
                    output,
                    output,
                    |_| true,
                    protocol::ApplyMode::Preview,
                    &mut revisions,
                ) {
                    eprintln!("manager: reverting the preview of output {output}: {error:#}");
                }
            } else {
                self.forget_previews(output);
            }
        }
        let mut group_errors = BTreeMap::new();
        for group in groups {
            if self.desired_edit().group(group).is_none() {
                continue;
            }
            if let Err(error) = self.revert_group_preview(group, &mut revisions) {
                eprintln!("manager: reverting the preview of Shared process {group}: {error:#}");
                group_errors.insert(group.as_str(), format!("{error:#}"));
            }
        }
        let mode = if matches!(edit, SetEdit::Reset(_)) {
            protocol::ApplyMode::Commit
        } else {
            protocol::ApplyMode::Preview
        };
        for output in restore {
            let failure = if let Some(group) = self.desired_group_of(&output) {
                group_errors.get(group.as_str()).cloned()
            } else {
                self.restore_previewed(&output, &output, includes, mode, &mut revisions)
                    .err()
                    .map(|error| {
                        eprintln!("manager: restoring saved properties on {output}: {error:#}");
                        format!("{error:#}")
                    })
            };
            self.complete_property_restore(
                output,
                accepted,
                failure.as_deref().map_or(Ok(()), Err),
            );
        }
        conn.finish_with_property_revisions(self, revisions)
    }

    /// Runs one coalesced preview and answers its latest waiter.
    pub(super) fn run_preview(&mut self, pending: PendingPreview, stop: &wlr_platform::StopToken) {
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
        let request = Request::SetProperty {
            outputs,
            values,
            mode: protocol::ApplyMode::Preview,
        };
        if let Err(error) = self.property_command(&mut conn, request, stop) {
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

    /// Commits `next` as the assignment of `output` of Shared process
    /// `group` (transition 3 of decision `shared/auto-topology`): only that
    /// output changes, through the ordinary `apply` transaction
    /// (`reprepared`); the plan gives it the process its recipe fits. A
    /// preview still showing on the process goes back to the saved values.
    fn commit_member(
        &mut self,
        conn: &mut ControlConn<'_>,
        group: &str,
        output: &str,
        next: &Assignment,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        let before = self.revision;
        let result = self.reprepare(conn, output, next, stop);
        if self.revision > before
            && self.desired_edit().group(group).is_some()
            && let Err(error) = self.revert_group_preview(group, &mut BTreeMap::new())
        {
            eprintln!("manager: reverting the preview of Shared process {group}: {error:#}");
        }
        result
    }

    /// `revert-preview` on a group: the saved values of every previewed name.
    fn revert_group_preview(
        &mut self,
        group: &str,
        revisions: &mut BTreeMap<String, u64>,
    ) -> Result<()> {
        let first = self.group_first_member(group)?;
        self.restore_previewed(
            &format!("@shared:{group}"),
            &first,
            |_| true,
            protocol::ApplyMode::Preview,
            revisions,
        )
    }

    fn group_first_member(&self, group: &str) -> Result<String> {
        self.desired_edit()
            .group(group)
            .and_then(|entry| entry.members.first().cloned())
            .ok_or_else(|| {
                Refusal::new(ErrorCode::Internal, format!("no Shared process {group:?}")).into()
            })
    }

    /// `set-property` commit: validated before the offer, then in place or
    /// through a re-preparation transaction.
    fn commit_properties(
        &mut self,
        conn: &mut ControlConn<'_>,
        output: &str,
        values: StoreValues,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        match self.plan_properties(output, &values)?.map_err(rejected)? {
            super::super::properties::PropertyPlan::InPlace => {
                self.offer_next_revision(conn, stop)?;
                let revisions = self.commit_in_place(output, values)?;
                conn.property(protocol::PropertyOutcome::Applied, revisions)
            }
            super::super::properties::PropertyPlan::Reprepare { assignment, .. } => {
                self.reprepare(conn, output, &assignment, stop)
            }
        }
    }

    /// `reset-properties` commit of an output: `next` is the saved assignment
    /// without the reset user values. When the running wallpaper takes every
    /// effective value (preset or default) in place: offer/accept, one Store
    /// write, values sent (`applied`). Otherwise `next` goes through the
    /// `apply` transaction (`reprepared`).
    fn commit_reset(
        &mut self,
        conn: &mut ControlConn<'_>,
        current: &Assignment,
        next: &Assignment,
        names: Option<&[String]>,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        let output = &current.output;
        let live = super::super::group_runtime::transitions::live_property_changes(current, next)?;
        let Some(mut changes) = live else {
            return self.reprepare(conn, output, next, stop);
        };
        if self.candidates.contains_key(output) {
            return Err(rejected(PropertyRejection::new(
                RejectionCode::NotSupported,
                "output has a pending transaction; retry when it is active",
            )));
        }
        let restored = self.previewed_values(output, next, |name| {
            reset_includes(names, name) && !changes.iter().any(|(changed, _)| changed == name)
        })?;
        changes.extend(restored);
        self.offer_next_revision(conn, stop)?;
        let removed = current
            .properties
            .keys()
            .filter(|name| !next.properties.contains_key(*name))
            .cloned()
            .collect();
        let revisions = self.reset_in_place(output, &removed, changes)?;
        conn.property(protocol::PropertyOutcome::Applied, revisions)
    }

    /// Applies `assignment` to `output` through the ordinary `apply`
    /// transaction (offer/accept inside); its reply is `reprepared`.
    fn reprepare(
        &mut self,
        conn: &mut ControlConn<'_>,
        output: &str,
        assignment: &Assignment,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        self.request_with(
            conn,
            ManagerCommand::Apply {
                config: json!({"version":WIRE_VERSION,"assignments":[assignment.value()?]}),
                outputs: Some(BTreeSet::from([output.to_owned()])),
                origin: ApplyOrigin::Requested,
                removed: BTreeSet::new(),
                chosen: BTreeSet::new(),
            },
            stop,
        )?;
        self.forget_previews(output);
        Ok(())
    }
}

/// The output set of a property command.
fn property_outputs(request: &Request) -> Option<&protocol::OutputSet> {
    match request {
        Request::SetProperty { outputs, .. }
        | Request::SelectPreset { outputs, .. }
        | Request::ResetProperties { outputs, .. }
        | Request::RevertPreview { outputs } => Some(outputs),
        _ => None,
    }
}

/// The one output of a property command's set (a set of several takes
/// [`Server::property_set`]).
fn one(outputs: &protocol::OutputSet) -> &str {
    outputs.as_slice().first().map_or("", String::as_str)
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

/// `assignment` without the user values of `names` (every user value when
/// `None`); a name without a user value is skipped.
fn without_user_values(assignment: &Assignment, names: Option<&[String]>) -> Assignment {
    let mut next = assignment.clone();
    match names {
        Some(names) => {
            for name in names {
                next.properties.remove(name);
            }
        }
        None => next.properties.clear(),
    }
    next
}

fn reset_includes(names: Option<&[String]>, name: &str) -> bool {
    names.is_none_or(|names| names.iter().any(|selected| selected == name))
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
