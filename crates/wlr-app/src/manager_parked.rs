//! Parked display processes (decision `manager/output-change-parked-processes`,
//! refinement 2026-12-20 before parking): the process an independent output
//! showed before its last change, alive without its surface, paused and
//! asleep, so that showing that wallpaper on that output again starts no
//! process.
//!
//! Like the spare, a parked process is a resource between generations, not a
//! phase of one: it has no request, assignment slot, deadline, surface or
//! sound slot. Parking ends the leaving generation without its process dying
//! ([`Recovery::park`]); the process keeps its own scope. A launch whose
//! assignment the process served at launch ([`ParkKey`]) adopts it into its
//! generation ([`Recovery::register_launch`]) and sends it `show` instead of
//! a bootstrap; the rest of the change is the ordinary transaction, and a
//! show that does not reach its first frame is rolled back as any launch.
//!
//! The set lives only while outputs switch: every change extends the
//! activity window, and some time after the last one every parked process
//! goes, so a desktop that is not being switched keeps none. How many it
//! holds and for how long is the user's (`manager.recent`, decision
//! `manager/recent-wallpapers-setting`); memory and the GPU budgets the
//! processes report bound it whatever is set. The process shown longest ago
//! goes first, on whichever output. Eviction is
//! the process's end: its root killed and its scope removed. A parked
//! process that dies leaves the set: no failure, no restart episode.

use super::unshown::{Retirements, exited, memory_admits, scope_memory};
use super::*;
use crate::config::power::Recent;
use crate::managed_audio as audio;

/// How long a leaving process may take to confirm its park; then it stops
/// as it would have without parking.
pub(in crate::manager_runtime) const PARK_LIMIT: Duration = Duration::from_secs(1);
/// Memory beyond [`group_fit::reserve`] that parking one more process needs.
const MEMORY_HEADROOM: u64 = 1 << 30;
/// Parked processes hold at most this share of `MemTotal` (their scopes'
/// `memory.current`): one part in four.
const MEMORY_SHARE: u64 = 4;
/// Sum of the GPU budgets parked processes report. Video memory of the
/// common discrete card (NVIDIA) cannot be read, so the bound is the
/// processes' own budgets.
const GPU_LIMIT: u64 = 3 << 30;

/// Why a parked process was evicted; names its journal entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::manager_runtime) enum EvictReason {
    /// The set's bound in number, of memory or of GPU budgets.
    Limit,
    /// A Shared candidate's fit counted the parked memory as available.
    CandidateMemory,
    /// The output was disconnected.
    OutputRemoved,
    /// The output shows no wallpaper any more: stopped or forgotten.
    IntentChanged,
    /// The setting keeps fewer now.
    Settings,
    /// The manager quiesces.
    Quiesce,
    /// The manager stops.
    Stop,
    /// No change within the activity window.
    ActivityWindow,
}

impl EvictReason {
    fn text(self) -> &'static str {
        match self {
            Self::Limit => "the parked set is full",
            Self::CandidateMemory => "a Shared candidate needs its memory",
            Self::OutputRemoved => "its output was disconnected",
            Self::IntentChanged => "its output shows no wallpaper",
            Self::Settings => "the setting keeps fewer recent wallpapers",
            Self::Quiesce => "manager quiesce",
            Self::Stop => "manager stop",
            Self::ActivityWindow => "no change within the activity window",
        }
    }
}

/// What a parked process reports of its sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::manager_runtime) enum ParkedSound {
    /// It had none.
    None,
    /// It closed its playback. A process that still holds its playback
    /// has not parked ([`ParkedReport::holds_sound`]).
    Released,
}

/// The receipt of a park: the GPU budget of its content without surfaces,
/// its sound and the media time its picture stands at. Its RAM is its scope's `memory.current`, never a report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::manager_runtime) struct ParkedReport {
    pub(in crate::manager_runtime) gpu_bytes: u64,
    pub(in crate::manager_runtime) sound: ParkedSound,
    pub(in crate::manager_runtime) position: Duration,
}

impl ParkedReport {
    /// The `report` of a `parked` event says the process still holds its
    /// playback (`sound:"held"`): a process with an open stream is not
    /// parked, so the park failed.
    pub(in crate::manager_runtime) fn holds_sound(report: &Value) -> bool {
        report["sound"] == "held"
    }

    /// The `report` of a `parked` event.
    pub(in crate::manager_runtime) fn parse(report: &Value) -> Result<Self> {
        let gpu_bytes = report["gpu_bytes"]
            .as_u64()
            .context("park receipt without its GPU budget")?;
        let sound = match report["sound"].as_str() {
            Some("none") => ParkedSound::None,
            Some("released") => ParkedSound::Released,
            _ => bail!("park receipt without a known sound state"),
        };
        let position = report["position_ns"]
            .as_u64()
            .context("park receipt without its picture position")?;
        Ok(Self {
            gpu_bytes,
            sound,
            position: Duration::from_nanos(position),
        })
    }
}

/// What a launch wants of a process it could take instead of starting one.
pub(in crate::manager_runtime) struct Wants {
    /// The wallpaper sound the launch wants now.
    pub(in crate::manager_runtime) sound: crate::config::WallpaperAudio,
    /// The manager and the assignment enable pointer input.
    pub(in crate::manager_runtime) pointer: bool,
    /// The files of the wallpaper as they are now.
    pub(in crate::manager_runtime) files: super::super::topology_refusals::FilesVersion,
}

/// What a parked process can show again: the assignment it showed on its
/// output and what it fixed at launch.
pub(in crate::manager_runtime) struct ParkKey {
    pub(in crate::manager_runtime) assignment: Assignment,
    pub(in crate::manager_runtime) launched: Launched,
}

impl ParkKey {
    /// Whether the process serves a launch of `assignment` that `wants` it:
    /// the same assignment on the same output, the files it read, its sound's
    /// route and its pointer policy. A process that runs without its sound is never
    /// parked ([`Server::park_key`]).
    pub(in crate::manager_runtime) fn serves(
        &self,
        assignment: &Assignment,
        wants: &Wants,
    ) -> bool {
        self.assignment == *assignment
            && self.launched.plays(&wants.sound, false)
            && self.launched.pointer_serves(wants.pointer)
            && self
                .launched
                .files
                .as_ref()
                .is_none_or(|read| *read == wants.files)
    }
}

/// A process leaving its output parked: what the parked set takes of it.
pub(in crate::manager_runtime) struct Leaving {
    pub(in crate::manager_runtime) root: OwnedProcess,
    pub(in crate::manager_runtime) stream: UnixStream,
    pub(in crate::manager_runtime) token: String,
    pub(in crate::manager_runtime) key: ParkKey,
    pub(in crate::manager_runtime) report: ParkedReport,
    /// Its sound layers as their actor left them.
    pub(in crate::manager_runtime) layers: Option<audio::CarriedLayers>,
    pub(in crate::manager_runtime) media_sent: Option<u64>,
}

/// One parked process in its own scope.
struct ParkedWorker {
    root: OwnedProcess,
    scope: Scope,
    stream: UnixStream,
    token: String,
    key: ParkKey,
    report: ParkedReport,
    layers: Option<audio::CarriedLayers>,
    media_sent: Option<u64>,
}

/// What a launch takes from the parked process it adopts. The scope and the
/// root already belong to the launch's generation ([`Recovery::take_adopted_root`]).
pub(in crate::manager_runtime) struct Unparked {
    pub(in crate::manager_runtime) stream: UnixStream,
    /// The token the process presented at its launch; its audio nonce.
    pub(in crate::manager_runtime) token: String,
    /// Where its picture stands: its next sound starts there.
    pub(in crate::manager_runtime) resume: audio::Resume,
    /// The last media revision the process received.
    pub(in crate::manager_runtime) media_sent: Option<u64>,
}

/// The parked processes, shown longest ago first, and the ones being retired.
pub(super) struct ParkedSet {
    parked: Vec<ParkedWorker>,
    /// How many it holds and how long after the last change.
    recent: Recent,
    /// The last change of an output; `None` once the activity window ended.
    switched: Option<Instant>,
    retired: Retirements,
    /// Numbers park requests.
    nonce: u64,
}

impl Default for ParkedSet {
    fn default() -> Self {
        Self {
            parked: Vec::new(),
            recent: Recent::default(),
            switched: None,
            retired: Retirements::new("manager parked process"),
            nonce: 0,
        }
    }
}

impl ParkedSet {
    /// Some evicted process still holds its root or its scope.
    pub(super) fn retiring(&self) -> bool {
        self.retired.pending()
    }

    /// Takes the process at `index` out of the set. Never `None` for an
    /// index in the set; the `Option` keeps a process value out of a plain
    /// binding where no scope can exist (outside Linux `Scope` has no value).
    fn take(&mut self, index: usize) -> Option<ParkedWorker> {
        (index < self.parked.len()).then(|| self.parked.remove(index))
    }

    /// Ends the parked process at `index`.
    fn evict(&mut self, index: usize, reason: EvictReason) {
        let Some(parked) = self.take(index) else {
            return;
        };
        journal(&format!(
            "manager parked pid={} of {} evicted: {}",
            parked.root.id(),
            parked.key.assignment.output,
            reason.text()
        ));
        self.retired
            .kill(PartialRoot::Pinned(parked.root), parked.scope);
    }

    /// Evicts every parked process of an output `evicted` names.
    fn evict_where(&mut self, evicted: impl Fn(&str) -> bool, reason: EvictReason) {
        while let Some(index) = self
            .parked
            .iter()
            .position(|parked| evicted(&parked.key.assignment.output))
        {
            self.evict(index, reason);
        }
    }

    /// The end of the activity window; `None` while no output switches.
    fn window(&self) -> Option<Instant> {
        self.switched
            .map(|at| at + Duration::from_secs(self.recent.for_s.into()))
    }

    /// Evicts the process shown longest ago while `over` holds for the set.
    fn evict_oldest_while(&mut self, reason: EvictReason, over: impl Fn(&[ParkedWorker]) -> bool) {
        while !self.parked.is_empty() && over(&self.parked) {
            self.evict(0, reason);
        }
    }

    /// Keeps the number of processes the setting allows.
    fn bound_number(&mut self, reason: EvictReason) {
        let keep = self.recent.keep as usize;
        self.evict_oldest_while(reason, |held| held.len() > keep);
    }

    /// Keeps the set within its bounds after a process parked.
    fn bound(&mut self, roots: &wlr_host_env::memory::Roots) {
        self.bound_number(EvictReason::Limit);
        self.evict_oldest_while(EvictReason::Limit, |held| {
            held.iter()
                .map(|parked| parked.report.gpu_bytes)
                .fold(0, u64::saturating_add)
                > GPU_LIMIT
        });
        // An unreadable total keeps the other bounds; an unreadable scope
        // counts nothing.
        if let Ok(system) = wlr_host_env::memory::system_memory(roots) {
            let share = system.total / MEMORY_SHARE;
            self.evict_oldest_while(EvictReason::Limit, |held| {
                held.iter()
                    .filter_map(|parked| scope_memory(&parked.scope).ok())
                    .fold(0, u64::saturating_add)
                    > share
            });
        }
    }
}

impl Recovery {
    /// Whether a process may park now: this manager holds the delegated
    /// scope, does not stop and is set to keep recent wallpapers.
    pub(in crate::manager_runtime) fn parking_open(&self) -> bool {
        self.capability.is_some() && !self.shutdown_started() && self.parked.recent.keep > 0
    }

    /// Takes over the setting: what no longer fits goes, the shown longest
    /// ago first, and the rest stays.
    pub(in crate::manager_runtime) fn keep_recent(&mut self, recent: Recent) {
        self.parked.recent = recent;
        self.parked.bound_number(EvictReason::Settings);
    }

    /// The nonce of the next park request.
    pub(in crate::manager_runtime) fn next_park_nonce(&mut self) -> u64 {
        self.parked.nonce += 1;
        self.parked.nonce
    }

    /// Whether generation `ticket` can end with its process parked: settled,
    /// its root alive in the scope it holds, its sound terminal.
    pub(in crate::manager_runtime) fn can_park(&self, ticket: Ticket) -> Result<(), String> {
        if !self.parking_open() {
            return Err("this manager parks nothing now".into());
        }
        let generation = self
            .generations
            .get(&ticket.request)
            .ok_or("its generation is not held")?;
        let settled = generation.role == Role::Ordinary
            && generation.authorized
            && !generation.launch_pending
            && generation.partial.is_none()
            && !generation.closed
            && !generation.root_reaped
            && !generation.web;
        if !settled {
            return Err("its generation is not settled".into());
        }
        if !generation
            .scope
            .as_ref()
            .is_some_and(|scope| scope.holds_root)
        {
            return Err("its root is not in a scope of its own".into());
        }
        if !generation.audio.terminal() {
            return Err("its sound is still held".into());
        }
        Ok(())
    }

    /// Whether memory admits parking one more process.
    pub(in crate::manager_runtime) fn park_memory_admits(
        roots: &wlr_host_env::memory::Roots,
    ) -> std::result::Result<(), String> {
        memory_admits(roots, MEMORY_HEADROOM)
    }

    /// Ends generation `ticket` with its process parked ([`Self::can_park`]
    /// held): the generation is no longer held, its scope goes with the
    /// process into the set, and the set keeps its bounds.
    pub(in crate::manager_runtime) fn park(
        &mut self,
        ticket: Ticket,
        leaving: Leaving,
        now: Instant,
        roots: &wlr_host_env::memory::Roots,
    ) {
        let generation = self
            .generations
            .remove(&ticket.request)
            .expect("a parking generation is held");
        let Some(scope) = generation.scope else {
            panic!("a parking generation holds its scope: `can_park` held");
        };
        let Leaving {
            root,
            stream,
            token,
            key,
            report,
            layers,
            media_sent,
        } = leaving;
        journal(&format!(
            "manager parked pid={} of {} (GPU budget {} MiB)",
            root.id(),
            key.assignment.output,
            report.gpu_bytes >> 20
        ));
        self.parked.parked.push(ParkedWorker {
            root,
            scope,
            stream,
            token,
            key,
            report,
            layers,
            media_sent,
        });
        self.parked.switched = Some(now);
        self.parked.bound(roots);
    }

    /// A change replaced the wallpaper of an independent output at `now`:
    /// the spare's switching window and the parked set's activity window
    /// open or extend.
    pub(in crate::manager_runtime) fn output_switched(&mut self, now: Instant) {
        self.open_spare_window(now);
        if self.parking_open() {
            self.parked.switched = Some(now);
        }
    }

    /// Registers generation `ticket` of `assignment` with the parked process
    /// that serves it as `wants` it: its scope becomes the generation's
    /// scope, its root the generation's root. `None` when none serves it;
    /// one found dead leaves the set. A registration the manager refuses
    /// evicts the process.
    pub(super) fn adopt_parked(
        &mut self,
        assignment: &Assignment,
        ticket: Ticket,
        wants: &Wants,
    ) -> Result<Option<Unparked>> {
        let Some(index) = self
            .parked
            .parked
            .iter()
            .position(|parked| parked.key.serves(assignment, wants))
        else {
            return Ok(None);
        };
        let Some(parked) = self.parked.take(index) else {
            return Ok(None);
        };
        if exited(&parked.root) {
            journal(&format!(
                "manager parked pid={} of {} ended while parked",
                parked.root.id(),
                assignment.output
            ));
            self.parked
                .retired
                .kill(PartialRoot::Pinned(parked.root), parked.scope);
            return Ok(None);
        }
        let web = match self.admit_registration(assignment, ticket) {
            Ok(web) => web,
            Err(error) => {
                self.parked
                    .retired
                    .kill(PartialRoot::Pinned(parked.root), parked.scope);
                return Err(error);
            }
        };
        if web {
            // The content became Web on disk: a browser scope holds no root.
            self.parked
                .retired
                .kill(PartialRoot::Pinned(parked.root), parked.scope);
            return Ok(None);
        }
        journal(&format!(
            "manager parked pid={} of {} shown again",
            parked.root.id(),
            assignment.output
        ));
        self.insert_generation(
            assignment,
            ticket,
            Role::Ordinary,
            false,
            Some(parked.scope),
        );
        let generation = self
            .generations
            .get_mut(&ticket.request)
            .expect("just inserted");
        generation.root_created = true;
        generation.partial = Some(PartialRoot::Pinned(parked.root));
        Ok(Some(Unparked {
            stream: parked.stream,
            token: parked.token,
            resume: audio::Resume {
                position: parked.report.position,
                layers: parked.layers,
            },
            media_sent: parked.media_sent,
        }))
    }

    /// The adopted parked `root` of launch `ticket` did not take its show:
    /// it is evicted with its scope, and the generation gets a scope of its
    /// own for the process the launch starts instead.
    pub(in crate::manager_runtime) fn replace_adopted_root(
        &mut self,
        ticket: Ticket,
        root: OwnedProcess,
    ) -> Result<()> {
        self.replace_adopted_root_with(ticket, root, Capability::create_scope)
    }

    /// [`Self::replace_adopted_root`] with `create` making the new scope
    /// (production: [`Capability::create_scope`]; CPU tests: a stand-in).
    fn replace_adopted_root_with(
        &mut self,
        ticket: Ticket,
        root: OwnedProcess,
        create: impl FnOnce(&Capability, u64, bool) -> Result<Scope>,
    ) -> Result<()> {
        let generation = self
            .generations
            .get_mut(&ticket.request)
            .context("adopting launch is not registered")?;
        let fresh = match self.capability.as_ref() {
            Some(capability) => create(capability, ticket.request, true),
            None => Err(anyhow::anyhow!("no delegated scope for a new process")),
        };
        let Some(parked) = generation.scope.take() else {
            generation.partial = Some(PartialRoot::Pinned(root));
            bail!("the adopted generation holds no scope");
        };
        self.parked.retired.kill(PartialRoot::Pinned(root), parked);
        generation.root_created = false;
        generation.scope = Some(fresh.context("a scope for the process replacing the parked one")?);
        Ok(())
    }

    /// Evicts the parked processes of the outputs `evicted` names.
    pub(in crate::manager_runtime) fn evict_parked_where(
        &mut self,
        evicted: impl Fn(&str) -> bool,
        reason: EvictReason,
    ) {
        self.parked.evict_where(evicted, reason);
    }

    /// Evicts every parked process.
    pub(in crate::manager_runtime) fn evict_parked(&mut self, reason: EvictReason) {
        self.parked.evict_where(|_| true, reason);
    }

    /// The outputs parked processes showed.
    pub(in crate::manager_runtime) fn parked_outputs(&self) -> BTreeSet<String> {
        self.parked
            .parked
            .iter()
            .map(|parked| parked.key.assignment.output.clone())
            .collect()
    }

    /// The parked processes of `output` for the status, most recently parked
    /// first. Their memory is left out: it moves with every reading, and
    /// each published snapshot would differ from the previous one.
    pub(in crate::manager_runtime) fn parked_wire(
        &self,
        output: &str,
    ) -> Vec<wlr_control::protocol::ParkedWallpaper> {
        self.parked
            .parked
            .iter()
            .rev()
            .filter(|parked| parked.key.assignment.output == output)
            .map(|parked| wlr_control::protocol::ParkedWallpaper {
                project: parked.key.assignment.project.clone(),
                preset: parked.key.assignment.preset.clone(),
                gpu_bytes: parked.report.gpu_bytes,
            })
            .collect()
    }

    /// Ends an expired activity window, removes the parked processes that
    /// died and settles evicted ones. One whose end cannot be observed is
    /// given up and makes the shutdown unclean. Memory pressure only refuses
    /// a park ([`Self::park_memory_admits`]).
    pub(in crate::manager_runtime) fn poll_parked(&mut self, now: Instant) {
        let set = &mut self.parked;
        if set.window().is_some_and(|until| now >= until) {
            set.switched = None;
            set.evict_where(|_| true, EvictReason::ActivityWindow);
        }
        while let Some(index) = set.parked.iter().position(|parked| exited(&parked.root)) {
            let Some(parked) = set.take(index) else {
                break;
            };
            journal(&format!(
                "manager parked pid={} of {} ended while parked",
                parked.root.id(),
                parked.key.assignment.output
            ));
            set.retired
                .kill(PartialRoot::Pinned(parked.root), parked.scope);
        }
        self.shutdown_unclean |= set.retired.settle();
    }

    /// The end of the activity window while processes are parked: the loop
    /// wakes then to evict them.
    pub(in crate::manager_runtime) fn parked_deadline(&self) -> Option<Instant> {
        self.parked
            .window()
            .filter(|_| !self.parked.parked.is_empty())
    }

    /// What wakes the loop for parked processes: their exits.
    pub(in crate::manager_runtime) fn parked_fds(
        &self,
    ) -> impl Iterator<Item = std::os::fd::BorrowedFd<'_>> {
        self.parked
            .parked
            .iter()
            .map(|parked| parked.root.exit_fd())
    }

    /// Memory the parked processes hold now (`memory.current` of their
    /// scopes, parked and evicted): a Shared switch has it once they are
    /// gone. An unreadable scope counts nothing.
    pub(in crate::manager_runtime) fn parked_memory(&self) -> u64 {
        self.parked
            .parked
            .iter()
            .map(|parked| &parked.scope)
            .chain(self.parked.retired.scopes())
            .filter_map(|scope| scope_memory(scope).ok())
            .fold(0, u64::saturating_add)
    }

    /// Shutdown escalation: SIGKILL the roots of evicted processes again.
    pub(super) fn force_parked(&mut self) -> Result<()> {
        self.parked.retired.force()
    }
}

impl Server {
    /// What a launch of `assignment` wants of a process it could take.
    pub(in crate::manager_runtime) fn launch_wants(&self, assignment: &Assignment) -> Wants {
        Wants {
            sound: self.wanted_sound(assignment),
            pointer: self.pointer_wanted(assignment),
            files: super::super::topology_refusals::FilesVersion::of(assignment),
        }
    }

    /// What the process `old` leaving independent output `name` can show
    /// again when it parks; `None` when it cannot park: Web and Video that
    /// decodes in hardware ([`Self::unshown_admits`]), a process without its
    /// sound or with a sound to rebuild, one already leaving or failed, one
    /// without its own scope, and any when memory does not admit another.
    pub(in crate::manager_runtime) fn park_key(&self, name: &str, old: &Worker) -> Option<ParkKey> {
        let assignment = self
            .state
            .outputs
            .get(name)
            .and_then(|output| output.confirmed.as_ref())?;
        let leaving = old.stage == Stage::Active
            && old.stop == WorkerStop::NotRequested
            && old.exit.is_none()
            && !old.closed
            && !old.compositor_lost
            && old.error.is_none()
            && old.input.is_empty();
        if !leaving
            || old.to_rebuild()
            || old.wallpaper_sound_disabled()
            || !self.unshown_admits(assignment)
        {
            return None;
        }
        if self.recovery.can_park(old.ticket).is_err() {
            return None;
        }
        if let Err(reason) = Recovery::park_memory_admits(&self.memory_roots) {
            journal(&format!("manager output {name}: not parked: {reason}"));
            return None;
        }
        Some(ParkKey {
            assignment: assignment.clone(),
            launched: old.launched.clone(),
        })
    }

    /// The process `active[name]` leaves its output once its successor has
    /// shown: it parks when it can ([`Self::park_key`]), otherwise it stops.
    /// Returns whether it was asked to park; its successor's wait for it
    /// grows by [`PARK_LIMIT`] then.
    pub(in crate::manager_runtime) fn leave_output(&mut self, name: &str, shown: Shown) -> bool {
        let Some(old) = self.active.get(name) else {
            return false;
        };
        if self.park_key(name, old).is_some() {
            let nonce = self.recovery.next_park_nonce();
            let old = self.active.get_mut(name).expect("checked above");
            let request = json!({"command":"park","request":old.ticket.request,"nonce":nonce});
            match send_until(
                &mut old.stream,
                &request,
                Instant::now() + Duration::from_secs(1),
            )
            .and_then(|()| old.stream.set_nonblocking(true).map_err(Into::into))
            {
                Ok(()) => {
                    old.stop = WorkerStop::Parking {
                        nonce,
                        deadline: Instant::now() + PARK_LIMIT,
                    };
                    return true;
                }
                Err(error) => journal(&format!(
                    "manager output {name}: park request failed: {error:#}"
                )),
            }
        }
        if let Some(old) = self.active.get_mut(name) {
            // Reconcile a request error with the actual terminal receipt.
            let _ = stop_worker(old, Leave::to_successor(shown));
        }
        false
    }

    /// Whether the candidate of `name` takes the output over from the
    /// process leaving it: past its first frame, or in its hosted-audio
    /// handoff.
    pub(in crate::manager_runtime) fn successor_takes_over(&self, name: &str) -> bool {
        self.candidates.get(name).is_some_and(|candidate| {
            matches!(candidate.stage, Stage::RetiringOld | Stage::AudioHandoff)
        })
    }

    /// Takes the parked process `active[name]` out of the active slot into
    /// the parked set. `false` when its generation can no longer park: it
    /// stops as it would have without parking and stays.
    pub(in crate::manager_runtime) fn park_left(&mut self, name: &str, now: Instant) -> bool {
        let Some(old) = self.active.get_mut(name) else {
            return false;
        };
        let WorkerStop::Parked(report) = old.stop else {
            return false;
        };
        let confirmed = self
            .state
            .outputs
            .get(name)
            .and_then(|output| output.confirmed.clone());
        let key = match (self.recovery.can_park(old.ticket), confirmed) {
            (Ok(()), Some(assignment)) => ParkKey {
                assignment,
                launched: old.launched.clone(),
            },
            (Err(reason), _) => {
                old.abandon_parking(&reason);
                return false;
            }
            (Ok(()), None) => {
                old.abandon_parking("its output shows nothing");
                return false;
            }
        };
        let old = self.active.remove(name).expect("checked above");
        let ticket = old.ticket;
        let leaving = Leaving {
            root: old.owned,
            stream: old.stream,
            token: old.token,
            key,
            report,
            layers: old.sound_layers,
            media_sent: old.media_sent,
        };
        self.recovery.park(ticket, leaving, now, &self.memory_roots);
        true
    }

    /// Keeps the parked set to its policy on every pass: the setting holds,
    /// the processes of an output that was disconnected or shows no wallpaper go, and all go
    /// when a Shared candidate prepares (its fit counted their memory).
    pub(in crate::manager_runtime) fn keep_parked(&mut self) {
        self.recovery.keep_recent(self.desktop.manager().recent);
        let outputs = self.recovery.parked_outputs();
        if outputs.is_empty() {
            return;
        }
        if !self.group_candidates.is_empty() {
            self.recovery.evict_parked(EvictReason::CandidateMemory);
            return;
        }
        let (disconnected, gone): (BTreeSet<String>, BTreeSet<String>) = (
            outputs
                .iter()
                .filter(|output| self.seen_outputs.connected(output) == Some(false))
                .cloned()
                .collect(),
            outputs
                .iter()
                .filter(|output| {
                    !self.enabled.contains(*output) || !self.desired.contains_key(*output)
                })
                .cloned()
                .collect(),
        );
        self.recovery.evict_parked_where(
            |output| disconnected.contains(output),
            EvictReason::OutputRemoved,
        );
        self.recovery
            .evict_parked_where(|output| gone.contains(output), EvictReason::IntentChanged);
    }

    /// Sends the adopted parked process on `stream` its `show` (decision
    /// `manager/output-change-parked-processes`, worker execution): the
    /// launch's request and connection, desktop mute, sound and the global
    /// pointer setting of `bootstrap`, exactly these six fields. With sound
    /// hosted by the manager the clock endpoint rides on its first byte, as
    /// on a bootstrap's, under the process's launch token as nonce.
    pub(in crate::manager_runtime) fn send_worker_show(
        &self,
        stream: &UnixStream,
        bootstrap: &Value,
        audio_endpoint: Option<std::os::fd::BorrowedFd<'_>>,
    ) -> Result<()> {
        let show = json!({
            "command":"show",
            "request":bootstrap["request"],
            "connection":bootstrap["connection"],
            "desktop":{"muted":bootstrap["desktop_muted"]},
            "sound":{
                "audio":bootstrap["audio"],
                "controller_audio":bootstrap["controller_audio"],
                "audio_endpoint":bootstrap["audio_endpoint"],
            },
            "pointer":bootstrap["pointer"],
        });
        let frame = encode_frame(&show, WORKER_COMMAND_BYTES)?;
        crate::manager::write_bounded_with(
            stream,
            &frame,
            audio_endpoint,
            manager_io_deadline(Instant::now() + Duration::from_secs(5)),
        )?;
        stream.set_nonblocking(true)?;
        Ok(())
    }
}

/// CPU test input only.
#[cfg(all(test, target_os = "linux"))]
impl Recovery {
    /// Parks `worker`, which showed `assignment`, with `gpu_bytes` in its
    /// report, as [`Server::park_left`] does after the receipt: its
    /// generation `request` held first in a removable stand-in scope under
    /// `parent`. Returns its PID.
    pub(in crate::manager_runtime) fn test_park(
        &mut self,
        mut worker: Worker,
        assignment: &Assignment,
        gpu_bytes: u64,
        parent: &Path,
        roots: &wlr_host_env::memory::Roots,
    ) -> u32 {
        worker.ticket = Ticket {
            request: 1000 + self.next_park_nonce(),
            connection: 0,
        };
        self.test_hold_removable_generation(&assignment.output, worker.ticket, parent);
        self.can_park(worker.ticket)
            .expect("a test park is admitted");
        let pid = worker.owned.id();
        let leaving = Leaving {
            root: worker.owned,
            stream: worker.stream,
            token: worker.token,
            key: ParkKey {
                assignment: assignment.clone(),
                launched: worker.launched,
            },
            report: ParkedReport {
                gpu_bytes,
                sound: ParkedSound::None,
                position: Duration::ZERO,
            },
            layers: None,
            media_sent: None,
        };
        self.park(worker.ticket, leaving, Instant::now(), roots);
        pid
    }
}

#[cfg(test)]
#[path = "../tests/manager/parked.rs"]
mod tests;
