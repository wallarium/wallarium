//! Output activity delivery stays outside activation and retirement transactions.
use wlr_platform::desktop::Size;

use super::*;

impl Server {
    pub(super) fn configure_desktop(&mut self, mode: desktop_policy::Mode) -> Result<()> {
        self.desktop.configure(mode)?;
        // The policy forgot the layout it held: forward every source afresh.
        self.signals.resend();
        self.sync_desktop_signals()
    }
    /// Starts or stops each desktop signal source for the current mode,
    /// machine-wide policies, assignments and playback generations.
    pub(super) fn sync_desktop_signals(&mut self) -> Result<()> {
        // A replaced generation can still play while the new intent is silent.
        let audible_playback = self
            .active
            .values()
            .chain(self.candidates.values())
            .any(Worker::holds_audible_playback)
            || self
                .groups
                .values()
                .chain(self.group_candidates.values())
                .any(group_runtime::GroupWorker::holds_audible_playback)
            || self
                .audio
                .values()
                .any(controller_audio::Slot::holds_audible_playback);
        let wants = desktop_signals::Wants::of(
            self.desktop.mode,
            self.desktop.manager(),
            self.desired.values().map(|assignment| &assignment.power),
            audible_playback,
        );
        self.signals.sync(wants, &self.waker)
    }
    pub(super) fn poll_desktop_policy(&mut self) -> Result<()> {
        let now = desktop_policy::Now::read();
        let synced = self.sync_desktop_signals();
        let Self {
            signals,
            desktop,
            desired,
            active,
            groups,
            ..
        } = self;
        signals.poll(
            || desktop_output_sizes(desired, active, groups),
            |update| desktop.update_at(update, now),
        )?;
        self.desktop.advance(now.monotonic)?;
        for line in self.desktop.take_journal() {
            eprintln!("{line}");
        }
        let muted = self.desktop.muted();
        let mut result = crate::web::finish(synced, self.sync_controller_desktop_mute());
        let activity = self.signals.has_layout() || self.desktop.has_reasons();
        let sync_activity = activity || self.desktop_activity_pending;
        if !sync_activity && self.desktop_delivery.is_empty() && !muted {
            return result;
        }
        self.desktop_activity_pending = sync_activity;
        self.desktop
            .retain(&self.desired.keys().cloned().collect())?;
        let mut live = BTreeSet::new();
        let mut audio = Vec::new();
        for worker in self.active.values_mut().chain(self.candidates.values_mut()) {
            live.insert(worker.ticket.request);
            if matches!(
                worker.stage,
                Stage::Retiring | Stage::Failed | Stage::CleanupUnconfirmed
            ) || worker.leaves_parked()
            {
                continue;
            }
            // Initial/recreated native admission completes before intentional pause.
            let decision = (worker.stage == Stage::Active).then(|| {
                let power = self
                    .desired
                    .get(&worker.output)
                    .map(|assignment| assignment.power)
                    .unwrap_or_default();
                self.desktop.decide(&worker.output, &power)
            });
            let paused = decision
                .as_ref()
                .is_some_and(desktop_policy::Decision::paused);
            let cap = decision.as_ref().and_then(desktop_policy::Decision::cap);
            let delivered = deliver(
                worker,
                json!({"paused":paused,"cap":cap,"members":null,"muted":muted}),
                &mut self.desktop_delivery,
                &mut self.desktop_wire_revision,
            )
            .with_context(|| {
                format!(
                    "desktop policy output {} request {}",
                    worker.output, worker.ticket.request
                )
            });
            result = crate::web::finish(result, delivered);
            if sync_activity && worker.stage == Stage::Active {
                audio.push((worker.output.clone(), paused));
            }
        }
        // Only running generations take the activity policy. A make-before-break
        // candidate (`group_candidates`) gets none until commit makes it the
        // running generation, under its own ticket: it shows nothing before
        // `Activate`, and unpaused preparation cannot deadlock (decision
        // `shared/group-make-before-break`). The one exception is automute: a
        // candidate gets an all-unpaused member set carrying `muted`, so its
        // sound is silent from the first block (decision `audio/audio-duck-others`).
        // Group roots take no pointer input (passthrough), so neither
        // generation holds it.
        for group in self.groups.values_mut() {
            live.insert(group.worker.ticket.request);
            if let Some((members, paused)) = group.desktop_targets(&self.desktop, &self.desired) {
                if sync_activity {
                    audio.push((group.worker.output.clone(), paused));
                }
                if !group.takes_desktop_policy() {
                    continue;
                }
                let delivered = deliver_group(
                    group,
                    members,
                    muted,
                    &mut self.desktop_delivery,
                    &mut self.desktop_wire_revision,
                );
                result = crate::web::finish(result, delivered);
            }
        }
        for group in self.group_candidates.values_mut() {
            let request = group.worker.ticket.request;
            live.insert(request);
            let was_muted = self
                .desktop_delivery
                .iter()
                .any(|(&(delivered, _), policy)| delivered == request && policy["muted"] == true);
            if (muted || was_muted) && group.takes_desktop_policy() {
                let members: serde_json::Map<String, Value> = group
                    .member_logical_sizes()
                    .map(|(output, _)| (output.to_owned(), json!({"paused":false,"cap":null})))
                    .collect();
                let delivered = deliver_group(
                    group,
                    Value::Object(members),
                    muted,
                    &mut self.desktop_delivery,
                    &mut self.desktop_wire_revision,
                );
                result = crate::web::finish(result, delivered);
            }
        }
        // Keep a prior configure's delivered state until the new delivery
        // succeeds. A failed unmute must still be retried under the new sequence.
        self.desktop_delivery
            .retain(|(request, _), _| live.contains(request));
        for (output, paused) in audio {
            // A paused sound holder hands its sound to a visible output with
            // the same wallpaper instead of silencing it.
            if paused && self.hand_over_paused_sound(&output) {
                continue;
            }
            let delivered = self
                .set_desktop_controller_audio(&output, paused)
                .with_context(|| format!("desktop audio policy {output}"));
            result = crate::web::finish(result, delivered);
        }
        if result.is_ok() {
            self.desktop_activity_pending = activity;
            if !activity && !muted {
                // Deliver the final resume or unmute before returning to the default path.
                self.desktop_delivery.clear();
            }
        }
        result
    }
}

fn deliver_group(
    group: &mut group_runtime::GroupWorker,
    members: Value,
    muted: bool,
    sent: &mut BTreeMap<(u64, u64), Value>,
    revision: &mut u64,
) -> Result<()> {
    deliver(
        &mut group.worker,
        json!({"paused":false,"cap":null,"members":members,"muted":muted}),
        sent,
        revision,
    )
    .or_else(|error| {
        // A root that hung up between the check and this write either retired
        // itself or failed; `poll_groups` proves the one or handles the other
        // as the group's own failure, never a manager-wide error (decisions
        // `groups/shared-process-failure-group-error`, `groups/no-desktop-policy-to-exiting-root`).
        if group_runtime::peer_gone(&error) {
            Ok(())
        } else {
            Err(error)
        }
    })
    .with_context(|| {
        format!(
            "desktop policy group {} request {}",
            group.worker.output, group.worker.ticket.request
        )
    })
}
/// Logical size of every assigned output as its worker (or Shared group
/// member) bound it; `None` until bound, which keeps it `Unknown` (open).
/// A new configure sequence keeps the last size until the worker restates
/// or replaces its binding (decision `manager/worker-visual-state-per-configure`).
fn desktop_output_sizes(
    desired: &BTreeMap<String, Assignment>,
    active: &BTreeMap<String, Worker>,
    groups: &BTreeMap<String, group_runtime::GroupWorker>,
) -> BTreeMap<String, Option<Size>> {
    let size = |[width, height]: [u32; 2]| Size {
        width: f64::from(width),
        height: f64::from(height),
    };
    let mut sizes: BTreeMap<String, Option<Size>> =
        desired.keys().map(|name| (name.clone(), None)).collect();
    for worker in active.values() {
        if let (Some(slot), Some(logical)) = (sizes.get_mut(&worker.output), worker.visual.logical)
        {
            *slot = Some(size(logical));
        }
    }
    for group in groups.values() {
        for (output, logical) in group.member_logical_sizes() {
            if let (Some(slot), Some(logical)) = (sizes.get_mut(output), logical) {
                *slot = Some(size(logical));
            }
        }
    }
    sizes
}
fn deliver(
    worker: &mut Worker,
    mut policy: Value,
    sent: &mut BTreeMap<(u64, u64), Value>,
    revision: &mut u64,
) -> Result<()> {
    let key = (worker.ticket.request, worker.sequence);
    if sent.get(&key) == Some(&policy) {
        return Ok(());
    }
    *revision = revision
        .checked_add(1)
        .context("desktop delivery revision exhausted")?;
    let state = policy.clone(); // One bounded state per held worker, not event history.
    policy["revision"] = json!(*revision);
    policy["request"] = json!(key.0);
    policy["sequence"] = json!(key.1);
    worker.command_value(
        "desktop-pause",
        "policy",
        policy,
        Instant::now() + Duration::from_millis(100),
    )?;
    sent.retain(|&(request, _), _| request != key.0);
    sent.insert(key, state);
    Ok(())
}
#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/manager/desktop_power_flow.rs"]
mod flow_tests;
