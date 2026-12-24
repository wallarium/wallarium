//! User properties and preset of a saved assignment: one call per change.
//!
//! The manager owns the saved values (decision `product/no-wallpaper-selection` era: the manager is the
//! only owner of desired state). A change is validated against the
//! wallpaper schema, routed, stored, and sent to the running worker:
//!
//! - rejected: nothing changes;
//! - in place (Web event, Video, Scene image color/alpha/visibility, or no
//!   consumer): stored in desired and confirmed, sent to the active worker;
//! - needs re-preparation: nothing changes; the caller applies the returned
//!   assignment through the ordinary `apply` transaction, which keeps the
//!   running wallpaper if preparation fails.
use super::*;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::atomic::Ordering,
};
use wlr_content::{
    ApplyOutcome, ProjectKind, PropertyRejection, PropertyValue, RejectionCode, ScenePropertyRoute,
};

/// Bound on the worker command send; the worker applies it at its next frame.
pub(super) const PROPERTY_SEND: Duration = Duration::from_millis(100);
static PROPERTY_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Values sent to workers remembered for their `property-applied` event.
const SENT_MEMORY: usize = 256;

/// Sends one value to a running worker (an output's, or a Shared group's
/// root under `@shared:<id>`), remembering it under `target` for the worker's
/// result. All processes in a command reuse its revision for this name.
pub(super) fn send_change(
    worker: &mut Worker,
    live: &mut LiveProperties,
    target: &str,
    name: &str,
    value: PropertyValue,
    preview: bool,
    revisions: &mut BTreeMap<String, u64>,
) -> Result<()> {
    // The process-wide counter keeps revisions increasing for every worker.
    let revision = revisions
        .get(name)
        .copied()
        .unwrap_or_else(|| PROPERTY_REVISION.fetch_add(1, Ordering::Relaxed) + 1);
    let change = crate::live_properties::PropertyChange {
        revision,
        name: name.to_owned(),
        value,
    };
    worker
        .command_value(
            "set-property",
            "property",
            change.command(),
            Instant::now() + PROPERTY_SEND,
        )
        .context("sending the property change to the running wallpaper")?;
    revisions.entry(name.to_owned()).or_insert(revision);
    if !preview {
        live.clear_previewed(target, name);
    }
    if live.sent.len() >= SENT_MEMORY {
        live.sent.pop_front();
    }
    live.sent.push_back(Sent {
        output: target.to_owned(),
        revision,
        name: change.name,
        value: change.value,
        preview,
    });
    Ok(())
}

/// Orders reused revisions first so a worker sees increasing revisions even
/// when another target changed a different subset of names.
pub(super) fn in_revision_order(
    mut changes: Vec<(String, PropertyValue)>,
    revisions: &BTreeMap<String, u64>,
) -> Vec<(String, PropertyValue)> {
    if !revisions.is_empty() {
        changes.sort_by_key(|(name, _)| revisions.get(name).copied().unwrap_or(u64::MAX));
    }
    changes
}

/// By output: the properties to save, and the values its process gets.
pub(super) type LiveChanges = BTreeMap<
    String,
    (
        BTreeMap<String, PropertyValue>,
        Vec<(String, PropertyValue)>,
    ),
>;

/// How a validated set of values reaches the running wallpaper.
#[derive(Debug)]
pub(super) enum PropertyPlan {
    /// Every value applies in place; the running worker reports each value's
    /// own outcome (`property` event).
    InPlace,
    /// These values need a new preparation: apply `assignment` (the saved one
    /// with every value laid over it) through the ordinary transaction.
    Reprepare {
        names: Vec<String>,
        assignment: Box<Assignment>,
    },
}

/// Live preview values and the names that will return to their saved values.
pub(super) struct PropertyPreview {
    changes: Vec<(String, PropertyValue)>,
    restored: BTreeSet<String>,
}

/// Live (not saved) property state of the running workers.
#[derive(Debug, Default)]
pub(super) struct LiveProperties {
    /// Names with an outstanding preview, keyed by worker owner.
    previewed: BTreeMap<String, BTreeSet<String>>,
    /// Recent sends, newest last, for the worker's result event.
    sent: VecDeque<Sent>,
}

impl LiveProperties {
    fn clear_previewed(&mut self, key: &str, name: &str) {
        if let Some(names) = self.previewed.get_mut(key) {
            names.remove(name);
            if names.is_empty() {
                self.previewed.remove(key);
            }
        }
    }
}

#[derive(Debug)]
struct Sent {
    output: String,
    revision: u64,
    name: String,
    value: PropertyValue,
    preview: bool,
}

impl Server {
    /// Checks `values` against the property schema of the saved assignment of
    /// `output` (type, range, options, known name) without routing them.
    ///
    /// # Errors
    /// Unknown output or unresolvable saved assignment.
    pub(super) fn validate_property_values(
        &self,
        output: &str,
        values: &BTreeMap<String, PropertyValue>,
    ) -> Result<std::result::Result<(), PropertyRejection>> {
        let assignment = self
            .desired
            .get(output)
            .with_context(|| format!("no assignment for output {output:?}"))?;
        let resolved = crate::project_selection::resolve_assignment(assignment)
            .context("resolving the saved assignment")?;
        for (name, value) in values {
            if let Err(reason) = resolved.properties().validate_user_value(name, value) {
                return Ok(Err(reason));
            }
        }
        Ok(Ok(()))
    }

    /// Validates and routes `values` for `output` without changing anything.
    ///
    /// Rejected: a Shared desired state, an invalid value, or (for an in-place
    /// plan) a pending transaction on the output. Any value the running
    /// session cannot take in place makes the whole change a re-preparation.
    ///
    /// # Errors
    /// Unknown output, unresolvable saved assignment, unreadable scene bindings.
    pub(super) fn plan_properties(
        &self,
        output: &str,
        values: &BTreeMap<String, PropertyValue>,
    ) -> Result<std::result::Result<PropertyPlan, PropertyRejection>> {
        if self.desired_group_of(output).is_some() {
            return Ok(Err(PropertyRejection::new(
                RejectionCode::NotSupported,
                "a Shared group member changes properties with the group target",
            )));
        }
        let assignment = self
            .desired
            .get(output)
            .with_context(|| format!("no assignment for output {output:?}"))?;
        let resolved = crate::project_selection::resolve_assignment(assignment)
            .context("resolving the saved assignment")?;
        for (name, value) in values {
            if let Err(reason) = resolved.properties().validate_user_value(name, value) {
                return Ok(Err(reason));
            }
        }
        // Web: the page receives an event. Video: no consumer (decision `properties/no-consumer-explicit`).
        // Scene: decided by what the scene document binds to the property.
        let kind = resolved.project().kind();
        let bindings = match kind {
            ProjectKind::Scene => Some(
                wlr_content::ScenePropertyBindings::load(&resolved, assignment.assets.as_deref())
                    .context("reading scene property bindings")?,
            ),
            _ => None,
        };
        let mut reprepare = Vec::new();
        for name in values.keys() {
            let route = match &bindings {
                Some(bindings) => bindings.route(name),
                None if kind == ProjectKind::Video => ScenePropertyRoute::NoConsumer,
                None => ScenePropertyRoute::InPlace,
            };
            if route == ScenePropertyRoute::Reprepare {
                reprepare.push(name.clone());
            }
        }
        if !reprepare.is_empty() {
            let mut assignment = assignment.clone();
            assignment.properties.extend(
                values
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone())),
            );
            return Ok(Ok(PropertyPlan::Reprepare {
                names: reprepare,
                assignment: Box::new(assignment),
            }));
        }
        if self.candidates.contains_key(output) {
            return Ok(Err(PropertyRejection::new(
                RejectionCode::NotSupported,
                "output has a pending transaction; retry when it is active",
            )));
        }
        Ok(Ok(PropertyPlan::InPlace))
    }

    /// Stores `values` (already planned in place) in desired and confirmed in
    /// one Store write and sends each to the active worker. Returns the
    /// revision of each sent value (empty when no worker runs).
    ///
    /// # Errors
    /// Store or worker send failures.
    pub(super) fn commit_in_place(
        &mut self,
        output: &str,
        values: BTreeMap<String, PropertyValue>,
    ) -> Result<BTreeMap<String, u64>> {
        self.store_assignment(output, |assignment| {
            assignment.properties.extend(
                values
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone())),
            );
        })?;
        let mut revisions = BTreeMap::new();
        for (name, value) in values {
            self.send_live(output, &name, value, false, &mut revisions)?;
        }
        Ok(revisions)
    }

    /// Removes the user values `removed` (already planned in place) from
    /// desired and confirmed in one Store write and sends each effective
    /// value of `changes` (preset or default) to the active worker. Returns
    /// the revision of each sent value (empty when no worker runs).
    ///
    /// # Errors
    /// Store or worker send failures.
    pub(super) fn reset_in_place(
        &mut self,
        output: &str,
        removed: &BTreeSet<String>,
        changes: Vec<(String, PropertyValue)>,
    ) -> Result<BTreeMap<String, u64>> {
        self.store_assignment(output, |assignment| {
            assignment
                .properties
                .retain(|name, _| !removed.contains(name));
        })?;
        let mut revisions = BTreeMap::new();
        for (name, value) in changes {
            self.send_live(output, &name, value, false, &mut revisions)?;
        }
        Ok(revisions)
    }

    /// Plans a preview on a separate output. Every value must apply in place
    /// and a worker must run.
    ///
    /// # Errors
    /// Unknown output or unresolvable saved assignment.
    pub(super) fn plan_separate_preview(
        &self,
        output: &str,
        values: &BTreeMap<String, PropertyValue>,
    ) -> Result<std::result::Result<PropertyPreview, PropertyRejection>> {
        match self.plan_properties(output, values)? {
            Err(reason) => return Ok(Err(reason)),
            Ok(PropertyPlan::Reprepare { names, .. }) => {
                return Ok(Err(PropertyRejection::new(
                    RejectionCode::NotSupported,
                    format!(
                        "{} cannot change without re-preparing the wallpaper; commit instead of preview",
                        names.join(", ")
                    ),
                )));
            }
            Ok(PropertyPlan::InPlace) => {}
        }
        if !self.active.contains_key(output) {
            return Ok(Err(PropertyRejection::new(
                RejectionCode::NotSupported,
                format!("output {output} has no running wallpaper to preview on"),
            )));
        }
        Ok(Ok(self.plan_preview(
            output,
            values
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
        )?))
    }

    /// Compares routed preview changes with the saved effective values.
    pub(super) fn plan_preview(
        &self,
        output: &str,
        changes: Vec<(String, PropertyValue)>,
    ) -> Result<PropertyPreview> {
        let assignment = self
            .desired
            .get(output)
            .with_context(|| format!("no assignment for output {output:?}"))?;
        let names = changes.iter().map(|(name, _)| name.clone()).collect();
        let saved: BTreeMap<_, _> = effective_values(assignment, names)?.into_iter().collect();
        let restored = changes
            .iter()
            .filter(|(name, value)| saved.get(name) == Some(value))
            .map(|(name, _)| name.clone())
            .collect();
        Ok(PropertyPreview { changes, restored })
    }

    /// Tracks the values that differ from saved after each successful send.
    pub(super) fn send_previews(
        &mut self,
        key: &str,
        plan: PropertyPreview,
        revisions: &mut BTreeMap<String, u64>,
    ) -> Result<()> {
        let PropertyPreview { changes, restored } = plan;
        for (name, value) in in_revision_order(changes, revisions) {
            self.send_live(key, &name, value, true, revisions)?;
            if restored.contains(&name) {
                self.live_properties.clear_previewed(key, &name);
            } else {
                self.note_previewed(key, [name]);
            }
        }
        Ok(())
    }

    /// Whether `name` has an outstanding preview on this worker.
    pub(super) fn is_previewed(&self, key: &str, name: &str) -> bool {
        self.live_properties
            .previewed
            .get(key)
            .is_some_and(|names| names.contains(name))
    }

    /// Effective values from `assignment` for the matching outstanding
    /// previews on `key`. An empty selection needs no project resolution.
    pub(super) fn previewed_values(
        &self,
        key: &str,
        assignment: &Assignment,
        includes: impl Fn(&str) -> bool,
    ) -> Result<Vec<(String, PropertyValue)>> {
        let names = self
            .live_properties
            .previewed
            .get(key)
            .into_iter()
            .flatten()
            .filter(|name| includes(name))
            .cloned()
            .collect();
        effective_values(assignment, names)
    }

    /// Saves the properties of `changes` in one revision and sends each running
    /// separate process what is new for it. Neither a new value nor a default that
    /// comes back needs another process.
    pub(super) fn commit_live(&mut self, changes: LiveChanges) -> Result<()> {
        let outputs: Vec<&str> = changes.keys().map(String::as_str).collect();
        self.store_assignments(&outputs, |assignment| {
            let (properties, _) = &changes[&assignment.output];
            assignment.properties.clone_from(properties);
        })?;
        let mut revisions = BTreeMap::new();
        for (output, (_, values)) in changes {
            for (name, value) in values {
                // Saved already: a process that has just died gets it with the next.
                if let Err(error) = self.send_live(&output, &name, value, false, &mut revisions) {
                    eprintln!("manager output {output}: showing {name} live: {error:#}");
                }
            }
        }
        Ok(())
    }

    /// Returns matching previews to their saved values without changing
    /// desired state. Leave each mark in place until its send succeeds.
    pub(super) fn restore_previewed(
        &mut self,
        key: &str,
        output: &str,
        includes: impl Fn(&str) -> bool,
        mode: wlr_control::protocol::ApplyMode,
        revisions: &mut BTreeMap<String, u64>,
    ) -> Result<()> {
        let running = if key.starts_with("@shared:") {
            self.group_running(key)
        } else {
            self.active.contains_key(key)
        };
        if !running {
            if let Some(names) = self.live_properties.previewed.get_mut(key) {
                names.retain(|name| !includes(name));
            }
            return Ok(());
        }
        let assignment = self
            .desired
            .get(output)
            .with_context(|| format!("no assignment for output {output:?}"))?;
        let saved = self.previewed_values(key, assignment, includes)?;
        let preview = mode == wlr_control::protocol::ApplyMode::Preview;
        for (name, value) in in_revision_order(saved, revisions) {
            self.send_live(key, &name, value, preview, revisions)?;
            self.live_properties.clear_previewed(key, &name);
        }
        Ok(())
    }

    /// Remembers previewed names under `key` (an output or `@shared:<id>`).
    pub(super) fn note_previewed(&mut self, key: &str, names: impl IntoIterator<Item = String>) {
        self.live_properties
            .previewed
            .entry(key.to_owned())
            .or_default()
            .extend(names);
    }

    /// Forgets previews of `output`: its wallpaper is being re-prepared from
    /// saved values.
    pub(super) fn forget_previews(&mut self, output: &str) {
        self.live_properties.previewed.remove(output);
    }

    /// Sends one value to the worker owned by `key`, remembering it for
    /// the worker's result. Independent outputs may have no active worker;
    /// one leaving its output parked takes no property change.
    fn send_live(
        &mut self,
        key: &str,
        name: &str,
        value: PropertyValue,
        preview: bool,
        revisions: &mut BTreeMap<String, u64>,
    ) -> Result<()> {
        if let Some(group) = key.strip_prefix("@shared:") {
            return self.send_group_property(group, name, value, preview, revisions);
        }
        let Some(worker) = self
            .active
            .get_mut(key)
            .filter(|worker| !worker.leaves_parked())
        else {
            if !preview {
                self.live_properties.clear_previewed(key, name);
            }
            return Ok(());
        };
        send_change(
            worker,
            &mut self.live_properties,
            key,
            name,
            value,
            preview,
            revisions,
        )
    }

    /// The single place a worker's own `property` result arrives (the worker
    /// applies a sent change at its next frame); published to subscribers as
    /// `property-applied`.
    pub(super) fn on_worker_property_result(&mut self, output: &str, result: WorkerPropertyResult) {
        let sent = self
            .live_properties
            .sent
            .iter()
            .position(|sent| {
                sent.output == output
                    && sent.revision == result.revision
                    && sent.name == result.name
            })
            .and_then(|index| self.live_properties.sent.remove(index));
        // A Shared process's root reports under its owner key `@shared:<id>`:
        // every output of the process gets the event (decision
        // `protocol/v2-without-groups`).
        let targets: Vec<String> = match output.strip_prefix("@shared:") {
            Some(group) => self
                .desired_edit()
                .group(group)
                .map(|entry| entry.members.clone())
                .unwrap_or_default(),
            None => vec![output.to_owned()],
        };
        for target in &targets {
            match control::property_applied(
                target,
                &result,
                sent.as_ref().map(|sent| (&sent.value, sent.preview)),
            ) {
                Ok(event) => self.emit(event),
                Err(error) => eprintln!("manager property on {output}: {error:#}"),
            }
        }
        if !result.outcome.is_applied() {
            // The manager's static route said in place; the running session
            // disagreed (e.g. renderer refusal). The stored value stays and
            // takes effect at the next preparation.
            eprintln!(
                "manager property on {output}: revision {} {:?} -> {:?}",
                result.revision, result.name, result.outcome
            );
        }
    }

    /// Selects (`Some`) or clears (`None`) the preset of `output`.
    ///
    /// A preset changes many values and possibly files, so it always needs a
    /// new preparation: the result is the assignment to `apply`. User values
    /// stay and must still be valid over the new preset.
    ///
    /// # Errors
    /// Unknown output or a preset that does not resolve over the project
    /// (reported as `unknown_preset` in the returned rejection instead when
    /// the directory is not a preset of this project).
    pub(super) fn select_preset(
        &self,
        output: &str,
        preset: Option<PathBuf>,
    ) -> Result<std::result::Result<Assignment, PropertyRejection>> {
        let mut assignment = self
            .desired
            .get(output)
            .with_context(|| format!("no assignment for output {output:?}"))?
            .clone();
        if assignment.preset != preset {
            assignment.preset = preset;
            assignment.pointer = wlr_control::protocol::Assignment::DEFAULT_POINTER;
        }
        match crate::project_selection::resolve_assignment(&assignment) {
            Ok(_) => Ok(Ok(assignment)),
            Err(error) => Ok(Err(PropertyRejection::new(
                RejectionCode::UnknownPreset,
                format!("{error:#}"),
            ))),
        }
    }

    /// Changes desired and confirmed copies of one assignment and persists
    /// them; on a Store failure the in-memory state is restored.
    fn store_assignment(&mut self, output: &str, change: impl Fn(&mut Assignment)) -> Result<()> {
        self.store_assignments(&[output], change)
    }

    /// [`Self::store_assignment`] of several outputs in one Store write.
    fn store_assignments(
        &mut self,
        outputs: &[&str],
        change: impl Fn(&mut Assignment),
    ) -> Result<()> {
        let mut previous = Vec::with_capacity(outputs.len());
        for output in outputs {
            let previous_desired = self.desired.get(*output).cloned();
            let previous_confirmed = self
                .state
                .outputs
                .get(*output)
                .and_then(|state| state.confirmed.clone());
            previous.push((*output, previous_desired, previous_confirmed));
            if let Some(assignment) = self.desired.get_mut(*output) {
                change(assignment);
            }
            if let Some(assignment) = self
                .state
                .outputs
                .get_mut(*output)
                .and_then(|state| state.confirmed.as_mut())
            {
                change(assignment);
            }
        }
        let runtime_active = self.runtime_active();
        if let Err(error) = self.persist(None, runtime_active) {
            if !self.uncertain {
                for (output, previous_desired, previous_confirmed) in previous {
                    if let Some(previous) = previous_desired {
                        self.desired.insert(output.to_owned(), previous);
                    }
                    if let Some(state) = self.state.outputs.get_mut(output) {
                        state.confirmed = previous_confirmed;
                    }
                }
            }
            return Err(error);
        }
        Ok(())
    }

    /// [`Self::commit_in_place`] of several separate outputs: one Store
    /// write (one revision), then the values sent to each active worker.
    /// Returns one revision per name, shared by all workers taking that name.
    ///
    /// # Errors
    /// Store or worker send failures.
    pub(super) fn commit_in_place_set(
        &mut self,
        outputs: &[&str],
        values: &BTreeMap<String, PropertyValue>,
    ) -> Result<BTreeMap<String, u64>> {
        self.store_assignments(outputs, |assignment| {
            assignment.properties.extend(
                values
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone())),
            );
        })?;
        let mut revisions = BTreeMap::new();
        for output in outputs {
            for (name, value) in values {
                self.send_live(output, name, value.clone(), false, &mut revisions)?;
            }
        }
        Ok(revisions)
    }
}

/// Resolves the selected names through the default, preset and user layers.
fn effective_values(
    assignment: &Assignment,
    names: BTreeSet<String>,
) -> Result<Vec<(String, PropertyValue)>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let resolved = crate::project_selection::resolve_assignment(assignment)
        .context("resolving the saved assignment")?;
    Ok(names
        .into_iter()
        .filter_map(|name| {
            let schema = resolved.properties().schema(&name)?;
            let value = resolved.properties().definitions().get(&name)?.value()?;
            Some((name, schema.typed_value(value)?))
        })
        .collect())
}

/// A worker's `property` event: which change, and what the session did.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct WorkerPropertyResult {
    pub(super) revision: u64,
    pub(super) name: String,
    pub(super) outcome: ApplyOutcome,
}

impl WorkerPropertyResult {
    pub(super) fn parse(event: &Value) -> Result<Self> {
        Ok(Self {
            revision: event["revision"]
                .as_u64()
                .context("property result revision missing")?,
            name: event["name"]
                .as_str()
                .context("property result name missing")?
                .to_owned(),
            outcome: serde_json::from_value(event["result"].clone())
                .context("property result outcome malformed")?,
        })
    }
}

#[cfg(test)]
#[path = "../tests/manager/properties.rs"]
mod tests;
