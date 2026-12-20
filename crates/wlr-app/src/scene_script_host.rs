//! App glue: unique module/pin return, render commit, publication and retirement.

use std::{
    cell::Cell,
    num::NonZeroU64,
    path::Path,
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    task::Waker,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use wlr_content::{Scene, Vec3Slot};
use wlr_render::SceneRenderer;
use wlr_script::{ClockSnapshot, PropertyId, WorkerError};

const RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// How long shutdown polls for proof of child reap and supervisor join.
const RETIRE_WAIT: Duration = Duration::from_secs(5);
const RETIRE_UNCONFIRMED: &str = "scene script cleanup unconfirmed (owner retained for recovery)";
// Recovery episodes end only after five seconds of acknowledged working ticks.
const BUDGET_RESTART_LIMIT: u8 = 3;
const BUDGET_HEALTHY_INTERVAL: Duration = Duration::from_secs(5);

use crate::{
    manager::WorkerControl,
    scene_script::{Admission, ClockPolicy, Event, InstanceSpec, Retired, SceneScripts},
    scene_script_live::LiveScripts,
    termination,
    trusted_worker::Executable,
};

/// Timed-out script owners and their signal actions stay alive for the rest of the process.
static UNCONFIRMED: Mutex<Vec<(SceneScripts, Option<termination::Registration>)>> =
    Mutex::new(Vec::new());

/// One factory retains the only recipe/pin, including between reconnects.
pub(crate) struct Factory {
    executable: Option<Executable>,
    returned: Option<Receiver<Retired>>,
    generation: u64,
    fps: u32,
    fixed_epoch: Option<u64>,
    /// Whole-scene live scripts; a producer leases them and returns them on drop.
    live: Arc<Mutex<Option<LiveScripts>>>,
    has_live: bool,
}

/// A producer's hold on the scene's live scripts; returned to the factory on
/// drop so a renderer prepared again (output reconnect) continues them.
#[derive(Debug)]
pub(crate) struct LiveLease {
    live: Option<LiveScripts>,
    slot: Arc<Mutex<Option<LiveScripts>>>,
}

impl LiveLease {
    pub(crate) fn get(&mut self) -> &mut LiveScripts {
        self.live
            .as_mut()
            .expect("a lease holds its scripts until drop")
    }
}

impl Drop for LiveLease {
    fn drop(&mut self) {
        if let Some(mut live) = self.live.take() {
            live.detach_renderer();
            *self
                .slot
                .lock()
                .expect("live script slot lock is never held across a panic") = Some(live);
        }
    }
}

impl Factory {
    pub(crate) fn new(worker: Option<&Path>, fps: u32, fixed_epoch: Option<u64>) -> Result<Self> {
        ensure!(
            worker.is_none() || (1..=240).contains(&fps),
            "script cadence must be in 1..240"
        );
        if let Some(epoch) = fixed_epoch
            && worker.is_some()
        {
            ClockSnapshot::new(epoch)?;
        }
        Ok(Self {
            executable: worker.map(Executable::open).transpose()?,
            returned: None,
            generation: 0,
            fps,
            fixed_epoch,
            live: Arc::new(Mutex::new(None)),
            has_live: false,
        })
    }

    /// Installs the scene's whole-scene live scripts (see `scene_script_live`).
    pub(crate) fn set_live(&mut self, live: LiveScripts) {
        *self
            .live
            .lock()
            .expect("live script slot lock is never held across a panic") = Some(live);
        self.has_live = true;
    }

    pub(crate) fn has_live(&self) -> bool {
        self.has_live
    }

    /// Leases the live scripts through renderer preparation and playback.
    pub(crate) fn lease_live(&mut self) -> Result<Option<LiveLease>> {
        if !self.has_live {
            return Ok(None);
        }
        let live = self
            .live
            .lock()
            .expect("live script slot lock is never held across a panic")
            .take()
            .context("live scene scripts are still held by a previous producer")?;
        Ok(Some(LiveLease {
            live: Some(live),
            slot: Arc::clone(&self.live),
        }))
    }

    /// Restore BEFORE renderer construction; its slot validation needs the module.
    pub(crate) fn restore(&mut self, scene: &mut Scene) -> Result<()> {
        // Validate the destination before taking a returned unique recipe. An
        // invalid reconstruction must not consume/drop the source or ELF pin.
        if self.returned.is_some() {
            ensure!(
                scene.property_modules.is_empty() && self.executable.is_none(),
                "script retirement conflicts with an existing recipe"
            );
        }
        if let Some(receiver) = self.returned.take() {
            let retired = match receiver.try_recv() {
                Ok(retired) => retired,
                Err(TryRecvError::Empty) => {
                    self.returned = Some(receiver);
                    bail!("previous script generation has not returned its reaped owner");
                }
                Err(TryRecvError::Disconnected) => {
                    bail!("previous script owner ended without a retirement recipe");
                }
            };
            self.generation = self.generation.max(retired.generation);
            scene.property_modules.push(retired.module);
            self.executable = Some(retired.executable);
        }
        ensure!(
            scene.property_modules.len() <= 1,
            "more than one script property module"
        );
        ensure!(
            scene.property_modules.is_empty() || self.executable.is_some(),
            "scene property module requires explicit --script-worker"
        );
        Ok(())
    }

    /// Called LAST after GPU/audio preparation succeeds. Source is moved once.
    pub(crate) fn launch(
        &mut self,
        scene: &mut Scene,
        control: Option<&WorkerControl>,
        stop: &wlr_platform::StopToken,
    ) -> Result<Option<Session>> {
        if scene.property_modules.is_empty() {
            return Ok(None);
        }
        ensure!(
            self.returned.is_none(),
            "previous script recipe is still in flight"
        );
        let generation = self
            .generation
            .checked_add(1)
            .context("script generation exhausted")?;
        let generation = NonZeroU64::new(generation).context("zero script generation")?;
        let clock = match self.fixed_epoch {
            Some(epoch) => ClockPolicy::Fixed(ClockSnapshot::new(epoch)?),
            None => ClockPolicy::Wall,
        };
        let module = scene
            .property_modules
            .pop()
            .context("script module missing")?;
        let initial_rgb = module.initial_vec3;
        let slot = module.slot;
        let property = PropertyId {
            object: module.identity.object_index,
            effect: module.identity.effect_index,
            pass: module.identity.pass_index,
        };
        let executable = self
            .executable
            .take()
            .context("script executable pin missing")?;
        let scripts = SceneScripts::spawn(
            executable,
            InstanceSpec {
                module,
                generation,
                clock,
                max_fps: self.fps,
            },
        )?;
        let (returned, receiver) = mpsc::sync_channel(1);
        self.returned = Some(receiver);
        self.generation = generation.get();
        let mut session = Session {
            scripts: Some(scripts),
            returned: Some(returned),
            signals: None,
            control: control.cloned(),
            registered_control: false,
            retirement_unconfirmed: false,
            retirement_error: None,
            generation: generation.get(),
            slot,
            property,
            sequence: 1,
            revision: 0,
            awaiting_ack: false,
            ready: false,
            published: false,
            fault: None,
            admission_active: false,
            interval: Duration::from_secs_f64(1. / f64::from(self.fps)),
            clock,
            fps: self.fps,
            initial_rgb,
            last_rgb: initial_rgb,
            recipe: None,
            retry_at: None,
            budget_restarts: 0,
            budget_healthy_since: None,
            recovering: false,
            stopped: Cell::new(false),
            // Shared cancellation authority, not a clone of the unique recipe.
            stop: stop.clone(),
            began: Instant::now(),
            event_waker: None,
        };
        let setup = session.register_owner();
        if let Err(primary) = setup {
            let cleanup = session.stop_and_retire();
            return crate::web::finish(Err(primary), cleanup);
        }
        Ok(Some(session))
    }
}

/// One presenter/capture owns this client until explicit child+thread retirement.
pub(crate) struct Session {
    scripts: Option<SceneScripts>,
    returned: Option<SyncSender<Retired>>,
    signals: Option<termination::Registration>,
    control: Option<WorkerControl>,
    registered_control: bool,
    retirement_unconfirmed: bool,
    /// Failures recorded after reap proof, when the owner can no longer be polled.
    retirement_error: Option<String>,
    generation: u64,
    slot: Vec3Slot,
    property: PropertyId,
    sequence: u64,
    revision: u64,
    awaiting_ack: bool,
    ready: bool,
    published: bool,
    fault: Option<String>,
    interval: Duration,
    admission_active: bool,
    clock: ClockPolicy,
    fps: u32,
    initial_rgb: [f32; 3],
    last_rgb: [f32; 3],
    recipe: Option<Retired>,
    retry_at: Option<Instant>,
    budget_restarts: u8,
    budget_healthy_since: Option<Instant>,
    recovering: bool,
    stopped: Cell<bool>,
    stop: wlr_platform::StopToken,
    began: Instant,
    /// Woken by every script event, for this and every restarted owner.
    event_waker: Option<Waker>,
}

/// Read-only observed script state, without presentation or publication authority.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MeasurementBinding {
    pub generation: u64,
    /// The factory's module/configuration is immutable within this generation.
    pub configuration_revision: u64,
    /// Animation transaction diagnostic; never stable configuration identity.
    pub transaction_revision: u64,
    pub ready: bool,
    pub degraded: bool,
    /// Historical session flag; it does not bind this generation to a GPU frame.
    pub published: bool,
}

impl Session {
    pub(crate) fn measurement_binding(&self) -> MeasurementBinding {
        MeasurementBinding {
            generation: self.generation,
            configuration_revision: 0,
            transaction_revision: self.revision,
            ready: self.ready,
            degraded: self.fault.is_some()
                || self.recovering
                || self.stopped.get()
                || self.stop.is_stopped(),
            published: self.published,
        }
    }
    pub(crate) fn ready(&self) -> bool {
        self.ready
    }
    /// `waker` is woken by every script event (readiness, assignment,
    /// acceptance, fault), so a paused owner services the session without
    /// polling it.
    pub(crate) fn set_event_waker(&mut self, waker: &Waker) {
        if let Some(scripts) = &self.scripts {
            scripts.set_event_waker(waker);
        }
        self.event_waker = Some(waker.clone());
    }
    pub(crate) fn interval(&self) -> Duration {
        self.interval
    }
    pub(crate) fn presented(&mut self) {
        self.published = true;
    }

    fn register_owner(&mut self) -> Result<()> {
        let scripts = self.scripts.as_ref().context("script owner missing")?;
        self.signals = Some(termination::wake_scripts_on_stop(scripts)?);
        if let Some(control) = &self.control {
            control.register_script_stop(self.generation, scripts.signal_stop_fd()?)?;
            self.registered_control = true;
        }
        // Registration followed by this historical check closes the Stop race.
        if self.stopped.get() || self.stop.is_stopped() {
            scripts.request_stop();
        }
        Ok(())
    }

    fn diagnostic(&self, event: &str) -> Result<()> {
        let elapsed_ns = u64::try_from(self.began.elapsed().as_nanos())?;
        if let Some(control) = &self.control {
            control.script_lifecycle(event, self.generation, elapsed_ns)?;
        } else {
            eprintln!(
                "scene-script-lifecycle event={event} generation={} elapsed_ns={elapsed_ns}",
                self.generation
            );
        }
        Ok(())
    }

    fn acknowledged_working_tick(&mut self, now: Instant) {
        let since = self.budget_healthy_since.get_or_insert(now);
        if now.saturating_duration_since(*since) >= BUDGET_HEALTHY_INTERVAL {
            self.budget_restarts = 0;
        }
    }

    fn transport_fault(&mut self, error: WorkerError) -> Result<()> {
        let retry = match error {
            WorkerError::Script(wlr_script::ScriptError::BudgetExceeded)
                if self.published
                    && self.fault.is_none()
                    && !self.stopped.get()
                    && !self.stop.is_stopped()
                    && self.budget_restarts < BUDGET_RESTART_LIMIT =>
            {
                self.budget_restarts += 1;
                true
            }
            WorkerError::Timeout | WorkerError::Pipe | WorkerError::Exited | WorkerError::Spawn => {
                true
            }
            _ => false,
        };
        self.fail(error.to_string(), retry, Instant::now())
    }

    fn fault(&mut self, reason: String) -> Result<()> {
        self.fail(reason, false, Instant::now())
    }

    fn fail(&mut self, reason: String, retry: bool, now: Instant) -> Result<()> {
        self.budget_healthy_since = None;
        if let Some(scripts) = &self.scripts {
            scripts.request_stop();
        }
        if self.fault.is_none() {
            if let Some(control) = &self.control
                && self.published
            {
                control.source_degraded(&reason, self.generation)?;
            }
            eprintln!("scene script degraded: {reason}");
            self.fault = Some(reason);
            self.retry_at = (retry && self.published).then_some(now + RETRY_INTERVAL);
            if self.published {
                self.diagnostic("fault")?;
            }
        }
        if self.published {
            Ok(())
        } else {
            bail!(
                "initial scene script failed: {}",
                self.fault.as_deref().unwrap_or("unknown script fault")
            )
        }
    }

    pub(crate) fn update(&mut self, renderer: &mut SceneRenderer, active: bool) -> Result<()> {
        self.update_with(active, |slot, rgb| Ok(renderer.set_vec3(slot, rgb)?))
    }

    fn update_with(
        &mut self,
        active: bool,
        commit: impl FnOnce(Vec3Slot, [f32; 3]) -> Result<()>,
    ) -> Result<()> {
        self.update_at(active, Instant::now(), commit)
    }

    fn update_at(
        &mut self,
        active: bool,
        now: Instant,
        commit: impl FnOnce(Vec3Slot, [f32; 3]) -> Result<()>,
    ) -> Result<()> {
        if !active {
            self.budget_healthy_since = None;
        }
        if self.stopped.get() || self.stop.is_stopped() {
            self.request_stop();
            self.poll_retirement()?;
            return Ok(());
        }
        if self.fault.is_some() {
            // No new owner until both child reap and supervisor join are proven.
            self.poll_retirement()?;
            if !self.published {
                bail!("initial scene script is faulted");
            }
            if !active
                || self.retry_at.is_none_or(|deadline| now < deadline)
                || self.recipe.is_none()
            {
                return Ok(());
            }
            self.restart()?;
        }
        let Some(scripts) = self.scripts.as_mut() else {
            return Ok(());
        };
        if active != self.admission_active {
            scripts.set_admission(if active {
                Admission::Active
            } else {
                Admission::Paused
            });
            self.admission_active = active;
        }
        let event = match scripts.poll() {
            Ok(event) => event,
            Err(error) => return self.fault(format!("script host protocol: {error:#}")),
        };
        match event {
            None => Ok(()),
            Some(Event::Assignment(batch)) => {
                let transaction = batch.transaction();
                if transaction.generation != self.generation
                    || transaction.property != self.property
                    || transaction.sequence != self.sequence
                    || transaction.base_revision != self.revision
                    || batch.slot() != self.slot
                    || self.awaiting_ack
                {
                    return self.fault("stale script batch identity or revision".into());
                }
                let rgb = batch.rgb();
                if !rgb.iter().all(|component| component.is_finite()) {
                    return self.fault("nonfinite script batch".into());
                }
                let revision = self
                    .revision
                    .checked_add(1)
                    .context("script revision exhausted")?;
                self.sequence
                    .checked_add(1)
                    .context("script sequence exhausted")?;
                if let Err(error) = commit(self.slot, rgb) {
                    return self.fault(format!("renderer rejected script batch: {error:#}"));
                } // The only render-state mutation, after all guards.
                self.last_rgb = rgb;
                self.revision = revision;
                self.awaiting_ack = true;
                if let Err(error) = self
                    .scripts
                    .as_mut()
                    .context("script owner missing")?
                    .commit_receipt(batch, revision)
                {
                    return self.fault(format!("script ACK after committed RGB failed: {error:#}"));
                }
                Ok(())
            }
            Some(Event::Accepted {
                generation,
                revision,
            }) => {
                if generation != self.generation || revision != self.revision || !self.awaiting_ack
                {
                    return self.fault("stale script acceptance".into());
                }
                self.awaiting_ack = false;
                self.sequence = self
                    .sequence
                    .checked_add(1)
                    .context("script sequence exhausted")?;
                if self.ready && !self.recovering && active {
                    self.acknowledged_working_tick(now);
                }
                let initial_ready = !self.ready && !self.recovering;
                self.ready = true;
                if initial_ready {
                    // Only the VM's accepted committed transaction establishes
                    // this owned session; launch/registration are not ready.
                    self.diagnostic("ready")?;
                } else if self.recovering {
                    // Spawn and renderer commit alone cannot clear degraded health.
                    self.diagnostic("recovered")?;
                    self.recovering = false;
                }
                Ok(())
            }
            Some(Event::Fault(error)) => self.transport_fault(error),
        }
    }

    fn restart(&mut self) -> Result<()> {
        ensure!(
            self.scripts.is_none(),
            "previous script owner is still held"
        );
        ensure!(
            !self.stopped.get() && !self.stop.is_stopped(),
            "script restart after Stop"
        );
        let generation = self
            .generation
            .checked_add(1)
            .context("script generation exhausted")?;
        let mut recipe = self.recipe.take().context("reaped script recipe missing")?;
        // Only the new VM input changes; last-good renderer state remains intact.
        recipe.module.initial_vec3 = self.last_rgb;
        let scripts = SceneScripts::spawn_preserving(
            recipe.executable,
            InstanceSpec {
                module: recipe.module,
                generation: NonZeroU64::new(generation).context("zero script generation")?,
                clock: self.clock,
                max_fps: self.fps,
            },
        );
        self.generation = generation;
        let scripts = match scripts {
            Ok(scripts) => scripts,
            Err(failure) => {
                self.recipe = Some(failure.recipe);
                self.fault = None;
                return self.fail(
                    format!("script restart preparation failed: {:#}", failure.error),
                    true,
                    Instant::now(),
                );
            }
        };
        if let Some(waker) = &self.event_waker {
            scripts.set_event_waker(waker);
        }
        self.scripts = Some(scripts);
        self.generation = generation;
        self.sequence = 1;
        self.revision = 0;
        self.awaiting_ack = false;
        self.admission_active = false;
        self.fault = None;
        self.retry_at = None;
        self.recovering = true;
        if let Err(primary) = self.register_owner() {
            let cleanup = self.stop_and_retire();
            return crate::web::finish(Err(primary), cleanup);
        }
        self.diagnostic("restart")
    }

    /// Capture uses the same batch/commit/ACK path, with no active tick admission.
    pub(crate) fn prepare_capture(&mut self, renderer: &mut SceneRenderer) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !self.ready {
            self.update(renderer, false)?;
            ensure!(
                Instant::now() < deadline,
                "initial script capture preparation deadline elapsed"
            );
            if !self.ready {
                thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(())
    }

    fn poll_retirement(&mut self) -> Result<bool> {
        ensure!(!self.retirement_unconfirmed, "{RETIRE_UNCONFIRMED}");
        if let Some(scripts) = self.scripts.as_mut() {
            let Some(retired) = scripts.poll_retirement()? else {
                return Ok(false);
            };
            // The adapter returned proof of child reap AND thread join. Stop action
            // removal precedes release of its duplicate fd and restoration of recipe.
            self.signals.take();
            if self.registered_control {
                if let Some(control) = &self.control {
                    control.clear_script_stop(self.generation);
                }
                self.registered_control = false;
            }
            self.scripts.take();
            self.recipe = Some(retired);
            if self.retry_at.is_some()
                && let Err(error) = self
                    .diagnostic("retired")
                    .context("sending retired scene script diagnostic")
            {
                self.record_retirement_error(error);
            }
        }
        // Even after a diagnostic failure, hand back the recipe when Stop requires it.
        if let Err(error) = self.return_recipe() {
            self.record_retirement_error(error);
        }
        self.retirement_result()?;
        Ok(true)
    }

    fn record_retirement_error(&mut self, error: anyhow::Error) {
        self.retirement_error = Some(match self.retirement_error.take() {
            Some(first) => format!("{first}. Additionally, {error:#}"),
            None => format!("{error:#}"),
        });
    }

    fn retirement_result(&self) -> Result<()> {
        if let Some(error) = &self.retirement_error {
            bail!("{error}");
        }
        Ok(())
    }

    fn return_recipe(&mut self) -> Result<()> {
        if self.retry_at.is_some() && !self.stopped.get() && !self.stop.is_stopped() {
            return Ok(());
        }
        if let Some(mut retired) = self.recipe.take() {
            // Surface reconstruction starts from the authored scene defaults.
            retired.module.initial_vec3 = self.initial_rgb;
            self.returned
                .take()
                .context("reaped script recipe return slot missing")?
                .try_send(retired)
                .map_err(|_| {
                    anyhow::anyhow!("reaped script recipe could not return to its factory")
                })?;
        }
        Ok(())
    }

    pub(crate) fn request_stop(&self) {
        self.stopped.set(true);
        if let Some(scripts) = &self.scripts {
            scripts.request_stop();
        }
    }

    /// Requests Stop and waits up to [`RETIRE_WAIT`] for proof of retirement.
    ///
    /// The deadline governs the wait even when Stop is already set. On timeout,
    /// the process retains the owner and its wake registrations. A clean
    /// terminal receipt requires success.
    ///
    /// # Errors
    /// Returns an error for unconfirmed retirement, a failed cleanup report, or
    /// failure to send the retirement diagnostic or return the recipe after reap.
    /// A later poll preserves failures after confirmed retirement.
    pub(crate) fn stop_and_retire(&mut self) -> Result<()> {
        self.stop_and_retire_with_wait(RETIRE_WAIT)
    }

    fn stop_and_retire_with_wait(&mut self, wait: Duration) -> Result<()> {
        ensure!(!self.retirement_unconfirmed, "{RETIRE_UNCONFIRMED}");
        self.request_stop();
        let began = Instant::now();
        let deadline = began + wait;
        let report_at = began + wait.min(Duration::from_millis(500));
        let mut report = None;
        let mut last_poll_error = None;
        loop {
            let result = self.poll_retirement();
            if self.scripts.is_none() {
                if let Some(Err(error)) = report {
                    self.record_retirement_error(error);
                    return self.retirement_result();
                }
                return result.map(|_| ());
            }
            if let Err(error) = result {
                last_poll_error = Some(error);
            }
            let now = Instant::now();
            if report.is_none() && now >= report_at {
                eprintln!(
                    "scene script retirement unconfirmed; retaining owned recovery resources"
                );
                let reason = "scene script child/thread retirement remains unconfirmed; retaining source owner";
                report = Some(self.control.as_ref().map_or(Ok(()), |control| {
                    control
                        .cleanup_unconfirmed(reason)
                        .context("sending cleanup-unconfirmed to the manager")
                }));
            }
            if now >= deadline {
                break;
            }
            let delay = if report.is_some() {
                Duration::from_millis(250)
            } else {
                Duration::from_millis(1)
            };
            thread::sleep(
                deadline
                    .min(now + delay)
                    .saturating_duration_since(Instant::now()),
            );
        }

        UNCONFIRMED
            .lock()
            .expect("unconfirmed scene script owners lock poisoned")
            .push((
                self.scripts
                    .take()
                    .expect("an unconfirmed retirement still has its script owner"),
                self.signals.take(),
            ));
        self.retirement_unconfirmed = true;

        let error = match last_poll_error {
            Some(failure) => {
                format!("{RETIRE_UNCONFIRMED}. Last retirement poll failed with {failure:#}")
            }
            None => RETIRE_UNCONFIRMED.to_owned(),
        };
        match report {
            Some(Err(failure)) => Err(anyhow::anyhow!("{error}. {failure:#}")),
            _ => Err(anyhow::Error::msg(error)),
        }
    }
}

#[cfg(test)]
#[path = "../tests/scene_script_host/lifecycle.rs"]
mod tests;

#[cfg(test)]
mod measurement_binding_tests {
    use super::*;

    #[test]
    fn repeated_budget_faults_exhaust_recovery_despite_one_good_tick() {
        let mut session = observed_session();
        let began = Instant::now();
        for attempt in 0..=BUDGET_RESTART_LIMIT {
            let before = Instant::now();
            session
                .transport_fault(WorkerError::Script(wlr_script::ScriptError::BudgetExceeded))
                .unwrap();
            assert_eq!(session.last_rgb, [1.; 3], "last-good render value survives");
            assert!(session.fault.is_some());
            if attempt < BUDGET_RESTART_LIMIT {
                let retry = session.retry_at.expect("bounded retry must be scheduled");
                assert!(retry >= before + RETRY_INTERVAL);
                assert!(retry <= Instant::now() + RETRY_INTERVAL);
                let count = session.budget_restarts;
                // Re-polling the same fault must not consume another attempt.
                session
                    .transport_fault(WorkerError::Script(wlr_script::ScriptError::BudgetExceeded))
                    .unwrap();
                assert_eq!(session.retry_at, Some(retry));
                assert_eq!(session.budget_restarts, count);
                // Init success and one working tick do not end an episode.
                session.fault = None;
                session.retry_at = None;
                session.generation += 1;
                session.ready = true;
                session
                    .acknowledged_working_tick(began + Duration::from_secs(u64::from(attempt) * 2));
                assert_eq!(session.budget_restarts, count);
            } else {
                assert!(session.retry_at.is_none(), "fourth overrun is terminal");
                assert_eq!(session.budget_restarts, BUDGET_RESTART_LIMIT);
            }
        }
    }

    #[test]
    fn initial_and_stopped_budget_faults_never_schedule_recovery() {
        let mut initial = observed_session();
        initial.published = false;
        assert!(
            initial
                .transport_fault(WorkerError::Script(wlr_script::ScriptError::BudgetExceeded))
                .is_err()
        );
        assert!(initial.retry_at.is_none());
        assert_eq!(initial.budget_restarts, 0);
        let mut stopped = observed_session();
        stopped.request_stop();
        stopped
            .transport_fault(WorkerError::Script(wlr_script::ScriptError::BudgetExceeded))
            .unwrap();
        assert!(stopped.retry_at.is_none());
        assert_eq!(stopped.budget_restarts, 0);
    }

    #[test]
    fn stable_working_ticks_open_a_new_budget_recovery_episode() {
        let mut session = observed_session();
        session.budget_restarts = BUDGET_RESTART_LIMIT;
        let began = Instant::now();
        for milliseconds in [0, 1000, 2000, 3000, 4999] {
            session.acknowledged_working_tick(began + Duration::from_millis(milliseconds));
            assert_eq!(session.budget_restarts, BUDGET_RESTART_LIMIT);
        }
        session.acknowledged_working_tick(began + Duration::from_secs(5));
        assert_eq!(session.budget_restarts, 0);
        session
            .transport_fault(WorkerError::Script(wlr_script::ScriptError::BudgetExceeded))
            .unwrap();
        assert!(
            session.retry_at.is_some(),
            "later transient starts a fresh episode"
        );
        assert_eq!(session.budget_restarts, 1);
        assert!(session.budget_healthy_since.is_none());
    }

    #[test]
    fn pause_and_fault_interrupt_the_stable_tick_span() {
        let mut session = observed_session();
        session.budget_restarts = 2;
        let began = Instant::now();
        session.acknowledged_working_tick(began);
        session
            .update_at(false, began + Duration::from_secs(4), |_, _| {
                panic!("paused commit")
            })
            .unwrap();
        assert!(session.budget_healthy_since.is_none());
        session.acknowledged_working_tick(began + Duration::from_secs(10));
        assert_eq!(
            session.budget_restarts, 2,
            "paused time is not healthy ticks"
        );
        session
            .transport_fault(WorkerError::Script(wlr_script::ScriptError::BudgetExceeded))
            .unwrap();
        assert_eq!(session.budget_restarts, 3);
        assert!(session.budget_healthy_since.is_none());
    }

    pub(super) fn observed_session() -> Session {
        let module = wlr_content::PropertyModule::tint_color(
            wlr_content::PropertyIdentity {
                object_index: 0,
                effect_index: 0,
                pass_index: 0,
            },
            wlr_content::Vec3Target::TintColor {
                image: 0,
                effect: 0,
            },
            "export function update(value) { return value; }".into(),
            [1.; 3],
        )
        .expect("CPU property fixture");
        Session {
            scripts: None,
            returned: None,
            signals: None,
            control: None,
            registered_control: false,
            retirement_unconfirmed: false,
            retirement_error: None,
            generation: 7,
            slot: module.slot,
            property: PropertyId {
                object: 0,
                effect: 0,
                pass: 0,
            },
            sequence: 12,
            revision: 10,
            awaiting_ack: false,
            ready: true,
            published: true,
            fault: None,
            interval: Duration::from_secs_f64(1. / 60.),
            admission_active: true,
            clock: ClockPolicy::Wall,
            fps: 60,
            initial_rgb: [1.; 3],
            last_rgb: [1.; 3],
            recipe: None,
            retry_at: None,
            budget_restarts: 0,
            budget_healthy_since: None,
            recovering: false,
            stopped: Cell::new(false),
            stop: wlr_platform::StopToken::default(),
            began: Instant::now(),
            event_waker: None,
        }
    }

    #[test]
    fn animated_transactions_do_not_change_observed_configuration_identity() {
        let mut session = observed_session();
        let first = session.measurement_binding();
        session.revision += 1;
        session.sequence += 1;
        session.awaiting_ack = true;
        session.last_rgb = [0.2, 0.4, 0.6];
        let second = session.measurement_binding();
        assert_eq!(
            (first.generation, first.configuration_revision),
            (second.generation, second.configuration_revision)
        );
        assert_eq!(second.transaction_revision, first.transaction_revision + 1);
        assert!(second.ready && !second.degraded && second.published);
        assert!(
            session.awaiting_ack,
            "observation must not acknowledge a transaction"
        );
        assert_eq!(
            session.last_rgb,
            [0.2, 0.4, 0.6],
            "observation must not mutate authored values"
        );
    }

    #[test]
    fn recovery_fault_and_stop_remain_observable_despite_historical_publication() {
        let mut session = observed_session();
        let first_generation = session.measurement_binding().generation;
        session.generation += 1;
        session.revision = 0;
        session.recovering = true;
        let recovered = session.measurement_binding();
        assert_ne!(recovered.generation, first_generation);
        assert!(
            recovered.published && recovered.degraded,
            "old publication cannot certify a recovered generation"
        );
        session.recovering = false;
        session.fault = Some("transport exited".into());
        assert!(session.measurement_binding().degraded);
        session.fault = None;
        session.stopped.set(true);
        assert!(session.measurement_binding().degraded);
        session.stopped.set(false);
        session.stop.stop();
        assert!(session.measurement_binding().degraded);
    }
}
