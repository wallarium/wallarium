//! Controller-owned audio source/output transactions, independent of render PIDs.
use super::*;
use crate::managed_audio::{self as audio, Command as AudioCommand, Event as AudioEvent};
use std::{collections::VecDeque, num::NonZeroU64};

const VISUAL_CUT_BUDGET: Duration = Duration::from_millis(100);
/// Key prefix of a Shared group's sound slot: `@shared:<id>`.
const GROUP_KEY: &str = "@shared:";

/// Group id of a Shared group's sound slot key.
pub(super) fn group_id(key: &str) -> Option<&str> {
    key.strip_prefix(GROUP_KEY)
}

/// The path identity captured when a source's recipe is prepared.
struct SourcePaths {
    project: PathBuf,
    assets: std::io::Result<Option<PathBuf>>,
}

impl SourcePaths {
    fn with_project(canonical_project: PathBuf, assets: Option<&Path>) -> Self {
        Self {
            project: canonical_project,
            assets: assets.map(Path::canonicalize).transpose(),
        }
    }

    fn same_source(&self, next: &Self) -> bool {
        self.project.as_os_str() == next.project.as_os_str()
            && matches!((&self.assets, &next.assets), (Ok(active), Ok(next)) if active == next)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Initial,
    Live,
    Preparing,
    Cancelling,
    RetiringProducer,
    Withdrawing,
    Fresh,
    AwaitCut,
    RetiringOld,
    Failed,
    Stopping,
}

pub(super) struct Slot {
    output: audio::Output,
    paths: SourcePaths,
    prepared_paths: Option<SourcePaths>,
    active_audible: bool,
    prepared_audible: Option<bool>,
    sink: Option<String>,
    actor_epoch: u64,
    active_request: u64,
    request: u64,
    phase: Phase,
    ready: bool,
    reserve_ready: bool,
    cut: Option<audio::CutReceipt>,
    initial_presented: bool,
    /// The old owner crossed the withdrawal boundary. Its worker matches the receipt.
    withdrawal: Option<Ticket>,
    critical_deadline: Option<Instant>,
    pending: VecDeque<AudioCommand>,
    buffered_events: VecDeque<AudioEvent>,
    failure: Option<String>,
    no_sources: bool,
    /// `request` is a Shared candidate with an empty recipe. The actor still
    /// belongs to `active_request` while it joins the cancelled producer.
    silent_candidate: bool,
    desktop_paused: bool,
    desktop_muted: bool,
    sent_desktop_muted: bool,
    finishing: bool,
    eos_finished: bool,
    final_audio: Option<(u64, u64)>,
    /// Degradation the actor reports through `AudioHealth` (decision `groups/status-audio-health-field`):
    /// the picture stays live, and a pending handover waits for recovery.
    health: Option<Degraded>,
    /// Playback rate the actor was told last (`Start::rate`, then
    /// `Command::SetRate`), in hundredths.
    rate: u16,
    /// Rate of the generation that plays (`active_request`); a cancelled
    /// replacement leaves it (`restore_active_rate`).
    active_rate: u16,
    /// Rate of the prepared replacement `request`, held back from the actor
    /// while it prepares: the output's one actor plays the running
    /// generation's sound under its picture until then. A Shared group's
    /// candidate sends it when its running generation retires
    /// (`handoff_group_audio`, decision `audio/group-rate-at-cut`), an
    /// independent replacement with its producer retirement (decision
    /// `audio/independent-rate-at-retirement`).
    cut_rate: Option<u16>,
    /// Audible playback rate the actor reported (`Event::RateApplied`), in
    /// hundredths; 1x from a 1x start, absent until a changed rate is heard.
    applied_rate: Option<u16>,
    /// The prepared source `request` is a Shared group's candidate generation
    /// and its running generation `active_request` has retired
    /// (`handoff_group_audio`, decision `shared/group-make-before-break`): the cut needs no
    /// visual withdrawal, the members already switched.
    generation_handoff: bool,
    /// The successor's old worker holds the transferred ledger entry until cut.
    /// The actor's active request still identifies the leaving source.
    handover_old_visual: Option<u64>,
    handover_tried: BTreeSet<String>,
    /// Transfer once the actor has discarded any uncut preparation and is healthy.
    handover_pending: bool,
}

/// The hosted sound of one launch before it starts
/// ([`Server::hosted_source`]): its source, the actor's end of the renderer's
/// clock and, for an independent output, the playback lease.
pub(super) struct HostedSource {
    output: String,
    actor_epoch: u64,
    key: audio::SourceKey,
    gain: audio::Gain,
    audible: bool,
    rate: u16,
    sink: Option<String>,
    paths: SourcePaths,
    recipe: audio::Recipe,
    clock: audio::ipc::Writer,
    lease: PathBuf,
    owned_group: Option<crate::audio::GroupClient>,
}

/// The sound of an independent output failed past its actor's retries and
/// was detached in place: the worker keeps its picture on local time and runs
/// without sound until the next user action replaces it (decisions `groups/sound-failure-keeps-picture`, `audio/independent-sound-failure-keeps-picture`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Detached {
    pub reason: String,
    pub since: Instant,
}

/// Tells a running root — an independent worker or a Shared group root — to
/// drop its hosted sound clock and continue the picture on local time from
/// the last hosted position (decision `groups/sound-failure-keeps-picture`). The root no longer hosts sound.
pub(super) fn detach_root_audio(worker: &mut Worker, reason: &str) -> Result<()> {
    worker.command_value(
        "audio-detach",
        "reason",
        json!(reason.chars().take(512).collect::<String>()),
        Instant::now() + Duration::from_millis(50),
    )?;
    worker.audio_hosted = false;
    Ok(())
}

/// Detaches the failed sound of the independent `worker` in place: the
/// picture goes on without it and the status says why. `false` when the
/// worker is failing itself or cannot take the command.
fn detach_worker_audio(name: &str, worker: &mut Worker, reason: &str) -> bool {
    if !worker.audio_hosted
        || matches!(
            worker.stage,
            Stage::Retiring | Stage::Failed | Stage::CleanupUnconfirmed
        )
        || worker.error.is_some()
        || worker.exit.is_some()
    {
        return false;
    }
    if let Err(error) = detach_root_audio(worker, reason) {
        eprintln!("manager output {name}: sound detach failed: {error:#}");
        return false;
    }
    worker.audio_detached = Some(Detached {
        reason: reason.chars().take(512).collect(),
        since: Instant::now(),
    });
    eprintln!(
        "manager output {name}: {}: sound failed, the picture keeps running without sound: {reason}",
        group_runtime::AUDIO_DISABLED_CODE
    );
    true
}

/// The actor recovers its audio path; the picture keeps running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Degraded {
    pub reason: &'static str,
    pub since: Instant,
    pub attempts: u32,
}

/// Wire name of a degradation reason in status.
fn degrade_reason(reason: audio::DegradeReason) -> &'static str {
    match reason {
        audio::DegradeReason::Starved => "starved",
        audio::DegradeReason::BackendUnavailable => "backend-unavailable",
        audio::DegradeReason::SuspendGap => "suspend-gap",
        audio::DegradeReason::DecoderFailed => "decoder-failed",
    }
}

impl Slot {
    fn completing_visual_handoff(&self, ticket: Ticket) -> bool {
        self.request == ticket.request
            && matches!(
                self.phase,
                Phase::Fresh | Phase::AwaitCut | Phase::RetiringOld
            )
    }

    pub(super) fn holds_audible_playback(&self) -> bool {
        // Even a stopping actor can still own the output until retirement.
        !self.output.exiting()
            && !self.no_sources
            && !self.eos_finished
            && (self.active_audible || self.prepared_audible == Some(true))
    }

    /// Whether the slot's currently serving source is audible before desktop mute.
    pub(super) fn serves_audible_playback(&self) -> bool {
        self.active_audible
            && self.initial_presented
            && !matches!(self.phase, Phase::Initial | Phase::Failed)
            && self.holds_audible_playback()
    }

    /// The current degradation reported by the actor, if any.
    pub(super) fn degraded(&self) -> Option<&Degraded> {
        self.health.as_ref()
    }
    /// The audible playback rate the actor reported (status
    /// `applied_playback_rate`); a value off the schema grid is none.
    pub(super) fn applied_playback_rate(&self) -> Option<wlr_control::protocol::PlaybackRate> {
        self.applied_rate
            .and_then(wlr_control::protocol::PlaybackRate::from_hundredths)
    }
    /// Tells the actor a new playback rate; nothing when it already plays it.
    /// The status keeps the old applied rate until the actor hears the new one.
    fn set_rate(&mut self, rate: u16) -> Result<()> {
        if self.rate == rate {
            return Ok(());
        }
        self.send(AudioCommand::SetRate(rate))?;
        self.rate = rate;
        Ok(())
    }
    /// A cancelled replacement leaves the generation that plays at its own
    /// rate. A replacement's rate leaves the slot (`cut_rate`) only at its
    /// irreversible step, so this is a no-op kept as a guard.
    fn restore_active_rate(&mut self) -> Result<()> {
        self.cut_rate = None;
        self.set_rate(self.active_rate)
    }
    /// The prepared source `request` now plays with its captured settings.
    fn activate_request(&mut self) {
        self.active_request = self.request;
        self.active_rate = self.rate;
        if let Some(paths) = self.prepared_paths.take() {
            self.paths = paths;
        }
        if let Some(audible) = self.prepared_audible.take() {
            self.active_audible = audible;
        }
    }
    /// Applies one `AudioHealth` report of the slot's current request.
    fn observe_health(&mut self, request: NonZeroU64, health: audio::AudioHealth, now: Instant) {
        if request.get() != self.request && request.get() != self.active_request {
            return;
        }
        self.health = match health {
            audio::AudioHealth::Degraded {
                reason,
                since_ms,
                attempt,
            } => Some(Degraded {
                reason: degrade_reason(reason),
                since: now
                    .checked_sub(Duration::from_millis(since_ms))
                    .unwrap_or(now),
                attempts: attempt,
            }),
            audio::AudioHealth::Recovered { .. } => None,
        };
    }
    fn send(&mut self, command: AudioCommand) -> Result<()> {
        ensure!(self.pending.len() < 8, "audio intent queue exceeded");
        self.pending.push_back(command);
        self.flush()
    }
    /// The wallpaper's volume (above 0) or mute changed live: the actor
    /// scales the playing and the prepared source alike.
    pub(super) fn set_wallpaper_gain(
        &mut self,
        sound: &crate::config::WallpaperAudio,
    ) -> Result<()> {
        ensure!(
            !matches!(self.phase, Phase::Failed | Phase::Stopping),
            "the wallpaper sound is stopping"
        );
        let gain = audio::Gain::new(f32::from(sound.volume) / 100., sound.mute)?;
        self.send(AudioCommand::SetGain(gain))?;
        let audible = sound.audible() && !sound.mute;
        self.active_audible = audible;
        if self.prepared_audible.is_some() {
            self.prepared_audible = Some(audible);
        }
        Ok(())
    }
    fn set_desktop_muted(&mut self, muted: bool) -> Result<()> {
        self.desktop_muted = muted;
        // Initial audio cannot play before InitialPresented. Other non-live
        // phases can still play the old generation, including during handover.
        if !matches!(self.phase, Phase::Failed | Phase::Stopping)
            && (self.phase != Phase::Initial || self.initial_presented)
        {
            self.flush_desktop_mute()?;
        }
        Ok(())
    }
    fn flush_desktop_mute(&mut self) -> Result<()> {
        if self.sent_desktop_muted != self.desktop_muted {
            self.send(AudioCommand::SetMuted(self.desktop_muted))?;
            self.sent_desktop_muted = self.desktop_muted;
        }
        Ok(())
    }
    fn initial_presented(&mut self, muted: bool) -> Result<()> {
        // The actor can open its output as soon as it receives InitialPresented.
        self.desktop_muted = muted;
        self.flush_desktop_mute()?;
        self.send(AudioCommand::InitialPresented(nonzero(self.request)?))?;
        self.initial_presented = true;
        Ok(())
    }
    fn flush(&mut self) -> Result<()> {
        while let Some(command) = self.pending.pop_front() {
            match self.output.command(command) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(command)) => {
                    self.pending.push_front(command);
                    break;
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    // The receiver drops after the actor's last report. Save
                    // those reports in order for advance_audio.
                    while let Some(event) = self.output.event() {
                        self.buffered_events.push_back(event);
                    }
                    // Only an empty recipe of its own source ends the actor cleanly.
                    let empty_recipe = self.no_sources
                        || self.buffered_events.iter().any(|event| {
                            matches!(event, AudioEvent::NoSources(request) if request.get() == self.active_request)
                        });
                    let faulted = self
                        .buffered_events
                        .iter()
                        .any(|event| matches!(event, AudioEvent::Fault(_)));
                    ensure!(empty_recipe && !faulted, "owned audio actor ended");
                    self.pending.clear();
                    break;
                }
            }
        }
        Ok(())
    }
    fn event(&mut self) -> Option<AudioEvent> {
        self.buffered_events
            .pop_front()
            .or_else(|| self.output.event())
    }
    /// Opens the actor's cut window once the candidate has presented.
    fn open_cut_window(&mut self) -> Result<()> {
        let deadline = Instant::now() + VISUAL_CUT_BUDGET;
        self.critical_deadline = Some(deadline);
        self.send(AudioCommand::VisualWindow {
            request: nonzero(self.request)?,
            deadline,
        })
    }
    fn stop(&mut self) {
        self.output.stop();
        self.phase = Phase::Stopping;
        self.pending.clear();
    }
    fn cancel_preparation(&mut self) -> Result<()> {
        if self.phase == Phase::Preparing {
            self.send(AudioCommand::CancelPreparation(nonzero(self.request)?))?;
            self.phase = Phase::Cancelling;
            self.generation_handoff = false;
            // The playing source gets its rate back now, not at the ACK.
            self.restore_active_rate()?;
        }
        Ok(())
    }
    /// Whether `assignment` with its wallpaper's `sound` can reuse this
    /// actor: the same sink, and a Shared process or the same source
    /// (decisions `audio/owner-per-group`, `audio/sound-belongs-to-wallpaper`).
    fn matches_assignment(
        &self,
        assignment: &Assignment,
        sound: &crate::config::WallpaperAudio,
        paths: &SourcePaths,
    ) -> bool {
        self.sink == sound.sink
            && (group_id(&assignment.output).is_some() || self.paths.same_source(paths))
    }
    /// Steady playback: nothing here needs the dispatch loop until the actor
    /// sends an event. Any other state is serviced on the loop's poll tick.
    pub(super) fn settled(&self) -> bool {
        self.phase == Phase::Live
            && self.pending.is_empty()
            && self.critical_deadline.is_none()
            && self.withdrawal.is_none()
            && !self.handover_pending
            && !self.finishing
            && !self.eos_finished
            && !self.no_sources
            && !self.output.exiting()
    }
    /// CPU test input only: a live controller audio slot on a synthetic
    /// actor channel, as a group root has once its audio is permitted.
    #[cfg(test)]
    pub(super) fn test_live(
        output: audio::Output,
        project: &Path,
        assets: Option<&Path>,
        request: u64,
    ) -> Self {
        Self {
            output,
            paths: SourcePaths::with_project(
                crate::audio::canonical_project(project).unwrap(),
                assets,
            ),
            prepared_paths: None,
            active_audible: true,
            prepared_audible: None,
            sink: None,
            actor_epoch: request,
            active_request: request,
            request,
            phase: Phase::Live,
            ready: true,
            reserve_ready: false,
            cut: None,
            initial_presented: true,
            withdrawal: None,
            critical_deadline: None,
            pending: VecDeque::new(),
            buffered_events: VecDeque::new(),
            failure: None,
            no_sources: false,
            silent_candidate: false,
            desktop_paused: false,
            desktop_muted: false,
            sent_desktop_muted: false,
            finishing: false,
            eos_finished: false,
            final_audio: None,
            health: None,
            rate: wlr_audio::tempo::RATE_ONE,
            active_rate: wlr_audio::tempo::RATE_ONE,
            cut_rate: None,
            applied_rate: Some(wlr_audio::tempo::RATE_ONE),
            generation_handoff: false,
            handover_old_visual: None,
            handover_tried: BTreeSet::new(),
            handover_pending: false,
        }
    }
    /// CPU test input for an initial source awaiting the actor's readiness event.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_initial(output: audio::Output, project: &Path, request: u64) -> Self {
        let mut slot = Self::test_live(output, project, None, request);
        slot.phase = Phase::Initial;
        slot.ready = false;
        slot.initial_presented = false;
        slot
    }

    /// CPU test input only: [`Self::test_live`] of generation `running` with
    /// the source of its replacement `candidate` prepared
    /// next to it, not ready yet.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_group_candidate(
        output: audio::Output,
        project: &Path,
        running: u64,
        candidate: u64,
    ) -> Self {
        let mut slot = Self::test_live(output, project, None, running);
        slot.request = candidate;
        slot.phase = Phase::Preparing;
        slot.ready = false;
        slot.reserve_ready = false;
        slot
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_hold_cut_rate(&mut self, rate: u16) {
        self.cut_rate = Some(rate);
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_mute_active_source(&mut self) {
        self.active_audible = false;
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_set_cut_deadline(&mut self, deadline: Instant) {
        self.critical_deadline = Some(deadline);
    }
    #[cfg(test)]
    pub(super) fn test_actor_retired(&mut self) {
        self.output.cpu_retirement(None);
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_actor_failed(&mut self, reason: &str) {
        self.output.cpu_retirement(Some(reason.into()));
    }
    /// CPU test view: the layers the stopped actor returned, once it joined.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_returned_layers(&mut self) -> Option<audio::CarriedLayers> {
        let retired = self.output.poll_join().expect("the actor joins cleanly");
        retired.and_then(|retired| retired.layers.clone())
    }
    /// CPU test view: phase, the generation that plays, the generation whose
    /// source is in the slot, and whether a group handoff is underway.
    #[cfg(test)]
    pub(super) fn test_view(&self) -> (String, u64, u64, bool) {
        (
            format!("{:?}", self.phase),
            self.active_request,
            self.request,
            self.generation_handoff,
        )
    }
    pub(super) fn status(&self) -> Value {
        json!({"owner_pid":std::process::id(),"actor_epoch":self.actor_epoch,"phase":format!("{:?}",self.phase),
            "active_request":self.active_request,"candidate_request":self.request,
            "ready":self.ready,"real_reserve_ready":self.reserve_ready,
            "cut":self.cut.map(audio::CutReceipt::value),"failure":self.failure,
            "pending_intents":self.pending.len(),"no_sources":self.no_sources,"pause_requested":self.desktop_paused,"desktop_pause_requested":self.desktop_paused,
            "finishing":self.finishing,"server_tail_drained":self.eos_finished,
            "sealed_final_accepted_boundary":self.final_audio.map(|(generation,frame)|json!({"generation":generation,"output_frame":frame}))})
    }
}

impl Server {
    /// An assignment departing its playback group must clear the old slot
    /// before the replacement can prepare (decision `audio/manager-sound-handover`).
    pub(super) fn output_audio_launch_ready(&mut self, assignment: &Assignment) -> bool {
        let name = assignment.output.as_str();
        let Some(slot) = self.audio.get(name) else {
            return true;
        };
        match slot.phase {
            Phase::Failed => {
                self.stop_controller_audio(name);
                return false;
            }
            Phase::Stopping | Phase::Cancelling => return false,
            _ => {}
        }
        let sound = self.wallpaper_audio_for(assignment);
        let Some(slot) = self.audio.get(name) else {
            return true;
        };
        if sound.audible()
            && crate::audio::native_output_available()
            && let Ok(project) = crate::audio::canonical_project(&assignment.project)
            && crate::project_selection::resolve(&project, &assignment.dependencies)
                .is_ok_and(|resolved| resolved.project().kind() == wlr_content::ProjectKind::Scene)
            && slot.matches_assignment(
                assignment,
                &sound,
                &SourcePaths::with_project(project, assignment.assets.as_deref()),
            )
        {
            return slot.phase == Phase::Live && !slot.handover_pending;
        }
        if let Some(worker) = self.active.get_mut(name)
            && worker.audio_hosted
            && let Err(error) = detach_root_audio(worker, "assignment left the playback group")
        {
            eprintln!("manager output {name}: detaching departing audio clock: {error:#}");
        }
        self.hand_over_or_stop_output_sound(name);
        !self.audio.contains_key(name)
    }

    /// CPU test input only: [`Self::hosted_source`] started at once.
    #[cfg(test)]
    pub(super) fn prepare_controller_audio(
        &mut self,
        assignment: &Assignment,
        ticket: Ticket,
        endpoint: &str,
    ) -> Result<Option<std::os::unix::net::UnixDatagram>> {
        let sound = self.wallpaper_audio_for(assignment);
        let Some((source, receiver)) =
            self.hosted_source(assignment, &sound, ticket, endpoint, None)?
        else {
            return Ok(None);
        };
        self.start_hosted_source(source, audio::Resume::default())?;
        Ok(receiver)
    }
    /// Starts the hosted sound of a Shared root that runs already, on the
    /// clock its bootstrap announced; its content starts from the beginning.
    pub(super) fn prepare_group_audio(
        &mut self,
        assignment: &Assignment,
        sound: &crate::config::WallpaperAudio,
        ticket: Ticket,
        endpoint: &str,
        clock: Option<audio::ipc::Writer>,
    ) -> Result<()> {
        if let Some((source, _)) = self.hosted_source(assignment, sound, ticket, endpoint, clock)? {
            self.start_hosted_source(source, audio::Resume::default())?;
        }
        Ok(())
    }
    /// Decides whether the manager hosts the sound of launch `ticket` and
    /// takes what that needs, without a sound yet: the renderer's clock
    /// endpoint goes out with the launch, and where the sound starts is known
    /// only once a process took it ([`Self::start_hosted_source`]).
    pub(super) fn hosted_source(
        &mut self,
        assignment: &Assignment,
        sound: &crate::config::WallpaperAudio,
        ticket: Ticket,
        endpoint: &str,
        provided: Option<audio::ipc::Writer>,
    ) -> Result<Option<(HostedSource, Option<std::os::unix::net::UnixDatagram>)>> {
        // Resolve the recipe and take the lease from the same selected directory.
        let project = crate::audio::canonical_project(&assignment.project)?;
        let resolved = crate::project_selection::resolve(&project, &assignment.dependencies)?;
        // The wallpaper's sound and its playback lease, both by the wallpaper
        // key: the canonical base project (decision `audio/sound-belongs-to-wallpaper`).
        let lease = resolved.base_root().to_owned();
        let hosted = resolved.project().kind() == wlr_content::ProjectKind::Scene
            && sound.audible()
            && crate::audio::native_output_available();
        // The actor scales the sound and the hosted clock.
        let rate = assignment.rate().hundredths();
        if !hosted {
            ensure!(
                !self.audio.contains_key(&assignment.output),
                "stop owned Scene audio before changing playback mode"
            );
            return Ok(None);
        }
        // A new independent output hosts audio only if it owns the playback group
        // now. Otherwise its actor would wait for the lease without ever cutting
        // media, and the renderer could neither confirm nor advance its clock.
        // The non-owner renders on its own clock without sound (decision
        // `audio/manager-sound-handover`).
        let owned_group = if provided.is_none() && !self.audio.contains_key(&assignment.output) {
            let policy = crate::audio::GroupPolicy::new(&lease, None)?;
            let Some(client) = policy.acquire_owned()? else {
                eprintln!(
                    "output {} renders without sound while its playback group's owner plays it",
                    assignment.output
                );
                return Ok(None);
            };
            Some(client)
        } else {
            None
        };
        let actor_epoch = self
            .audio
            .get(&assignment.output)
            .map_or(ticket.request, |slot| slot.actor_epoch);
        self.recovery
            .bind_audio(&assignment.output, ticket.request, actor_epoch);
        let key = audio::SourceKey::new(ticket.request, ticket.request)?;
        let audible = sound.audible() && !sound.mute;
        let gain = audio::Gain::new(f32::from(sound.volume) / 100., sound.mute)?;
        let paths = SourcePaths::with_project(project, assignment.assets.as_deref());
        let recipe = audio::Recipe {
            // The actor compares continuation recipes by path. Leave unresolved
            // paths for the producer to diagnose when it opens the assets.
            assets: paths
                .assets
                .as_ref()
                .cloned()
                .unwrap_or_else(|_| assignment.assets.clone()),
            resolved,
        };
        let identity = audio::ipc::Identity::new(ticket.request, endpoint)?;
        let (clock, receiver) = match provided {
            Some(clock) => {
                ensure!(
                    clock.identity() == identity,
                    "group clock identity mismatch"
                );
                (clock, None)
            }
            None => {
                let (clock, receiver) = audio::ipc::Writer::pair(identity)?;
                (clock, Some(receiver))
            }
        };
        if let Some(slot) = self.audio.get(&assignment.output) {
            ensure!(
                slot.phase == Phase::Live && !slot.desktop_paused && !slot.finishing,
                "audio source is not ready for replacement"
            );
            ensure!(
                slot.matches_assignment(assignment, sound, &paths),
                "stop owned Scene audio before changing its sink or source"
            );
            ensure!(
                slot.handover_old_visual.is_none() || slot.paths.same_source(&paths),
                "audio handover source changed before preparation"
            );
            // Reserve this synchronous slot (and one for a rate change) before
            // declaring possible delivery. A later flush/disconnect error keeps
            // Submitted conservatively.
            ensure!(slot.pending.len() < 7, "audio intent queue exceeded");
        }
        Ok(Some((
            HostedSource {
                output: assignment.output.clone(),
                actor_epoch,
                key,
                gain,
                audible,
                rate,
                sink: sound.sink.clone(),
                paths,
                recipe,
                clock,
                lease,
                owned_group,
            },
            receiver,
        )))
    }

    /// Starts the sound of `source` for a renderer whose picture stands at
    /// `resume`: a new actor, or a replacement in the running one.
    pub(super) fn start_hosted_source(
        &mut self,
        source: HostedSource,
        resume: audio::Resume,
    ) -> Result<()> {
        let HostedSource {
            output: name,
            actor_epoch,
            key,
            gain,
            audible,
            rate,
            sink,
            paths,
            recipe,
            clock,
            lease,
            owned_group,
        } = source;
        let request = key.request();
        let key = key.starting_at(resume.position);
        let muted = self.desktop.muted();
        if let Some(slot) = self.audio.get_mut(&name) {
            let continuation = slot.handover_old_visual.is_some();
            if let Err(fault) = slot.set_desktop_muted(muted) {
                self.record_audio_command_failure(&name, &fault)?;
                return Err(fault);
            }
            // The replacement prepares while the running generation's
            // picture and sound play on, and the actor keeps one rate: the
            // new rate waits for the replacement's irreversible step
            // (decisions `audio/group-rate-at-cut`,
            // `audio/independent-rate-at-retirement`).
            slot.cut_rate = Some(rate);
            self.recovery.submit_audio(&name, request, actor_epoch);
            slot.send(AudioCommand::Prepare(Box::new(audio::Preparation {
                key,
                gain,
                recipe,
                clock,
                continuation,
                layers: resume.layers,
            })))?;
            slot.prepared_paths = Some(paths);
            slot.prepared_audible = Some(audible);
            slot.request = request;
            slot.phase = Phase::Preparing;
            slot.ready = false;
            slot.reserve_ready = false;
            slot.withdrawal = None;
        } else {
            let group = match owned_group {
                Some(client) => client,
                None => crate::audio::GroupPolicy::new(&lease, None)?.client(),
            };
            self.recovery.submit_audio(&name, request, actor_epoch);
            let output = match audio::Output::spawn(
                audio::Start {
                    key,
                    gain,
                    recipe,
                    group,
                    sink: sink.clone(),
                    clock,
                    rate,
                    muted,
                    layers: resume.layers,
                },
                self.waker.clone(),
            ) {
                Ok(output) => output,
                Err(error) => {
                    self.recovery
                        .failed_actor_spawn(&name, request, actor_epoch);
                    return Err(error);
                }
            };
            self.audio.insert(
                name,
                Slot {
                    output,
                    paths,
                    prepared_paths: None,
                    active_audible: audible,
                    prepared_audible: None,
                    sink,
                    actor_epoch,
                    active_request: request,
                    request,
                    phase: Phase::Initial,
                    ready: false,
                    reserve_ready: false,
                    cut: None,
                    initial_presented: false,
                    withdrawal: None,
                    critical_deadline: None,
                    pending: VecDeque::new(),
                    buffered_events: VecDeque::new(),
                    failure: None,
                    no_sources: false,
                    silent_candidate: false,
                    desktop_paused: false,
                    desktop_muted: muted,
                    sent_desktop_muted: muted,
                    finishing: false,
                    eos_finished: false,
                    final_audio: None,
                    health: None,
                    rate,
                    active_rate: rate,
                    cut_rate: None,
                    // The actor reports a rate once it is heard, never a 1x start.
                    applied_rate: (rate == wlr_audio::tempo::RATE_ONE).then_some(rate),
                    generation_handoff: false,
                    handover_old_visual: None,
                    handover_tried: BTreeSet::new(),
                    handover_pending: false,
                },
            );
        }
        Ok(())
    }

    /// Keeps the group's running sound when its owner leaves
    /// (decision `audio/manager-sound-handover`).
    /// The output the sound of `from` can move to (decision
    /// `audio/manager-sound-handover`), with its running worker's request.
    /// `visible`: only an output that is not paused by the desktop policy.
    fn sound_successor(&self, from: &str, visible: bool) -> Option<(Assignment, u64)> {
        let slot = self.audio.get(from).filter(|slot| {
            slot.phase == Phase::Live
                && slot.request == slot.active_request
                && !slot.finishing
                && !slot.eos_finished
                && !slot.no_sources
                && !slot.output.exiting()
        })?;
        // Without a display the successor's new process could not start: the
        // sound must not move to an output that will never play it.
        if self.quiesce.is_some() || self.launches_wait_for_display() {
            return None;
        }
        // `active` is ordered by output name. A successor needs the same
        // playback group and the project's and assets' captured path identity.
        self.active.iter().find_map(|(name, worker)| {
            if name == from
                || slot.handover_tried.contains(name)
                || group_id(name).is_some()
                || worker.stage != Stage::Active
                || worker.audio_hosted
                || worker.closed
                || worker.error.is_some()
                || worker.exit.is_some()
                || !self.enabled.contains(name)
                || self.candidates.contains_key(name)
                || self.audio.contains_key(name)
                || self.desired_group_of(name).is_some()
                || self.output_held_by_group(name)
                || self.recovery.closed(worker.ticket)
                || self.recovery.partial_output(name)
                || self.restart_pending(name)
                || self.launch_owed_for(name)
                || self.quarantine.iter().any(|worker| worker.output == *name)
                || (visible && self.output_desktop_paused(name))
            {
                return None;
            }
            let state = self.state.outputs.get(name)?;
            let assignment = state.confirmed.as_ref()?;
            if self.output_requires_recovery(name)
                || state.pending.is_some()
                || state.candidate.is_some()
                || self.desired.get(name) != Some(assignment)
                || !self.wallpaper_audio_for(assignment).audible()
                || self.wallpaper_audio_for(assignment).sink != slot.sink
            {
                return None;
            }
            let project = crate::audio::canonical_project(&assignment.project).ok()?;
            let paths = SourcePaths::with_project(project, assignment.assets.as_deref());
            if !slot.paths.same_source(&paths) {
                return None;
            }
            let resolved = crate::project_selection::resolve_assignment(assignment).ok()?;
            (resolved.project().kind() == wlr_content::ProjectKind::Scene)
                .then(|| (assignment.clone(), worker.ticket.request))
        })
    }

    fn hand_over_output_sound(&mut self, from: &str) -> Result<bool> {
        self.hand_over_output_sound_to(from, false)
    }

    fn hand_over_output_sound_to(&mut self, from: &str, visible: bool) -> Result<bool> {
        let Some((assignment, old_visual)) = self.sound_successor(from, visible) else {
            return Ok(false);
        };
        let muted = self.desktop.muted();
        let slot = self
            .audio
            .get_mut(from)
            .expect("the departing slot remains owned after selecting a successor");
        if let Err(fault) = slot.set_desktop_muted(muted) {
            self.record_audio_command_failure(from, &fault)?;
            return Ok(false);
        }
        if slot.desktop_paused {
            // The actor must run to recover and accept a continuation.
            slot.send(AudioCommand::Pause(false))?;
            slot.desktop_paused = false;
        }
        if slot.health.is_some() {
            slot.handover_pending = true;
            return Ok(true);
        }
        let to = assignment.output.as_str();
        self.recovery.transfer_audio(
            (
                from,
                slot.handover_old_visual.unwrap_or(slot.active_request),
            ),
            (to, old_visual),
            slot.actor_epoch,
        )?;
        let mut slot = self
            .audio
            .remove(from)
            .expect("the selected departing slot remains owned during the ledger transfer");
        slot.handover_old_visual = Some(old_visual);
        slot.handover_tried.insert(from.to_owned());
        slot.handover_tried.insert(to.to_owned());
        slot.handover_pending = false;
        slot.failure = None;
        self.audio.insert(to.to_owned(), slot);
        if let Err(error) = self.start_output_candidate(&assignment) {
            self.cancel_controller_candidate(to);
            self.refuse_output_audio_candidate(to, &bounded(&error));
            eprintln!("manager output {to}: starting audio handover from {from}: {error:#}");
        }
        Ok(true)
    }

    /// Whether the desktop policy pauses `name` (fullscreen, idle, lock…).
    pub(super) fn output_desktop_paused(&self, name: &str) -> bool {
        let power = self
            .desired
            .get(name)
            .map(|assignment| assignment.power)
            .unwrap_or_default();
        self.desktop.decide(name, &power).paused()
    }

    /// The sound holder `from`, a separate process, is paused by the desktop
    /// policy while its wallpaper plays on another, visible output: the sound
    /// moves there (decision `audio/manager-sound-handover`). `from` keeps
    /// its picture on local time without sound, and a resume does not take
    /// the sound back. `true` when the sound moved; otherwise the caller
    /// pauses it in place.
    pub(super) fn hand_over_paused_sound(&mut self, from: &str) -> bool {
        if group_id(from).is_some()
            || self
                .audio
                .get(from)
                .is_none_or(|slot| slot.handover_pending || slot.handover_old_visual.is_some())
            || self.sound_successor(from, true).is_none()
        {
            return false;
        }
        let Some(worker) = self
            .active
            .get_mut(from)
            .filter(|worker| worker.stage == Stage::Active && worker.audio_hosted)
        else {
            return false;
        };
        if let Err(error) = detach_root_audio(
            worker,
            "the output paused; its sound moved to a visible output",
        ) {
            eprintln!("manager output {from}: keeping the sound of the paused output: {error:#}");
            return false;
        }
        match self.hand_over_output_sound_to(from, true) {
            Ok(true) => true,
            Ok(false) => false,
            Err(error) => {
                eprintln!(
                    "manager output {from}: moving the sound of the paused output: {error:#}"
                );
                false
            }
        }
    }

    pub(super) fn hand_over_or_stop_output_sound(&mut self, name: &str) {
        if let Some(slot) = self.audio.get_mut(name)
            && matches!(slot.phase, Phase::Preparing | Phase::Cancelling)
            && !slot.generation_handoff
        {
            if slot.cancel_preparation().is_ok() {
                slot.handover_pending = true;
            } else {
                slot.stop();
            }
            return;
        }
        match self.hand_over_output_sound(name) {
            Ok(true) => return,
            Ok(false) => {}
            Err(error) => eprintln!("manager output {name}: audio handover failed: {error:#}"),
        }
        self.stop_controller_audio(name);
    }

    pub(super) fn controller_audio_owner_failed(&mut self, name: &str, request: u64) {
        if self
            .audio
            .get(name)
            .is_some_and(|slot| slot.handover_old_visual.unwrap_or(slot.active_request) == request)
        {
            self.hand_over_or_stop_output_sound(name);
        }
    }

    pub(super) fn poll_controller_audio(&mut self) -> Result<()> {
        let names: Vec<_> = self.audio.keys().cloned().collect();
        let mut handovers = Vec::new();
        let mut error = None;
        for name in names {
            let mut slot = self.audio.remove(&name).expect("owned audio slot");
            let mut slot_error = None;
            if let Err(fault) = self.advance_audio(&name, &mut slot) {
                match self.fail_audio_slot(&name, &mut slot, &fault) {
                    Ok(true) => {}
                    Ok(false) => slot_error = Some(fault),
                    Err(error) => {
                        self.audio.insert(name, slot);
                        return Err(error);
                    }
                }
            }
            let ended = slot.output.poll_join();
            let mut joined_failure = None;
            let independent = group_id(&name).is_none();
            let mut release_failed_slot = false;
            let remove = match ended {
                Ok(Some(retired)) => {
                    let owner = if slot.silent_candidate {
                        slot.active_request
                    } else {
                        slot.request
                    };
                    self.observe_group_audio(
                        &name,
                        owner,
                        slot.actor_epoch,
                        retired.operational_fault.as_deref(),
                    );
                    if let Some(worker) = self
                        .active
                        .get_mut(&name)
                        .filter(|worker| worker.ticket.request == slot.active_request)
                    {
                        worker.sound_layers.clone_from(&retired.layers);
                    }
                    if let Some(reason) = &retired.operational_fault {
                        slot.failure.get_or_insert_with(|| reason.clone());
                        if !matches!(slot.phase, Phase::Failed | Phase::Stopping) {
                            joined_failure =
                                Some(anyhow::anyhow!("joined audio actor failed: {reason}"));
                        }
                    }
                    // A manager-side failure can stop the actor cleanly
                    // (decision `audio/joined-failed-actor-releases-slot`).
                    release_failed_slot =
                        slot.phase == Phase::Failed || (independent && joined_failure.is_some());
                    release_failed_slot
                        || (joined_failure.is_none()
                            && (matches!(slot.phase, Phase::Stopping)
                                || slot.no_sources
                                || (slot.eos_finished && slot.phase == Phase::Live)))
                }
                Ok(None) => false,
                Err(fault) if slot.phase == Phase::Stopping => {
                    let fault = fault.context(format!("joining stopping audio actor for {name}"));
                    slot.failure = Some(bounded(&fault));
                    if independent && !self.recovery.shutdown_started() {
                        release_failed_slot = true;
                        joined_failure = Some(fault);
                    } else {
                        slot_error = Some(fault);
                    }
                    true
                }
                Err(fault) => {
                    joined_failure = Some(fault);
                    false
                }
            };
            let registration = match joined_failure {
                Some(fault) => self
                    .fail_audio_slot(&name, &mut slot, &fault)
                    .map(|handled| {
                        if !handled {
                            slot_error.get_or_insert(fault);
                        }
                    }),
                None => Ok(()),
            };
            if remove {
                self.recovery.actor_terminal(&name, slot.actor_epoch);
                self.waker.wake();
            } else {
                if slot.handover_pending && slot.phase == Phase::Live && slot.health.is_none() {
                    handovers.push(name.clone());
                }
                self.audio.insert(name, slot);
            }
            registration?;
            if let Some(fault) = slot_error {
                // Once the independent slot is gone, poll_workers cannot
                // attribute this error by looking up its audio slot.
                if independent && release_failed_slot {
                    self.store_owed = true;
                } else {
                    error.get_or_insert(fault);
                }
            }
        }
        for name in handovers {
            self.hand_over_or_stop_output_sound(&name);
        }
        error.map_or(Ok(()), Err)
    }

    /// Returns whether the fault is owned elsewhere — a Shared group's
    /// bounded restart, or a sound detached in place — and therefore is not
    /// a manager-wide error.
    fn fail_audio_slot(
        &mut self,
        name: &str,
        slot: &mut Slot,
        fault: &anyhow::Error,
    ) -> Result<bool> {
        let reason = bounded(fault);
        if slot.handover_old_visual.is_some()
            && matches!(
                slot.phase,
                Phase::Live | Phase::Preparing | Phase::Cancelling
            )
        {
            slot.failure = Some(reason.clone());
            slot.stop();
            self.refuse_output_audio_candidate(name, &reason);
            return Ok(true);
        }
        // A new sound (`Initial`) holds nothing of the picture: its failure is
        // that of a running one, before and after the first frame alike.
        let steady = matches!(slot.phase, Phase::Initial | Phase::Live);
        let withdrawing = slot.phase == Phase::Withdrawing;
        let visual_handoff = self
            .candidates
            .get(name)
            .filter(|worker| slot.completing_visual_handoff(worker.ticket))
            .map(|worker| worker.transaction_revision);
        slot.failure.get_or_insert_with(|| reason.clone());
        slot.phase = Phase::Failed;
        slot.output.stop();
        if let Some(id) = group_id(name) {
            // Before the handoff the playing generation owns an actor fault.
            // Once the handoff begins, its cut belongs to the incoming request.
            let request = if slot.generation_handoff && !slot.silent_candidate {
                slot.request
            } else {
                slot.active_request
            };
            let handled = if self.group_generation(id) == Some(request) {
                self.fail_group_audio(name, &reason)?
            } else {
                self.fail_group_candidate_audio(id, request, &reason)?
            };
            if let Some(handled) = handled {
                slot.stop();
                if slot.active_request != request
                    && self.group_candidate_audio_detached(id, request)
                {
                    // The candidate already owns a submission to this actor.
                    // Keep its join debt there so the old root can retire.
                    let _ =
                        self.recovery
                            .audio_terminal(name, slot.active_request, slot.actor_epoch);
                    slot.active_request = request;
                    slot.generation_handoff = false;
                }
                return Ok(handled);
            }
            // There is no group to record the fault. Keep the Failed slot
            // under supervision until its actor joins.
            return Ok(false);
        }
        if steady && self.detach_output_audio(name, slot.active_request, &reason) {
            // The worker keeps its picture; the slot is released once its
            // actor joins.
            slot.stop();
            return Ok(true);
        }
        let code = wlr_control::protocol::ProblemCode::AudioFailed;
        if self.runs_an_earlier_try(slot.request, name) {
            self.record_failure(slot.request, name, code, &reason)?;
        } else {
            self.stop_launches(name, super::attempt::StopKind::Repeats, code, &reason)?;
        }
        self.state.cancel(name);
        if let Some(revision) = visual_handoff {
            self.fail_audio_handoff_transaction(name, revision, &reason);
        }
        if let Some(worker) = self.candidates.get_mut(name) {
            worker.error.get_or_insert_with(|| reason.clone());
            let _ = {
                let failed = Leave::failed(worker);
                stop_worker(worker, failed)
            };
        }
        if let Some(worker) = self.active.get_mut(name) {
            worker.error.get_or_insert_with(|| reason.clone());
            let _ = if withdrawing {
                // Let the active poll observe the old worker's receipts with
                // the failed slot back in place.
                {
                    let failed = Leave::failed(worker);
                    request_worker_stop(worker, failed, Ok(()))
                }
            } else {
                {
                    let failed = Leave::failed(worker);
                    stop_worker(worker, failed)
                }
            };
        }
        Ok(false)
    }

    /// Handles a failed send outside the actor poll and retains the slot until join.
    pub(super) fn record_audio_command_failure(
        &mut self,
        name: &str,
        fault: &anyhow::Error,
    ) -> Result<()> {
        let mut slot = self
            .audio
            .remove(name)
            .expect("a failed send still owns its audio slot");
        let handled = self.fail_audio_slot(name, &mut slot, fault);
        self.audio.insert(name.to_owned(), slot);
        if !handled? {
            self.store_owed = true;
        }
        Ok(())
    }

    /// A failure of the sound that generation `request` of an independent
    /// output plays or starts never stops its picture (decisions
    /// `groups/sound-failure-keeps-picture`, `audio/independent-sound-failure-keeps-picture`):
    /// its worker is told to detach the sound, as the root of a Shared group
    /// is. `false` when that generation is not showing or launching steadily
    /// (a replacement of its sound in flight, failed, quiesce) or the worker
    /// cannot take the command: then the sound failure stops the output.
    fn detach_output_audio(&mut self, name: &str, request: u64, reason: &str) -> bool {
        if self.quiesce.is_some() {
            return false;
        }
        let worker = match self.candidates.get_mut(name) {
            Some(candidate) if candidate.ticket.request == request => candidate,
            Some(_) => return false,
            None => match self.active.get_mut(name) {
                Some(worker) if worker.stage == Stage::Active => worker,
                _ => return false,
            },
        };
        detach_worker_audio(name, worker, reason)
    }

    // Refuse the change while its old wallpaper still shows.
    fn refuse_output_audio_candidate(&mut self, name: &str, reason: &str) {
        // The sound's transition completes first: whatever
        // fails below (saving the rollback), the slot is
        // cancelling its candidate. That failure is not the
        // slot's: returned through it, the slot's cleanup
        // would stop the old wallpaper too (review K3 NB3).
        // It is the manager's durability problem, recorded
        // as such once the transition is done.
        if let Some(worker) = self.candidates.get_mut(name) {
            worker.error = Some(reason.to_owned());
            let _ = {
                let failed = Leave::failed(worker);
                stop_worker(worker, failed)
            };
        }
        self.state.cancel(name);
        let mut refused = self.state.failed(
            name,
            wlr_control::protocol::ProblemCode::AudioFailed,
            reason,
        );
        // Before the retirement boundary: the change is
        // refused here, through the common path (the old
        // wallpaper keeps showing). Not left to the worker's
        // own error, which a closed generation never reports. A later failure
        // of the same change finds nothing left to end.
        let subject = crate::manager_runtime::rejection::Subject::Output(name.to_owned());
        let code = wlr_control::protocol::RejectedCode::ActivationFailed;
        match self.reject_assignment(&subject, code, reason) {
            Ok(true) => {}
            Ok(false) => self.fail_transaction(&subject, code, reason),
            Err(error) => refused = crate::web::finish(refused, Err(error)),
        }
        if let Err(error) = refused {
            eprintln!(
                "manager output {name}: refusing the change after its sound failed: {error:#}"
            );
            self.last_error.get_or_insert_with(|| {
                crate::manager::problem(
                    wlr_control::protocol::ProblemCode::InternalError,
                    &bounded(&error),
                )
            });
        }
    }

    fn audio_candidate_failed(
        &mut self,
        name: &str,
        slot: &mut Slot,
        request: NonZeroU64,
        reason: String,
    ) -> Result<()> {
        if slot.phase == Phase::Cancelling && request.get() == slot.request {
            slot.failure.get_or_insert(reason);
            return Ok(());
        }
        ensure!(
            slot.phase == Phase::Preparing && request.get() == slot.request,
            "audio failure after retirement boundary"
        );
        if let Some(id) = group_id(name) {
            // Past `RetiringOld` the candidate is the group: its
            // sound failure is the group's (decision `shared/group-make-before-break`).
            ensure!(
                !slot.generation_handoff,
                "group sound failed after its running generation retired: {reason}"
            );
            // A candidate already retiring (or gone) is only refused once.
            if self.group_candidates.contains_key(id) {
                self.abort_group_candidate(id, Leave::for_its_sound(), &reason)?;
            }
        } else {
            // The slot cancels its candidate before the manager refuses the change.
            slot.phase = Phase::Cancelling;
            slot.failure = Some(reason.clone());
            slot.handover_pending |= slot.handover_old_visual.is_some();
            self.refuse_output_audio_candidate(name, &reason);
            return Ok(());
        }
        slot.phase = Phase::Cancelling;
        slot.failure = Some(reason);
        Ok(())
    }

    fn advance_audio(&mut self, name: &str, slot: &mut Slot) -> Result<()> {
        if matches!(slot.phase, Phase::Failed | Phase::Stopping) {
            while let Some(event) = slot.event() {
                if let AudioEvent::Fault(reason) = event {
                    slot.failure.get_or_insert(reason);
                }
            }
            return Ok(());
        }
        slot.flush()?;
        while let Some(event) = slot.event() {
            match event {
                AudioEvent::InitialReady(request) | AudioEvent::CandidateReady(request) => {
                    if slot.phase == Phase::Cancelling && request.get() == slot.request {
                        continue;
                    }
                    ensure!(
                        request.get() == slot.request,
                        "stale audio source readiness"
                    );
                    slot.ready = true;
                }
                AudioEvent::ReserveReady(request) => {
                    if slot.phase == Phase::Cancelling && request.get() == slot.request {
                        continue;
                    }
                    ensure!(
                        request.get() == slot.request,
                        "stale audio reserve readiness"
                    );
                    slot.reserve_ready = true;
                }
                AudioEvent::NoSources(request) => {
                    let replacement =
                        request.get() == slot.request && request.get() != slot.active_request;
                    if replacement {
                        let Some(id) = group_id(name) else {
                            self.audio_candidate_failed(
                                name,
                                slot,
                                request,
                                "replacement has no autoplay audio".into(),
                            )?;
                            continue;
                        };
                        if slot.phase == Phase::Cancelling {
                            // The manager can cancel while the actor reports the empty recipe.
                            continue;
                        }
                        ensure!(
                            slot.phase == Phase::Preparing
                                || (slot.generation_handoff
                                    && slot.phase == Phase::RetiringProducer),
                            "unexpected empty audio recipe"
                        );
                        if let Some(group) = self.group_candidates.get_mut(id)
                            && group.worker.ticket.request == request.get()
                        {
                            // Its clock was consumed by `Prepare`. The cancellation
                            // ACK (or actor join) still clears its submitted audio.
                            group.audio_started = false;
                        }
                        slot.silent_candidate = true;
                        slot.cut_rate = None;
                    } else {
                        // Later than `Initial` when the source answered only
                        // after the actor let its picture go on alone.
                        ensure!(
                            matches!(slot.phase, Phase::Initial | Phase::Live | Phase::Cancelling)
                                && request.get() == slot.active_request,
                            "unexpected empty audio recipe"
                        );
                        slot.no_sources = true;
                        slot.health = None;
                    }
                    // This also reaches a Shared candidate before promotion.
                    if let Some(worker) = self.generation_worker(name, request.get()) {
                        worker.command_value(
                            "audio-none",
                            "empty",
                            json!(true),
                            Instant::now() + Duration::from_millis(50),
                        )?;
                        worker.audio_hosted = false;
                    }
                    if replacement {
                        if slot.generation_handoff {
                            slot.stop();
                            return Ok(());
                        }
                        // The actor already cancelled. Keep the running source
                        // live while waiting for the replacement producer's join.
                        slot.phase = Phase::Cancelling;
                    }
                }
                AudioEvent::CandidateFailed { request, reason } => {
                    self.audio_candidate_failed(name, slot, request, reason)?;
                }
                AudioEvent::CandidateCancelled { request, epoch } => {
                    ensure!(
                        slot.phase == Phase::Cancelling
                            && request.get() == slot.request
                            && epoch == request,
                        "stale/unrequested candidate cancellation ACK"
                    );
                    let _ = self
                        .recovery
                        .audio_terminal(name, request.get(), slot.actor_epoch);
                    slot.request = slot.active_request;
                    slot.phase = Phase::Live;
                    slot.prepared_paths = None;
                    slot.prepared_audible = None;
                    slot.restore_active_rate()?;
                    slot.ready = false;
                    slot.reserve_ready = false;
                    slot.generation_handoff = false;
                    slot.silent_candidate = false;
                }
                AudioEvent::ProducerJoined { request, epoch } => {
                    // The epoch identifies the actor's playing request,
                    // including when it still comes from the leaving output.
                    ensure!(
                        slot.phase == Phase::RetiringProducer
                            && request.get() == slot.request
                            && epoch.get() == slot.active_request,
                        "stale producer join receipt"
                    );
                    if slot.generation_handoff {
                        // The old generation's members are already withdrawn
                        // and the candidate's presented: the cut window opens
                        // and both visual receipts of the actor's handoff are
                        // already true.
                        slot.send(AudioCommand::VisualWithdrawn(request))?;
                        slot.open_cut_window()?;
                        slot.send(AudioCommand::FreshSubmit(request))?;
                        slot.phase = Phase::AwaitCut;
                        continue;
                    }
                    let candidate = self
                        .candidates
                        .get(name)
                        .context("audio handover candidate missing before withdrawal")?;
                    let deadline = candidate
                        .deadline
                        .context("audio handover deadline missing")?;
                    ensure!(
                        candidate.stage == Stage::AudioHandoff
                            && candidate.ticket.request == slot.request
                            && Instant::now() < deadline,
                        "audio handover candidate changed or timed out before withdrawal"
                    );
                    let old = self
                        .active
                        .get_mut(name)
                        .context("old visual owner missing")?;
                    let (binding, supported) =
                        old.visual.bound.context("old visual binding missing")?;
                    ensure!(supported, "old native presenter lacks withdrawal fence");
                    let withdrawal = wlr_platform::VisualWithdrawalRequest {
                        sequence: slot.request,
                        expected: binding,
                    };
                    ensure!(
                        old.visual.withdrawal.is_none(),
                        "old visual withdrawal already requested"
                    );
                    // Delivery may already have happened if restoring poll mode fails.
                    old.visual.withdrawal = Some(PendingVisualWithdrawal {
                        ticket: old.ticket,
                        sequence: old.sequence,
                        request: withdrawal,
                    });
                    slot.withdrawal = Some(old.ticket);
                    slot.phase = Phase::Withdrawing;
                    old.command_value(
                        "withdraw-visual",
                        "withdrawal",
                        crate::manager_visual::request_value(withdrawal),
                        deadline,
                    )?;
                }
                AudioEvent::Cut(cut) => {
                    ensure!(cut.request() == slot.request, "stale native audio cut");
                    ensure!(
                        matches!(slot.phase, Phase::Initial | Phase::AwaitCut),
                        "unexpected native audio cut"
                    );
                    // The actor accepted the cut. Forwarding can now fail independently.
                    let deadline = slot
                        .critical_deadline
                        .unwrap_or_else(|| Instant::now() + Duration::from_millis(50));
                    if let Some(worker) = self.generation_worker(name, slot.request)
                        && let Err(fault) =
                            worker.command_value("audio-cut", "cut", cut.value(), deadline)
                    {
                        self.fail_cut_transaction(name, slot.request, &bounded(&fault));
                        return Err(fault);
                    }
                    slot.critical_deadline = None;
                    slot.cut = Some(cut);
                    if slot.phase == Phase::Initial {
                        slot.phase = Phase::Live;
                    }
                    if slot.phase == Phase::AwaitCut {
                        let retiring = slot
                            .handover_old_visual
                            .take()
                            .unwrap_or(slot.active_request);
                        slot.handover_tried.clear();
                        let _ = self
                            .recovery
                            .audio_terminal(name, retiring, slot.actor_epoch);
                        slot.withdrawal = None;
                        if slot.generation_handoff {
                            // The group's sound and analysis now belong to
                            // the candidate; the old root retires on its own.
                            slot.activate_request();
                            slot.phase = Phase::Live;
                            slot.generation_handoff = false;
                            continue;
                        }
                        slot.phase = Phase::RetiringOld;
                        // The hosted-audio handoff has ended: the old process
                        // parks or stops now, never before its sound moved.
                        let shown = self.candidates.get(name).and_then(Shown::by);
                        if shown.is_some_and(|shown| self.leave_output(name, shown))
                            && let Some(candidate) = self.candidates.get_mut(name)
                        {
                            candidate.deadline = candidate
                                .deadline
                                .map(|deadline| deadline + owned_scope::PARK_LIMIT);
                        }
                    }
                }
                AudioEvent::Fault(reason) => bail!(
                    "controller audio: {reason}; final accepted boundary: {:?}",
                    slot.final_audio
                ),
                AudioEvent::Draining {
                    request,
                    generation,
                    output_frame,
                } => {
                    if slot.handover_old_visual.is_some() && request.get() == slot.active_request {
                        bail!("the source reached its final tail during audio handover");
                    }
                    if slot.handover_pending && request.get() == slot.active_request {
                        slot.stop();
                        return Ok(());
                    }
                    slot.finishing = true;
                    ensure!(
                        slot.final_audio
                            .is_none_or(|old| old == (generation, output_frame)),
                        "sealed final audio boundary changed"
                    );
                    slot.final_audio = Some((generation, output_frame));
                    let value = json!({"generation":generation,"output_frame":output_frame});
                    let worker = self
                        .audio_worker(name, request.get())
                        .context("draining source render owner missing")?;
                    worker.command_value(
                        "audio-draining",
                        "end",
                        value,
                        Instant::now() + Duration::from_millis(50),
                    )?;
                }
                AudioEvent::Ended {
                    request,
                    generation,
                    output_frame,
                    monotonic_ns,
                } => {
                    ensure!(slot.finishing, "EOS without a declared final tail");
                    let value = json!({"generation":generation,"output_frame":output_frame,"at":monotonic_ns,"server_tail_drained":true});
                    let worker = self
                        .audio_worker(name, request.get())
                        .context("finished source render owner missing")?;
                    worker.command_value(
                        "audio-ended",
                        "end",
                        value,
                        Instant::now() + Duration::from_millis(50),
                    )?;
                    slot.eos_finished = true;
                }
                // The picture stays live through degradation and recovery
                // (decision `groups/status-audio-health-field`).
                AudioEvent::AudioHealth { request, health } => {
                    slot.observe_health(request, health, Instant::now());
                }
                // Status only (`applied_playback_rate`): the slope the
                // listener hears now.
                AudioEvent::RateApplied { request, rate } => {
                    if request.get() == slot.request || request.get() == slot.active_request {
                        slot.applied_rate = Some(rate);
                    }
                }
            }
        }
        // The actor enforces the acceptance deadline. A queued Cut can clear
        // the window even when the manager polls after it elapsed.
        ensure!(
            !slot
                .critical_deadline
                .is_some_and(|deadline| Instant::now() >= deadline),
            "visual-to-audio cut budget elapsed"
        );
        if slot.generation_handoff
            && slot.phase == Phase::Preparing
            && !slot.finishing
            && slot.ready
            && slot.reserve_ready
        {
            // The running group generation retired: the candidate's sound
            // replaces it through the same producer retirement and cut.
            slot.send(AudioCommand::RetireProducer(nonzero(slot.request)?))?;
            slot.phase = Phase::RetiringProducer;
            return Ok(());
        }
        if slot.phase == Phase::Preparing
            && !slot.finishing
            && slot.ready
            && slot.reserve_ready
            && let Some(candidate) = self.candidates.get_mut(name)
            && candidate.stage == Stage::Prepared
        {
            if slot.handover_old_visual.is_some()
                && (candidate.ticket.request != slot.request
                    || candidate.deadline.is_some_and(|at| Instant::now() >= at))
            {
                // Let the worker poll refuse the expired or superseded
                // candidate while its continuation is still reversible.
                return Ok(());
            }
            let old = self.active.get(name);
            let has_fence = old.is_some_and(|old| {
                slot.handover_old_visual
                    .is_none_or(|request| old.ticket.request == request)
                    && old.visual.bound.is_some_and(|(_, supported)| supported)
            });
            if !has_fence {
                let reason = if old.is_some() {
                    "old visual has no supported retirement fence"
                } else {
                    "old visual owner missing before producer retirement"
                };
                if slot.handover_old_visual.is_some() {
                    slot.cancel_preparation()?;
                    slot.handover_pending = true;
                    slot.failure = Some(reason.into());
                    self.refuse_output_audio_candidate(name, reason);
                    return Ok(());
                }
                ensure!(old.is_some(), "{reason}");
                candidate.error = Some(reason.into());
                let _ = {
                    let failed = Leave::failed(candidate);
                    stop_worker(candidate, failed)
                };
                self.state.cancel(name);
                self.state.failed(
                    name,
                    wlr_control::protocol::ProblemCode::ActivationFailed,
                    reason,
                )?;
                slot.send(AudioCommand::CancelPreparation(nonzero(slot.request)?))?;
                slot.phase = Phase::Cancelling;
                slot.failure = Some(reason.into());
                return Ok(());
            }
            // The rate goes with the producer retirement (decision
            // `audio/independent-rate-at-retirement`). The actor retires the
            // old producer once the reserve is as deep as the faster rate
            // needs, so a raised rate first fills the missing depth: the
            // bound grows by it (`handoff_budget`).
            let from = slot.rate;
            if let Some(rate) = slot.cut_rate.take() {
                slot.set_rate(rate)?;
            }
            let budget = audio::handoff_budget(from, slot.rate);
            slot.send(AudioCommand::RetireProducer(nonzero(slot.request)?))?;
            slot.phase = Phase::RetiringProducer;
            // RetireProducer crosses the cancellation boundary even for a
            // continuation, whose producer stays alive through the cut.
            candidate.stage = Stage::AudioHandoff;
            candidate.deadline = Some(Instant::now() + budget);
        }
        Ok(())
    }

    pub(super) fn controller_visual_event(
        &mut self,
        name: &str,
        old: &mut Worker,
        event: &Value,
    ) -> Result<()> {
        let can_advance = !self.recovery.closed(old.ticket)
            && !matches!(
                old.stage,
                Stage::Retiring | Stage::Failed | Stage::CleanupUnconfirmed
            );
        let slot = self.audio.get_mut(name).filter(|slot| {
            can_advance
                && slot.phase == Phase::Withdrawing
                && slot.withdrawal == Some(old.ticket)
                && old
                    .visual
                    .withdrawal
                    .is_some_and(|pending| pending.request.sequence == slot.request)
        });
        if !record_visual_withdrawal(old, event) {
            return Ok(());
        }
        let Some(slot) = slot else {
            return Ok(());
        };
        let candidate = self
            .candidates
            .get_mut(name)
            .context("fresh visual candidate missing")?;
        ensure!(
            candidate.ticket.request == slot.request && candidate.stage == Stage::AudioHandoff,
            "candidate changed after native withdrawal"
        );
        // The withdrawal is already proven when delivery of either next
        // command fails. Attribute that fault to the visual continuation.
        slot.phase = Phase::Fresh;
        let continued = (|| {
            let deadline = candidate
                .deadline
                .context("audio handover deadline missing")?;
            ensure!(
                Instant::now() < deadline,
                "native withdrawal arrived after audio handover deadline"
            );
            slot.send(AudioCommand::VisualWithdrawn(nonzero(slot.request)?))?;
            candidate.command_value("activate", "confirmation", json!(0), deadline)
        })();
        if let Err(fault) = &continued {
            let recorded = self.record_audio_command_failure(name, fault);
            return crate::web::finish(continued, recorded);
        }
        continued
    }

    /// Whether the prepared candidate waits with its first frame for a sound
    /// that plays now: a replacement in the running actor shows only once the
    /// old producer retired and the old picture withdrew, so that picture and
    /// sound change together. A sound of its own (`Phase::Initial`) holds
    /// nothing: the first frame shows at once and stands until that sound
    /// starts, which is never before the frame.
    pub(super) fn controller_candidate_waits(&self, name: &str, worker: &Worker) -> Result<bool> {
        if !worker.audio_hosted {
            return Ok(false);
        }
        let slot = self
            .audio
            .get(name)
            .context("prepared hosted audio owner missing")?;
        ensure!(
            slot.request == worker.ticket.request,
            "hosted audio request changed"
        );
        Ok(slot.phase != Phase::Initial)
    }

    pub(super) fn controller_candidate_submitted(
        &mut self,
        name: &str,
        worker: &mut Worker,
    ) -> Result<bool> {
        if !worker.audio_hosted || worker.stage != Stage::AudioHandoff {
            return Ok(false);
        }
        let slot = self
            .audio
            .get_mut(name)
            .context("hosted audio cut owner missing")?;
        ensure!(
            slot.phase == Phase::Fresh && slot.request == worker.ticket.request,
            "B submitted before actual old visual withdrawal"
        );
        let now = Instant::now();
        ensure!(
            worker.deadline.is_some_and(|deadline| now < deadline),
            "fresh B submission missed audio handover deadline"
        );
        self.state.activated(name, worker.ticket, now)?;
        slot.open_cut_window()?;
        slot.send(AudioCommand::FreshSubmit(nonzero(slot.request)?))?;
        slot.phase = Phase::AwaitCut;
        Ok(true)
    }

    /// The candidate's picture is confirmed on the output, with the old one
    /// gone: a sound of its own may start. One whose actor already ended is
    /// detached; the picture stays.
    pub(super) fn start_candidate_sound(&mut self, name: &str, worker: &mut Worker) -> Result<()> {
        if !worker.audio_hosted {
            return Ok(());
        }
        let muted = self.desktop.muted();
        let slot = self
            .audio
            .get_mut(name)
            .context("hosted confirmation owner missing")?;
        ensure!(
            slot.request == worker.ticket.request,
            "hosted confirmation request changed"
        );
        if slot.phase != Phase::Initial || slot.initial_presented {
            return Ok(());
        }
        if let Err(fault) = slot.initial_presented(muted) {
            let reason = bounded(&fault);
            slot.failure.get_or_insert_with(|| reason.clone());
            slot.stop();
            if !detach_worker_audio(name, worker, &reason) {
                return Err(fault);
            }
        }
        Ok(())
    }

    /// The candidate of `name` is committed: a sound that replaced the old
    /// one in the running actor becomes the slot's only source.
    pub(super) fn settle_candidate_sound(&mut self, name: &str) {
        if let Some(slot) = self.audio.get_mut(name)
            && slot.phase == Phase::RetiringOld
        {
            slot.failure = None;
            slot.activate_request();
            slot.phase = Phase::Live;
        }
    }

    pub(super) fn advance_controller_candidate(
        &mut self,
        name: &str,
        worker: &mut Worker,
    ) -> Result<()> {
        if !worker.audio_hosted {
            return Ok(());
        }
        let slot = self
            .audio
            .get(name)
            .context("hosted candidate audio owner missing")?;
        ensure!(
            slot.request == worker.ticket.request,
            "hosted candidate request changed"
        );
        if slot.phase == Phase::RetiringOld && worker.stage == Stage::AudioHandoff {
            let released = self
                .active
                .get(name)
                .context("old retained visual process missing")?
                .released();
            let left = match released {
                None => false,
                // Parking ends its generation: its scope goes with it.
                Some(Released::Parked) => self.park_left(name, Instant::now()),
                Some(Released::Exited) => {
                    let old = self
                        .active
                        .get(name)
                        .context("old retained visual process missing")?;
                    let exit = old.exit.expect("an exited process has its status");
                    ensure!(
                        old.clean == Some(true) && exit.success(),
                        "old render child cleanup unconfirmed after audio cut"
                    );
                    self.recovery.note(old);
                    // The worker receipt and exit precede scope extinction.
                    // Keep the handoff slot until the old scope and audio
                    // are released.
                    !self.recovery.has_generation(old.ticket.request)
                }
            };
            if left {
                self.active.remove(name);
                self.recovery.output_switched(Instant::now());
                self.state.retired_old(name, worker.ticket)?;
                worker.command("confirm-active")?;
                worker.stage = Stage::Confirming;
                worker.deadline = Some(Instant::now() + Duration::from_secs(10));
            }
        }
        Ok(())
    }

    /// Whether the group's sound lets its prepared members activate. A
    /// make-before-break candidate's prepared source never holds them: it is
    /// silent until `handoff_group_audio` (decision `shared/group-make-before-break`).
    pub(super) fn group_audio_ready(&self, name: &str) -> bool {
        self.audio.get(name).is_none_or(|slot| {
            slot.ready && slot.phase == Phase::Initial
                || matches!(slot.phase, Phase::Live | Phase::Preparing)
        })
    }
    pub(super) fn group_audio_presented(&mut self, name: &str, request: u64) -> Result<()> {
        let muted = self.desktop.muted();
        if let Some(slot) = self.audio.get_mut(name) {
            if slot.phase != Phase::Initial && slot.request == request {
                // A candidate generation's first frames do not start its
                // sound: the cut does (`handoff_group_audio`).
                ensure!(
                    group_id(name).is_some()
                        && (slot.active_request != request || slot.phase == Phase::Live),
                    "group audio presentation outside initial source"
                );
                return Ok(());
            }
            ensure!(
                slot.request == request && slot.phase == Phase::Initial,
                "group audio presentation outside initial source"
            );
            if !slot.initial_presented {
                slot.initial_presented(muted)?;
            }
        }
        Ok(())
    }
    /// The group's sound, if it has one, plays.
    pub(super) fn group_audio_live(&self, name: &str) -> bool {
        self.audio
            .get(name)
            .is_none_or(|slot| slot.phase == Phase::Live)
    }
    /// Hands the hosted sound of Shared group `key` (`@shared:<id>`) from its
    /// running generation `from` to its make-before-break candidate `to`
    /// once the running one reached `RetiringOld` (decision `shared/group-make-before-break`). Until then
    /// the candidate's source is only prepared in the group's one actor
    /// (decision `audio/owner-per-group`) and is silent. The cut is the independent output's: producer
    /// retirement, then the actor switches the stream at one output frame,
    /// without overlap or a gap. Its member visuals already switched, so no
    /// withdrawal is awaited. The group's analysis capture moves with the
    /// sound ([`Self::group_analysis_owner`]).
    ///
    /// Waits for the candidate's readiness when it is not prepared yet; the
    /// old sound plays until the cut. An empty recipe ends the old sound at
    /// the visual handoff, including while its cancellation ACK is pending.
    /// An empty recipe reported after handoff ends the old sound on receipt.
    /// A candidate whose sound started on its own already owns the slot.
    pub(super) fn handoff_group_audio(&mut self, key: &str, from: u64, to: u64) -> Result<()> {
        ensure!(
            group_id(key).is_some() && from != to,
            "group audio handoff {key}: {from} -> {to} is not a generation change of a group"
        );
        let Some(slot) = self.audio.get_mut(key) else {
            return Ok(());
        };
        if slot.active_request == to {
            return Ok(());
        }
        ensure!(
            slot.active_request == from,
            "group audio handoff {key}: the sound belongs to {}, not {from}",
            slot.active_request
        );
        if slot.request == from
            || (slot.request == to && slot.phase == Phase::Cancelling && slot.silent_candidate)
        {
            slot.stop();
            return Ok(());
        }
        ensure!(
            slot.request == to && slot.phase == Phase::Preparing && !slot.generation_handoff,
            "group audio handoff {key}: {to} has no prepared sound ({:?})",
            slot.phase
        );
        slot.generation_handoff = true;
        // The running generation's members withdraw now: the candidate's
        // rate reaches the actor. The actor applies it from its next
        // fragment to the old tail under the new picture, and retires the
        // old producer only once the reserve is as deep as the new rate
        // needs (`Handoff::reserve_ready`), so the cut waits for the
        // deeper reserve rather than starting short (decision
        // `audio/group-rate-at-cut`).
        if let Some(rate) = slot.cut_rate.take() {
            slot.set_rate(rate)?;
        }
        Ok(())
    }
    /// Releases the sound of generation `request` of Shared group `key` and
    /// nothing else: a refused candidate's prepared source is cancelled while
    /// the running generation plays on. The running generation's release
    /// leaves a generation handoff in progress alone (`handoff_group_audio`).
    /// If the group is going away, an independent successor can keep the actor.
    pub(super) fn release_group_audio(&mut self, key: &str, request: u64) {
        let Some(slot) = self.audio.get(key) else {
            return;
        };
        if slot.request == request && slot.active_request != request {
            self.cancel_controller_candidate(key);
        } else if slot.active_request == request
            && !(slot.request != request && slot.generation_handoff)
        {
            let restarting = group_id(key).is_some_and(|id| {
                self.group_restarts(id)
                    && !self.group_gives_way(id)
                    && !self.group_muted(id)
                    && self.shared_desired.as_ref().is_some_and(|shared| {
                        shared.specifications().iter().any(|specification| {
                            specification.id == id
                                && specification.members.iter().any(|member| {
                                    self.enabled.contains(&member.output)
                                        && self.wallpaper_audio_for(member).audible()
                                })
                        })
                    })
            });
            if restarting {
                self.stop_controller_audio(key);
            } else {
                self.hand_over_or_stop_output_sound(key);
            }
        }
    }
    /// Generation `request` still owns part of the sound of `key`: it plays
    /// it, or its source is prepared or cutting in.
    pub(super) fn generation_audio_held(&self, key: &str, request: u64) -> bool {
        self.audio
            .get(key)
            .is_some_and(|slot| slot.active_request == request || slot.request == request)
    }
    /// Generations whose sound is still attached to an independent output.
    pub(super) fn output_audio_generations(&self, name: &str) -> impl Iterator<Item = u64> + '_ {
        self.audio.get(name).into_iter().flat_map(|slot| {
            // The cut receipt releases the old source before the visual
            // handoff updates active_request.
            let old_source_held = !(slot.phase == Phase::RetiringOld && slot.cut.is_some());
            [
                Some(slot.request),
                old_source_held.then_some(slot.active_request),
            ]
            .into_iter()
            .flatten()
        })
    }
    /// The generation that plays the sound of `key` now, if any.
    pub(super) fn group_audio_owner(&self, key: &str) -> Option<u64> {
        self.audio
            .get(key)
            .filter(|slot| !matches!(slot.phase, Phase::Stopping | Phase::Failed))
            .map(|slot| slot.active_request)
    }
    /// A make-before-break candidate of `key` can prepare its source next to
    /// the running sound: it is live and takes a replacement
    /// (`hosted_source`).
    pub(super) fn group_audio_replaceable(&self, key: &str) -> bool {
        self.audio.get(key).is_some_and(|slot| {
            slot.phase == Phase::Live
                && !slot.desktop_paused
                && !slot.finishing
                && slot.request == slot.active_request
        })
    }

    pub(super) fn group_audio_accepts(
        &self,
        key: &str,
        sound: &crate::config::WallpaperAudio,
    ) -> bool {
        self.group_audio_replaceable(key)
            && self
                .audio
                .get(key)
                .is_some_and(|slot| slot.sink == sound.sink)
    }
    /// The generation of Shared group `key` that holds the group's one
    /// analysis capture (docs/behavior/audio.md, «Анализ»): the owner of its
    /// sound, which changes only at the cut; without sound, its running
    /// generation.
    #[allow(
        dead_code,
        reason = "contract of decision `shared/group-make-before-break`: chunks 2 and 6 gate the candidate root's capture"
    )]
    pub(super) fn group_analysis_owner(&self, key: &str) -> Option<u64> {
        if let Some(slot) = self
            .audio
            .get(key)
            .filter(|slot| !matches!(slot.phase, Phase::Stopping | Phase::Failed))
        {
            return Some(slot.active_request);
        }
        self.groups
            .get(group_id(key)?)
            .map(|group| group.worker.ticket.request)
    }
    /// The process of `request` on `name`: [`Self::audio_worker`], or a Shared
    /// group's candidate root.
    fn generation_worker(&mut self, name: &str, request: u64) -> Option<&mut Worker> {
        if let Some(id) = group_id(name)
            && self
                .group_candidates
                .get(id)
                .is_some_and(|group| group.worker.ticket.request == request)
        {
            return self
                .group_candidates
                .get_mut(id)
                .map(|group| &mut group.worker);
        }
        self.audio_worker(name, request)
    }
    pub(super) fn stop_controller_audio(&mut self, name: &str) {
        if let Some(slot) = self.audio.get_mut(name) {
            slot.stop();
        }
    }
    pub(super) fn controller_withdrawal_requested(&self, name: &str) -> bool {
        self.audio
            .get(name)
            .is_some_and(|slot| slot.withdrawal.is_some())
    }

    /// The validated withdrawal binds the visual continuation to this candidate.
    pub(super) fn completing_audio_visual_handoff(&self, name: &str, ticket: Ticket) -> bool {
        self.audio
            .get(name)
            .is_some_and(|slot| slot.completing_visual_handoff(ticket))
    }

    /// The old visual's withdrawal request is still awaiting its receipt.
    pub(super) fn controller_withdrawal_pending(&self, name: &str) -> bool {
        self.audio
            .get(name)
            .is_some_and(|slot| slot.phase == Phase::Withdrawing)
    }

    pub(super) fn cancel_controller_candidate(&mut self, name: &str) {
        if let Some(slot) = self.audio.get_mut(name) {
            if !matches!(
                slot.phase,
                Phase::Live | Phase::Preparing | Phase::Cancelling
            ) || slot.cancel_preparation().is_err()
            {
                slot.stop();
                if let Some(ticket) = slot.withdrawal
                    && let Some(old) = self.active.get_mut(name)
                    && old.ticket == ticket
                    && old.stage != Stage::Retiring
                {
                    let _ = stop_worker(old, Leave::after_its_withdrawal());
                }
            } else {
                slot.handover_pending |= slot.handover_old_visual.is_some();
            }
        }
    }
    pub(super) fn stop_all_controller_audio(&mut self) {
        for slot in self.audio.values_mut() {
            slot.stop();
        }
    }

    /// Releases slots still owned after retirement, before the final Store write.
    pub(super) fn release_controller_audio(&mut self, bound: Duration) -> usize {
        let mut outputs: Vec<_> = std::mem::take(&mut self.audio)
            .into_values()
            .map(|slot| slot.output)
            .collect();
        let detached = audio::Output::release_all(&mut outputs, bound);
        if detached != 0 {
            journal_stop(&format!(
                "managed audio: detached {detached} output actors after a shared wait of {bound:?}"
            ));
        }
        detached
    }

    pub(super) fn set_desktop_controller_audio(&mut self, name: &str, paused: bool) -> Result<()> {
        let Some(slot) = self.audio.get_mut(name) else {
            return Ok(());
        };
        // Keep the departing actor running while it waits for recovery.
        if !matches!(slot.phase, Phase::Initial | Phase::Live)
            || slot.handover_pending
            || slot.desktop_paused == paused
        {
            return Ok(());
        }
        slot.send(AudioCommand::Pause(paused))?;
        slot.desktop_paused = paused;
        Ok(())
    }

    pub(super) fn sync_controller_desktop_mute(&mut self) -> Result<()> {
        let muted = self.desktop.muted();
        let failures: Vec<_> = self
            .audio
            .iter_mut()
            .filter_map(|(name, slot)| {
                slot.set_desktop_muted(muted)
                    .err()
                    .map(|fault| (name.to_owned(), fault.context("sending desktop audio mute")))
            })
            .collect();
        let mut result = Ok(());
        for (name, fault) in failures {
            result = crate::web::finish(result, self.record_audio_command_failure(&name, &fault));
        }
        result
    }
}

fn nonzero(value: u64) -> Result<NonZeroU64> {
    NonZeroU64::new(value).context("zero controller audio request")
}

#[cfg(test)]
#[path = "../tests/managed_audio/controller.rs"]
mod tests;
