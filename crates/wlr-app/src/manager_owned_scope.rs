//! Current-manager generation domains. A saved name is never scope authority.
use super::doubt::Doubt;
use super::*;
use std::process::Child;

#[path = "manager_parked.rs"]
mod parked;
#[path = "manager_spare.rs"]
mod spare;
#[path = "manager_unshown.rs"]
mod unshown;
pub(super) use parked::{EvictReason, PARK_LIMIT, ParkedReport};
pub(super) use spare::LaunchSource;

// Restart policy (decision `groups/unified-restart-backoff-policy`).
#[cfg(test)]
use crate::restart_policy::MAX_RETRY_DELAY;
use crate::restart_policy::{
    MAX_FAILURES, MAX_WINDOW_FAILURES, RETRY_DELAY, RestartBudget, STABLE_RUN, retry_delay,
};
const FORCE_DELAY: Duration = Duration::from_secs(2);
const MAX_LIVE_GENERATIONS: usize = 96;
/// Terminal receipts of retired candidate/superseded generations kept for
/// [`Recovery::generation_history`].
const MAX_GENERATION_RECEIPTS: usize = 8;
/// Why the retry after a destructive failure did not run.
const RETRY_CLEANUP_UNCONFIRMED: &str =
    "automatic retry after destructive retirement skipped: cleanup unconfirmed";

/// The verified delegated service (`cgroup::ServiceDelegation`) with the
/// random epoch naming this manager's scopes.
struct Capability {
    delegation: cgroup::ServiceDelegation,
    epoch: String,
}
impl Capability {
    fn probe() -> Result<Self> {
        let delegation = cgroup::ServiceDelegation::probe()?;
        let mut random = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        let epoch = random.iter().map(|byte| format!("{byte:02x}")).collect();
        Ok(Self { delegation, epoch })
    }
    /// The scope of generation `request`: one that holds the worker root, or
    /// a browser scope beside it (decision `web/browser-scope-at-registration`).
    fn create_scope(&self, request: u64, holds_root: bool) -> Result<Scope> {
        self.create_named(&scope_name(request, holds_root), holds_root)
    }
    /// The scope `spare-<sequence>` of this manager's spare display process,
    /// which holds its root ([`spare`]).
    fn create_spare_scope(&self, sequence: u64) -> Result<Scope> {
        self.create_named(&format!("spare-{sequence}"), true)
    }
    fn create_named(&self, name: &str, holds_root: bool) -> Result<Scope> {
        let mut random = [0; 8];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        let nonce: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let group = cgroup::Group::create(
            &self.delegation,
            &format!("{name}-{nonce}"),
            &cgroup::GroupLimits::default(),
        )?;
        Ok(Scope {
            group,
            epoch: self.epoch.clone(),
            holds_root,
        })
    }
}

/// The name of generation `request`'s scope before its nonce: `worker-` for a
/// scope that holds the root, `web-` for a browser scope.
fn scope_name(request: u64, holds_root: bool) -> String {
    let prefix = if holds_root { "worker" } else { "web" };
    format!("{prefix}-{request}")
}

/// What one generation's scope holds ([`Recovery::hold`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Hold {
    None,
    Root,
    Browser(String),
}

/// One generation's exclusive group under the delegated service.
struct Scope {
    group: cgroup::Group,
    epoch: String,
    /// Web scopes hold browser launches while their worker root stays outside.
    holds_root: bool,
}
impl Scope {
    fn admit_root_on_exec(&self, command: &mut Command) -> Result<()> {
        self.group
            .admit_on_exec(command)
            .context("exact child generation membership not confirmed")
    }
    fn confirm_root(&self, root: &OwnedProcess) -> Result<()> {
        // Pinning did not wait for the child, so its unreaped Child still reserves the PID.
        self.group
            .confirm_member(root.id())
            .context("exact child generation membership not confirmed")
    }
    fn identity(&self) -> Value {
        let (device, inode) = self.group.identity();
        json!({"epoch":self.epoch,"name":self.group.name(),"device":device,"inode":inode,
            "holds_root":self.holds_root})
    }
    fn empty(&self) -> Result<bool> {
        // A removed group has no interface files left to read and no members.
        Ok(self.group.removed() || !self.group.populated()?)
    }
    /// Emptiness that also holds afterwards. A browser scope's members enter
    /// it from `pre_exec` after fork, so a child of a worker that died in
    /// that window can still join after `populated 0` was read; only the
    /// removal of the whole empty subtree rules out a later member (decision
    /// `web/browser-scope-in-generation`). A scope that holds the root has no
    /// such window: its root is reaped.
    fn settle_empty(&mut self) -> Result<bool> {
        if self.holds_root || self.group.removed() {
            return self.empty();
        }
        if self.group.populated()? {
            return Ok(false);
        }
        cgroup::remove_if_empty(&mut self.group)
    }
    /// The extinction fact of this scope: empty for a root scope, removed
    /// for a browser scope ([`Self::settle_empty`]).
    fn proven_empty(&self) -> Result<bool> {
        if self.holds_root {
            self.empty()
        } else {
            Ok(self.group.removed())
        }
    }
    fn kill(&self) -> Result<()> {
        Ok(self.group.kill()?)
    }
    fn remove(&mut self) -> Result<()> {
        // The name is used only to remove an already-proven empty directory,
        // and only while the original authority and its parent FD remain held.
        Ok(self.group.remove_empty()?)
    }
}

/// All facts are required. CPU controls exercise this predicate; only Scope's
/// actual held kernel interface supplies subtree_empty in production.
struct ExtinctionFacts {
    closed: bool,
    launch_pending: bool,
    root_reaped: bool,
    subtree_empty: bool,
    audio_terminal: bool,
    all_paths_contained: bool,
}
impl ExtinctionFacts {
    fn complete(&self) -> bool {
        self.closed
            && !self.launch_pending
            && self.root_reaped
            && self.subtree_empty
            && self.audio_terminal
            && self.all_paths_contained
    }
}

fn clean_exit(clean: Option<bool>, exit: Option<&Value>) -> bool {
    clean == Some(true) && exit.is_some_and(|exit| exit["kind"] == "exit-code" && exit["code"] == 0)
}

struct ScopeExtinct {
    request: u64,
    output: String,
    identity: Value,
    clean: Option<bool>,
    root_created: bool,
    exit: Option<Value>,
    failure: String,
}
/// The end of a generation whose process reported no reason.
pub(super) const UNREPORTED_END: &str = "generation ended without clean receipt";

/// The reason in a receipt; a generation that reported none still ended.
fn receipt_failure(failure: Option<&str>) -> String {
    failure.unwrap_or(UNREPORTED_END).to_owned()
}
impl ScopeExtinct {
    fn value(&self) -> Value {
        json!({"kind":"scope-extinct","request":self.request,"output":self.output,"scope":self.identity,"clean_receipt":self.clean,"root_created":self.root_created,"root_exit":self.exit,"failure":self.failure,"orphan_wait":"not-claimed"})
    }
}
enum PartialRoot {
    Pinned(OwnedProcess),
    Unpinned(Child),
}
impl PartialRoot {
    fn retire(&mut self, force_allowed: bool) -> Result<Option<std::process::ExitStatus>> {
        match self {
            Self::Pinned(root) => {
                root.request_stop()?;
                root.try_wait()
            }
            Self::Unpinned(child) => {
                if let Some(exit) = child.try_wait()? {
                    return Ok(Some(exit));
                }
                if force_allowed {
                    // No assignment was authorized if pidfd acquisition failed.
                    child.kill()?;
                } else {
                    // The unreaped Child still reserves this PID.
                    use rustix::process::{Pid, Signal, kill_process};
                    match kill_process(Pid::from_child(child), Signal::TERM) {
                        Ok(()) | Err(rustix::io::Errno::SRCH) => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                child.try_wait().map_err(Into::into)
            }
        }
    }
    fn force_kill(&mut self) -> Result<()> {
        match self {
            Self::Pinned(root) => root.force_kill(),
            Self::Unpinned(child) => match child.try_wait()? {
                Some(_) => Ok(()),
                None => child.kill().map_err(Into::into),
            },
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioOwnership {
    None,
    Registered(u64),
    Submitted(u64),
    Retired(u64),
}
impl AudioOwnership {
    fn terminal(self) -> bool {
        matches!(self, Self::None | Self::Retired(_))
    }
}
/// What a held generation is to its owner key (decision
/// `shared/group-candidate-generation-scope`). Only an ordinary generation
/// owns the key's restart episode; the other two are the make-before-break
/// pair of a Shared group (decision `shared/group-make-before-break`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// The generation of its key: its unclean extinction is the key's
    /// failure, recorded durably before any automatic restart.
    Ordinary,
    /// A Shared group's make-before-break candidate next to the ordinary
    /// generation of the same `@shared:<id>`. Its failure is a rejected
    /// assignment, never the group's restart history.
    Candidate,
    /// The former ordinary generation after its candidate took the group
    /// over; it retires and its extinction is history of this generation,
    /// not a failure of the group the candidate now owns.
    Superseded,
}
struct Generation {
    output: String,
    ticket: Ticket,
    intent: u64,
    role: Role,
    web: bool,
    scope: Option<Scope>,
    partial: Option<PartialRoot>,
    launch_pending: bool,
    authorized: bool,
    root_created: bool,
    root_reaped: bool,
    closed: bool,
    proof_committed: bool,
    audio: AudioOwnership,
    clean: Option<bool>,
    exit: Option<Value>,
    failure: Option<String>,
    retirement_observation: Option<String>,
    compositor_lost: bool,
    force_at: Option<Instant>,
    /// The end of this process is in doubt; it goes with the generation,
    /// which is held until the end is proven.
    doubt: Option<Doubt>,
}
impl Generation {
    fn clean_exit(&self) -> bool {
        clean_exit(self.clean, self.exit.as_ref())
    }

    fn unconfirmed_web(&self) -> bool {
        self.web && self.scope.is_none() && self.authorized && self.clean != Some(true)
    }

    /// The process confirmed no cleanup, and no scope can prove it.
    fn unprovable(&self) -> bool {
        self.scope.is_none()
            && self.root_reaped
            && self.partial.is_none()
            && self.authorized
            && self.clean != Some(true)
            && self.audio.terminal()
    }

    /// The extinction proof of this closed held generation once every
    /// barrier holds; `None` while any is missing.
    fn extinct(&self) -> Result<Option<ScopeExtinct>> {
        let Some(scope) = &self.scope else {
            return Ok(None);
        };
        let facts = ExtinctionFacts {
            closed: self.closed,
            launch_pending: self.launch_pending,
            root_reaped: self.root_reaped,
            subtree_empty: scope.proven_empty()?,
            audio_terminal: self.audio.terminal(),
            all_paths_contained: true,
        };
        if !facts.complete() {
            return Ok(None);
        }
        Ok(Some(ScopeExtinct {
            request: self.ticket.request,
            output: self.output.clone(),
            identity: scope.identity(),
            clean: self.clean,
            root_created: self.root_created,
            exit: self.exit.clone(),
            failure: receipt_failure(self.failure.as_deref()),
        }))
    }
    /// The first reason stays; a later one is a consequence.
    fn close(&mut self, reason: Option<&str>, now: Instant) {
        if let Some(reason) = reason {
            self.failure.get_or_insert_with(|| bounded_reason(reason));
        }
        self.begin_retirement(now);
    }
    fn begin_retirement(&mut self, now: Instant) {
        self.closed = true;
        self.launch_pending = false;
        self.force_at.get_or_insert(now + FORCE_DELAY);
        if !self.root_created {
            self.root_reaped = true;
        }
    }
}
#[derive(Debug, Clone)]
enum RetryPhase {
    Retiring,
    Backoff(Instant),
    Monitoring,
    Exhausted,
    Blocked(String),
}
#[derive(Debug, Clone)]
pub(super) struct Episode {
    intent: u64,
    phase: RetryPhase,
    history: Vec<Value>,
    durable: bool,
    auto_retry: bool,
    pending_proof: bool,
    retired_at: Option<Instant>,
    budget: RestartBudget,
    /// The one automatic retry after a failure past the destructive
    /// retirement boundary was taken since the output last became Active
    /// (decision `manager/retry-once-after-destructive-retirement`).
    retry_after_retirement: bool,
}
impl Episode {
    pub(super) fn awaits_recover(&self) -> bool {
        matches!(self.phase, RetryPhase::Blocked(_) | RetryPhase::Exhausted)
    }

    pub(super) fn retry_pending(&self) -> bool {
        self.auto_retry && matches!(self.phase, RetryPhase::Retiring | RetryPhase::Backoff(_))
    }

    fn new(intent: u64, auto_retry: bool) -> Self {
        Self {
            intent,
            phase: RetryPhase::Retiring,
            history: Vec::new(),
            durable: false,
            auto_retry,
            pending_proof: false,
            retired_at: None,
            budget: RestartBudget::default(),
            retry_after_retirement: false,
        }
    }
    fn ready(&self, now: Instant, intent: u64, enabled: bool) -> bool {
        self.durable
            && self.auto_retry
            && self.intent == intent
            && enabled
            && matches!(self.phase,RetryPhase::Backoff(at) if now>=at)
    }
    fn retired(&mut self, now: Instant) {
        self.retired_at = Some(now);
        self.durable = false;
        self.phase = match self.budget.fail(now) {
            Some(delay) => RetryPhase::Backoff(now + delay),
            None => RetryPhase::Exhausted,
        };
    }
    /// Observation of the restarted owner: a run of [`STABLE_RUN`] resets
    /// the failures in a row (not the window).
    fn observe_running(&mut self, running: bool, now: Instant) {
        self.budget
            .observe_running(running && matches!(self.phase, RetryPhase::Monitoring), now);
    }
}

// A bounded metadata snapshot for unpublished user-intent transactions. Kernel
// authority/Child/audio owners are never cloned or rolled back by this snapshot.
pub(super) struct IntentSnapshot {
    intents: BTreeMap<String, u64>,
    next_intent: u64,
    episodes: BTreeMap<String, Episode>,
    queued_apply: BTreeSet<String>,
}

impl IntentSnapshot {
    pub(super) fn episode(&self, name: &str) -> Option<&Episode> {
        self.episodes.get(name)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Shutdown {
    Signal,
    Quiesce,
}

impl Shutdown {
    fn cleanup_only_for(self, owner: &str) -> bool {
        match self {
            Self::Signal => true,
            Self::Quiesce => !owner.starts_with("@shared:"),
        }
    }
}

#[derive(Default)]
pub(super) struct Recovery {
    capability: Option<Capability>,
    unavailable: Option<String>,
    shutdown: Option<Shutdown>,
    shutdown_unclean: bool,
    shutdown_escalated: bool,
    /// A generation of this manager epoch was released without proof that all
    /// its processes ended: no later shutdown can certify clean cleanup.
    unconfirmed_release: bool,
    intents: BTreeMap<String, u64>,
    next_intent: u64,
    generations: BTreeMap<u64, Generation>,
    episodes: BTreeMap<String, Episode>,
    queued_apply: BTreeSet<String>,
    /// The `now` of the last pass that observed restarted owners and took due
    /// retries: a backoff or stable run ending after it still needs a pass.
    observed_at: Option<Instant>,
    /// Receipts of retired candidate/superseded generations, oldest first.
    receipts: std::collections::VecDeque<(u64, Value)>,
    /// The spare display process and the spares being retired.
    spares: spare::Spares,
    /// Parked display processes and the evicted ones being retired.
    parked: parked::ParkedSet,
}
impl Recovery {
    fn unsupported_reason(&self) -> Option<&str> {
        self.capability.is_none().then(|| {
            self.unavailable
                .as_deref()
                .unwrap_or("generation fence has not been probed")
        })
    }
    pub(super) fn require_group_capability(&self) -> Result<()> {
        if let Some(reason) = self.unsupported_reason() {
            bail!("managed shared group requires verified delegated-v1 ownership: {reason}");
        }
        Ok(())
    }
    pub(super) fn snapshot_intent(&self) -> IntentSnapshot {
        IntentSnapshot {
            intents: self.intents.clone(),
            next_intent: self.next_intent,
            episodes: self.episodes.clone(),
            queued_apply: self.queued_apply.clone(),
        }
    }
    pub(super) fn restore_intent(&mut self, previous: IntentSnapshot) {
        self.intents = previous.intents;
        self.next_intent = previous.next_intent;
        self.episodes = previous.episodes;
        self.queued_apply = previous.queued_apply;
    }
    pub(super) fn episode(&self, name: &str) -> Option<&Episode> {
        self.episodes.get(name)
    }
    /// Restores the blocked assignment's episode with the current intent epoch
    /// (decision `manager/rollback-before-first-frame`). The rejected generation
    /// still owns its cleanup; its receipt belongs to that generation alone.
    pub(super) fn restore_blocked_episode(&mut self, name: &str, episode: Option<Episode>) {
        let intent = self.intents.get(name).copied().unwrap_or(0);
        for generation in self.generations.values_mut() {
            if generation.output == name && generation.intent == intent {
                generation.role = Role::Superseded;
            }
        }
        self.queued_apply.remove(name);
        if let Some(mut episode) = episode {
            episode.intent = intent;
            self.episodes.insert(name.to_owned(), episode);
        } else {
            self.episodes.remove(name);
        }
    }
    pub(super) fn probe_fence() -> Self {
        let mut recovery = Self::default();
        recovery.set_capability(Capability::probe());
        recovery
    }
    fn set_capability(&mut self, probe: Result<Capability>) {
        match probe {
            Ok(capability) => {
                self.capability = Some(capability);
                self.unavailable = None;
            }
            Err(error) => {
                self.capability = None;
                self.unavailable = Some(bounded(&error));
            }
        }
    }
    pub(super) fn status(&self) -> Value {
        let episodes: Vec<_> = self.episodes.iter().map(|(name,episode)| json!({"output":name,"intent":episode.intent,"failed_attempts":episode.budget.failures,"phase":match &episode.phase {RetryPhase::Retiring=>"retiring",RetryPhase::Backoff(_)=>"backoff",RetryPhase::Monitoring=>"monitoring",RetryPhase::Exhausted=>"recovery-exhausted",RetryPhase::Blocked(_)=>"blocked"},"blocker":if let RetryPhase::Blocked(reason)=&episode.phase {Some(reason)}else{None},"history":episode.history,"durable":episode.durable})).collect();
        let generations:Vec<_>=self.generations.values().map(|generation|json!({"output":generation.output,"request":generation.ticket.request,"intent":generation.intent,"role":match generation.role {Role::Ordinary=>"ordinary",Role::Candidate=>"candidate",Role::Superseded=>"superseded"},"scope":generation.scope.as_ref().map(Scope::identity),"closed":generation.closed,"launch_pending":generation.launch_pending,"root_created":generation.root_created,"root_reaped":generation.root_reaped,"clean_receipt":generation.clean,"audio":format!("{:?}",generation.audio),"failure":generation.failure})).collect();
        json!({"generations":generations,"policy":if self.capability.is_some(){"delegated-v1"}else{"unsupported"},"unsupported_reason":self.unsupported_reason(),"held_generations":self.generations.len(),"episodes":episodes})
    }
    pub(super) fn change_intent(&mut self, name: &str) -> Result<()> {
        self.next_intent = self
            .next_intent
            .checked_add(1)
            .context("recovery intent exhausted")?;
        self.intents.insert(name.to_owned(), self.next_intent);
        self.episodes.remove(name);
        self.queued_apply.remove(name);
        Ok(())
    }
    pub(super) fn consume_retry(&mut self, name: &str, now: Instant, enabled: bool) -> bool {
        let intent = self.intents.get(name).copied().unwrap_or(0);
        if let Some(episode) = self
            .episodes
            .get_mut(name)
            .filter(|episode| episode.ready(now, intent, enabled))
        {
            episode.phase = RetryPhase::Monitoring;
            true
        } else {
            false
        }
    }
    pub(super) fn retarget_closed(&mut self, name: &str) -> Result<bool> {
        let previous = self.episodes.remove(name);
        self.change_intent(name)?;
        if let Some(mut previous) = previous {
            let ready_at = previous
                .retired_at
                .context("closed episode lacks retirement time")?
                + RETRY_DELAY;
            previous.intent = self.intents[name];
            previous.budget.failures = 0;
            previous.auto_retry = true;
            previous.retry_after_retirement = false;
            let deferred = Instant::now() < ready_at;
            previous.phase = if deferred {
                RetryPhase::Backoff(ready_at)
            } else {
                RetryPhase::Monitoring
            };
            self.episodes.insert(name.to_owned(), previous);
            Ok(deferred)
        } else {
            Ok(false)
        }
    }
    /// Arms the one automatic retry of `name` after its candidate failed past
    /// the destructive retirement boundary (decision
    /// `manager/retry-once-after-destructive-retirement`). The retry runs
    /// through the ordinary restart path, so only after every closed
    /// generation of `name` is proven extinct. `false`: already taken since
    /// the last Active, and the caller blocks as before.
    pub(super) fn arm_retry_after_retirement(&mut self, name: &str) -> bool {
        let intent = self.intents.get(name).copied().unwrap_or(0);
        let episode = self
            .episodes
            .entry(name.to_owned())
            .or_insert_with(|| Episode::new(intent, true));
        if episode.intent != intent {
            *episode = Episode::new(intent, true);
        }
        if episode.retry_after_retirement {
            return false;
        }
        episode.retry_after_retirement = true;
        episode.auto_retry = true;
        episode.phase = RetryPhase::Retiring;
        true
    }
    /// The armed retry after a destructive failure was launched and not yet
    /// settled by an Active worker.
    pub(super) fn retry_after_retirement_armed(&self, name: &str) -> bool {
        self.episodes
            .get(name)
            .is_some_and(|episode| episode.retry_after_retirement && episode.auto_retry)
    }
    /// Blocks the armed retry of `name`: the failed worker's cleanup was not
    /// confirmed. Nothing happens when no retry is armed.
    pub(super) fn block_retry_after_retirement(&mut self, name: &str) {
        if self.retry_after_retirement_armed(name) {
            self.block(name, RETRY_CLEANUP_UNCONFIRMED);
            journal(&format!(
                "manager output {name}: {RETRY_CLEANUP_UNCONFIRMED}"
            ));
        }
    }
    /// `name` became Active: the retry after a destructive failure is
    /// available again. `true`: this Active settled an armed retry.
    pub(super) fn retry_after_retirement_succeeded(&mut self, name: &str) -> bool {
        self.episodes
            .get_mut(name)
            .is_some_and(|episode| std::mem::take(&mut episode.retry_after_retirement))
    }
    pub(super) fn awaiting_retry(&self, name: &str) -> bool {
        self.episodes.get(name).is_some_and(|episode| {
            matches!(episode.phase, RetryPhase::Backoff(_)) && episode.auto_retry
        })
    }
    pub(super) fn retry_pending(&self, name: &str) -> bool {
        self.episode(name).is_some_and(Episode::retry_pending)
    }
    /// The backoff of `name` has elapsed under its current intent and the
    /// restart is still wanted; [`Self::consume_retry`] takes it.
    pub(super) fn retry_due(&self, name: &str, now: Instant, enabled: bool) -> bool {
        let intent = self.intents.get(name).copied().unwrap_or(0);
        self.episodes
            .get(name)
            .is_some_and(|episode| episode.ready(now, intent, enabled))
    }
    /// Automatic restart of `name` stopped at its limit (not by a user stop).
    pub(super) fn exhausted(&self, name: &str) -> bool {
        let intent = self.intents.get(name).copied().unwrap_or(0);
        self.episodes.get(name).is_some_and(|episode| {
            episode.auto_retry
                && episode.intent == intent
                && matches!(episode.phase, RetryPhase::Exhausted)
        })
    }
    /// The generation of `ticket` no longer decides about its output.
    pub(super) fn superseded(&self, ticket: Ticket) -> bool {
        self.generations
            .get(&ticket.request)
            .is_some_and(|generation| generation.role == Role::Superseded)
    }
    /// Automatic restart of `name` is blocked under its current intent.
    fn blocked(&self, name: &str) -> bool {
        let intent = self.intents.get(name).copied().unwrap_or(0);
        self.episodes.get(name).is_some_and(|episode| {
            episode.intent == intent && matches!(episode.phase, RetryPhase::Blocked(_))
        })
    }
    /// One launch past an exhausted limit, for a group whose sound caused every
    /// failure (decision `groups/exhausted-sound-failures-start-silent`): the episode continues as after a restart, with a
    /// fresh count in a row and the hour window kept, so a later failure takes
    /// the ordinary restart path.
    pub(super) fn restart_without_audio(&mut self, name: &str) -> bool {
        if !self.exhausted(name) {
            return false;
        }
        let episode = self.episodes.get_mut(name).expect("exhausted episode");
        episode.budget.failures = 0;
        episode.budget.running_since = None;
        episode.phase = RetryPhase::Monitoring;
        true
    }
    /// Restart limits and the failures of `name` within the hour window, for
    /// a status record that is not a restart state (decision `groups/exhausted-sound-failures-start-silent`).
    pub(super) fn restart_limits(&self, name: &str) -> (u32, u32, u32) {
        let window = self
            .episodes
            .get(name)
            .map_or(0, |episode| episode.budget.recent.len());
        (
            u32::from(MAX_FAILURES),
            u32::try_from(window).unwrap_or(u32::MAX),
            u32::try_from(MAX_WINDOW_FAILURES).unwrap_or(u32::MAX),
        )
    }
    /// A failure of `name` is handled by bounded automatic restart.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn auto_restarting(&self, name: &str) -> bool {
        self.episodes
            .get(name)
            .is_some_and(|episode| episode.auto_retry)
    }
    /// User stop: the episode stays as history and extinction evidence, but
    /// never restarts again. A later Start, Apply or recover begins anew.
    pub(super) fn cancel_restart(&mut self, name: &str) {
        if let Some(episode) = self.episodes.get_mut(name) {
            episode.auto_retry = false;
            if !matches!(episode.phase, RetryPhase::Retiring) {
                episode.phase = RetryPhase::Blocked("stopped by user".into());
            }
        }
    }
    /// Restart state of `name` for the typed status; `None` while nothing
    /// failed since the last stable run.
    pub(super) fn restart_status(
        &self,
        name: &str,
        project: String,
    ) -> Option<wlr_control::protocol::ProcessRestart> {
        use wlr_control::protocol::RestartState;
        let episode = self.episodes.get(name)?;
        let (state, retry_delay_ms) = match &episode.phase {
            RetryPhase::Retiring if episode.auto_retry => (RestartState::Retiring, None),
            RetryPhase::Retiring | RetryPhase::Blocked(_) => (RestartState::Blocked, None),
            RetryPhase::Backoff(_) if episode.auto_retry => (
                RestartState::Waiting,
                u64::try_from(retry_delay(episode.budget.failures).as_millis()).ok(),
            ),
            RetryPhase::Backoff(_) => (RestartState::Blocked, None),
            RetryPhase::Monitoring if episode.budget.failures == 0 => return None,
            RetryPhase::Monitoring => (RestartState::Restarted, None),
            RetryPhase::Exhausted => (RestartState::Exhausted, None),
        };
        Some(wlr_control::protocol::ProcessRestart {
            state,
            project,
            failures: u32::from(episode.budget.failures),
            limit: u32::from(MAX_FAILURES),
            window_failures: u32::try_from(episode.budget.recent.len()).unwrap_or(u32::MAX),
            window_limit: u32::try_from(MAX_WINDOW_FAILURES).unwrap_or(u32::MAX),
            retry_delay_ms,
            // A blocked restart failed before the first frame; any other
            // failure ended a process that ran (decision
            // `protocol/status-error-codes`).
            reason: episode
                .history
                .last()
                .and_then(|receipt| receipt["failure"].as_str())
                .map(str::to_owned)
                .or_else(|| match &episode.phase {
                    // A failure before the first frame may have no
                    // retirement receipt yet (clean root exit).
                    RetryPhase::Blocked(reason) => Some(reason.clone()),
                    _ => None,
                })
                .map(|reason| {
                    let code = if matches!(state, RestartState::Blocked) {
                        wlr_control::protocol::ProblemCode::ActivationFailed
                    } else {
                        wlr_control::protocol::ProblemCode::ProcessExited
                    };
                    crate::manager::problem(code, &reason)
                }),
        })
    }
    pub(super) fn register(&mut self, assignment: &Assignment, ticket: Ticket) -> Result<()> {
        self.register_role(assignment, ticket, Role::Ordinary, Capability::create_scope)
    }
    /// Registers a generation of `assignment.output` in `role`; with the
    /// capability, `create` makes its held scope in the delegated service
    /// root: one that holds the root of a Scene or Video worker, a browser
    /// scope beside the root of a Web worker (decision
    /// `web/browser-scope-at-registration`; production:
    /// [`Capability::create_scope`]; CPU tests: a stand-in directory).
    fn register_role(
        &mut self,
        assignment: &Assignment,
        ticket: Ticket,
        role: Role,
        create: impl FnOnce(&Capability, u64, bool) -> Result<Scope>,
    ) -> Result<()> {
        let web = self.admit_registration(assignment, ticket)?;
        // Capability/create precedes prepare_controller_audio and every spawn.
        let scope = match self
            .capability
            .as_ref()
            .map(|capability| create(capability, ticket.request, !web))
            .transpose()
        {
            Ok(scope) => scope,
            Err(error) => {
                self.unavailable = Some(bounded(&error));
                self.capability = None;
                return Err(error);
            }
        };
        self.insert_generation(assignment, ticket, role, web, scope);
        Ok(())
    }
    /// Whether generation `ticket` of `assignment` may be registered now: not
    /// after shutdown began, within the bound, not twice, and its project
    /// resolves. Returns whether it is a Web generation.
    fn admit_registration(&self, assignment: &Assignment, ticket: Ticket) -> Result<bool> {
        // Every worker needs a registered generation before spawn
        // (decision `manager/sigterm-exit-reflects-cleanup`).
        ensure!(
            !self.shutdown_started(),
            "no new generation of {} after shutdown began",
            assignment.output
        );
        ensure!(
            self.generations.len() < MAX_LIVE_GENERATIONS,
            "owned generation bound exceeded; retire previous owners"
        );
        ensure!(
            !self.generations.contains_key(&ticket.request),
            "generation already registered"
        );
        let resolved =
            crate::project_selection::resolve(&assignment.project, &assignment.dependencies)?;
        Ok(resolved.project().kind() == wlr_content::ProjectKind::Web)
    }
    /// Holds the admitted generation `ticket` of `assignment` with `scope`,
    /// its launch pending.
    fn insert_generation(
        &mut self,
        assignment: &Assignment,
        ticket: Ticket,
        role: Role,
        web: bool,
        scope: Option<Scope>,
    ) {
        let intent = self.intents.get(&assignment.output).copied().unwrap_or(0);
        self.generations.insert(
            ticket.request,
            Generation {
                output: assignment.output.clone(),
                ticket,
                intent,
                role,
                web,
                scope,
                partial: None,
                launch_pending: true,
                audio: AudioOwnership::None,
                authorized: false,
                root_created: false,
                root_reaped: false,
                closed: false,
                proof_committed: false,
                clean: None,
                exit: None,
                failure: None,
                retirement_observation: None,
                compositor_lost: false,
                force_at: None,
                doubt: None,
            },
        );
    }
    pub(super) fn register_group(&mut self, assignment: &Assignment, ticket: Ticket) -> Result<()> {
        self.register_group_with(assignment, ticket, Capability::create_scope)
    }
    fn register_group_with(
        &mut self,
        assignment: &Assignment,
        ticket: Ticket,
        create: impl FnOnce(&Capability, u64, bool) -> Result<Scope>,
    ) -> Result<()> {
        self.require_group_capability()?;
        self.register_role(assignment, ticket, Role::Ordinary, create)?;
        self.require_held_scope(ticket)
    }
    /// A Shared generation without a held scope never reaches audio,
    /// bootstrap or a child: it is closed and refused.
    fn require_held_scope(&mut self, ticket: Ticket) -> Result<()> {
        let generation = self
            .generations
            .get_mut(&ticket.request)
            .expect("just registered group");
        if generation.scope.is_none() {
            generation.close(
                Some("shared launch has no held generation scope"),
                Instant::now(),
            );
            bail!(
                "shared launch requires an actual held generation scope before audio/bootstrap/child"
            );
        }
        Ok(())
    }
    pub(super) fn spawn_root(
        &mut self,
        ticket: Ticket,
        command: &mut Command,
        spawn: impl FnOnce(&mut Command) -> std::io::Result<Child>,
    ) -> Result<OwnedProcess> {
        let generation = self
            .generations
            .get_mut(&ticket.request)
            .expect("register generation before child spawn");
        let root_scope = generation.scope.as_ref().filter(|scope| scope.holds_root);
        if let Some(scope) = root_scope {
            scope.admit_root_on_exec(command)?;
        }
        let child = spawn(command)?;
        generation.root_created = true;
        let root = match OwnedProcess::new_unreaped(child) {
            Ok(root) => root,
            Err((child, error)) => {
                generation.partial = Some(PartialRoot::Unpinned(child));
                return Err(error);
            }
        };
        if let Some(scope) = root_scope
            && let Err(error) = scope.confirm_root(&root)
        {
            generation.partial = Some(PartialRoot::Pinned(root));
            return Err(error);
        }
        Ok(root)
    }
    pub(super) fn retain_failed_root(&mut self, ticket: Ticket, root: OwnedProcess) {
        self.generations
            .get_mut(&ticket.request)
            .expect("registered failed launch")
            .partial = Some(PartialRoot::Pinned(root));
    }
    pub(super) fn launch_finished(&mut self, ticket: Ticket) {
        let generation = self
            .generations
            .get_mut(&ticket.request)
            .expect("registered launch");
        generation.launch_pending = false;
        generation.authorized = true;
    }
    pub(super) fn close(&mut self, ticket: Ticket, reason: &str, now: Instant) {
        if let Some(generation) = self.generations.get_mut(&ticket.request) {
            generation.close(Some(reason), now);
        }
    }
    pub(super) fn closed(&self, ticket: Ticket) -> bool {
        self.generations
            .get(&ticket.request)
            .is_some_and(|generation| generation.closed)
    }
    pub(super) fn note(&mut self, worker: &Worker) {
        if let Some(generation) = self.generations.get_mut(&worker.ticket.request) {
            let cleanup_only = self
                .shutdown
                .is_some_and(|mode| mode.cleanup_only_for(&generation.output));
            generation.root_reaped |= worker.exit.is_some();
            generation.clean = worker.clean;
            generation.exit = worker.exit.map(WorkerExit::observed).map(WorkerExit::value);
            generation.compositor_lost = worker.compositor_lost;
            // A clean worker can leave quarantine before its scope is released.
            if generation.scope.is_some()
                && generation.clean_exit()
                && worker.stop_failures.retirement_observation.is_some()
                && generation.retirement_observation.is_none()
            {
                generation.retirement_observation =
                    Some(worker.retirement_diagnostic("owned worker failed during retirement"));
            }
            if cleanup_only && let Some(reason) = worker.shutdown_failure() {
                if worker.error.is_some() {
                    generation.failure = Some(bounded_reason(reason));
                } else {
                    generation.failure.get_or_insert_with(|| reason.into());
                }
            }
            if !cleanup_only
                && (matches!(
                    worker.stage,
                    Stage::Retiring | Stage::Failed | Stage::CleanupUnconfirmed
                ) || worker.exit.is_some())
            {
                generation.close(worker.error.as_deref(), Instant::now());
            }
        }
    }
    pub(super) fn failed_active(&mut self, worker: &Worker) {
        let Some(generation) = self.generations.get_mut(&worker.ticket.request) else {
            return;
        };
        if generation.role != Role::Ordinary {
            // A candidate's failure is a rejected assignment, a superseded
            // generation's is its own history: neither is the key's episode.
            generation.close(worker.error.as_deref(), Instant::now());
            return;
        }
        let current = self.intents.get(&generation.output).copied().unwrap_or(0);
        if generation.intent != current || generation.scope.is_none() {
            return;
        }
        generation.close(worker.error.as_deref(), Instant::now());
        self.episodes
            .entry(generation.output.clone())
            .or_insert_with(|| Episode::new(current, true))
            .phase = RetryPhase::Retiring;
    }
    /// Records the kind the bootstrap dispatches. The worker can start a
    /// browser only with the Web helper paths of a Web bootstrap, so this
    /// kind, not the one read at registration, marks a Web generation.
    pub(super) fn set_dispatch_kind(
        &mut self,
        ticket: Ticket,
        kind: Option<wlr_content::ProjectKind>,
    ) {
        if let Some(generation) = self.generations.get_mut(&ticket.request) {
            generation.web = kind == Some(wlr_content::ProjectKind::Web);
        }
    }
    /// The generation holds a manager scope whose extinction can be proven:
    /// a root scope or a browser scope.
    pub(super) fn proves_extinction(&self, ticket: Ticket) -> bool {
        self.scope(ticket).is_some()
    }
    /// What the generation's scope holds: the worker root, the browser
    /// subtree of a Web launch with the scope's name, or nothing.
    pub(super) fn hold(&self, ticket: Ticket) -> Hold {
        match self.scope(ticket) {
            None => Hold::None,
            Some(scope) if scope.holds_root => Hold::Root,
            Some(scope) => Hold::Browser(scope.group.name().to_owned()),
        }
    }
    /// The generation's scope holds its worker root.
    pub(super) fn fenced(&self, ticket: Ticket) -> bool {
        self.scope(ticket).is_some_and(|scope| scope.holds_root)
    }
    /// The worker's requested stop is bounded by its own kill deadline, not
    /// by its generation's scope: its root lies outside that scope.
    pub(super) fn bounds_own_stop(&self, worker: &Worker) -> bool {
        worker.stop != WorkerStop::NotRequested && !self.fenced(worker.ticket)
    }
    /// Enforces the stop deadline of a root outside its generation's scope,
    /// an independent worker's or a group's (decision
    /// `manager/root-stop-bound-outside-scope`). A root in its scope is killed
    /// by the scope's `cgroup.kill` at the generation's deadline, and a
    /// shutdown kills every root by its own escalation.
    pub(super) fn bound_root_stop(&self, worker: &mut Worker, now: Instant) -> RootKill {
        if !self.bounds_own_stop(worker) || self.shutdown_started() {
            return RootKill::NotDue;
        }
        worker.kill_overdue_root(now)
    }
    fn scope(&self, ticket: Ticket) -> Option<&Scope> {
        self.generations
            .get(&ticket.request)
            .and_then(|generation| generation.scope.as_ref())
    }
    /// Every held generation of a Shared process is a running root in `roots`
    /// or one of the candidates `aborting`, which an accepted quiesce stops
    /// (decision `shared/group-candidate-generation-scope`). Any other still
    /// retires or launches, and its receipts are not the certificate's.
    /// Restart episodes hold no process and do not count.
    pub(super) fn groups_settled(&self, roots: &BTreeSet<u64>, aborting: &[(String, u64)]) -> bool {
        self.generations
            .iter()
            .filter(|(request, generation)| {
                generation.output.starts_with("@shared:")
                    && !aborting.iter().any(|(_, candidate)| candidate == *request)
            })
            .all(|(request, generation)| {
                roots.contains(request)
                    && !generation.closed
                    && !generation.launch_pending
                    && generation.partial.is_none()
                    && generation.role == Role::Ordinary
            })
    }
    /// Some held generation or episode is being retired: scope emptiness and
    /// the retry of a durable write have no fd, so the loop polls them.
    /// A backoff is not included: it has a deadline
    /// ([`Server::restart_deadline`]).
    pub(super) fn retiring(&self) -> bool {
        self.generations.values().any(|generation| {
            generation.closed || generation.launch_pending || generation.partial.is_some()
        }) || self.spares.retiring()
            || self.parked.retiring()
            || self
                .episodes
                .values()
                .any(|episode| matches!(episode.phase, RetryPhase::Retiring))
    }
    pub(super) fn has_owners(&self) -> bool {
        !self.generations.is_empty() || self.spares.retiring() || self.parked.retiring()
    }
    /// Requests of every registered generation of `key` (an output or a
    /// group owner `@shared:<id>`), oldest first. A group has two while a
    /// make-before-break candidate runs next to its generation (decision `shared/group-make-before-break`).
    pub(super) fn group_generations(&self, key: &str) -> impl Iterator<Item = u64> + '_ {
        let key = key.to_owned();
        self.generations
            .iter()
            .filter(move |(_, generation)| generation.output == key)
            .map(|(request, _)| *request)
    }
    /// Registers a make-before-break candidate generation of group owner
    /// `assignment.output` next to its running generation (decision `shared/group-make-before-break`).
    pub(super) fn register_group_candidate(
        &mut self,
        assignment: &Assignment,
        ticket: Ticket,
    ) -> Result<()> {
        self.register_group_candidate_with(assignment, ticket, Capability::create_scope)
    }
    fn register_group_candidate_with(
        &mut self,
        assignment: &Assignment,
        ticket: Ticket,
        create: impl FnOnce(&Capability, u64, bool) -> Result<Scope>,
    ) -> Result<()> {
        self.require_group_capability()?;
        let key = assignment.output.as_str();
        ensure!(
            key.starts_with("@shared:"),
            "a make-before-break candidate belongs to a Shared group, not {key}"
        );
        let mut held = self
            .generations
            .values()
            .filter(|generation| generation.output == key);
        let running = held.next().with_context(|| {
            format!("make-before-break candidate of {key} has no running generation")
        })?;
        ensure!(
            held.next().is_none(),
            "{key} already holds two generations: one candidate at a time"
        );
        ensure!(
            running.role == Role::Ordinary
                && running.scope.is_some()
                && running.authorized
                && !running.launch_pending
                && running.partial.is_none()
                && !running.closed,
            "the running generation of {key} is not settled next to a candidate"
        );
        self.register_role(assignment, ticket, Role::Candidate, create)?;
        self.require_held_scope(ticket)
    }
    /// CPU test input only: [`Self::register_group_candidate`] with a
    /// stand-in scope directory instead of a kernel cgroup.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_register_group_candidate(
        &mut self,
        assignment: &Assignment,
        ticket: Ticket,
        parent: &Path,
    ) -> Result<()> {
        self.register_group_candidate_with(assignment, ticket, stand_in_create(parent))
    }
    /// The candidate generation `request` takes its group over when the
    /// old generation starts retiring (`RetiringOld`): the candidate becomes
    /// the ordinary generation under a fresh intent of the key (a new restart
    /// episode), every other generation of the key is superseded.
    pub(super) fn take_over_group(&mut self, request: u64) -> Result<()> {
        let generation = self
            .generations
            .get(&request)
            .with_context(|| format!("generation {request} is not held"))?;
        ensure!(
            generation.role == Role::Candidate,
            "generation {request} is not a make-before-break candidate"
        );
        ensure!(
            !generation.closed,
            "a retiring candidate cannot take its group over"
        );
        let key = generation.output.clone();
        self.change_intent(&key)?;
        self.give_intent(&key, request);
        Ok(())
    }
    /// The generation `request` alone decides about `key` from now on.
    fn give_intent(&mut self, key: &str, request: u64) {
        let intent = self.intents.get(key).copied().unwrap_or(0);
        for generation in self
            .generations
            .values_mut()
            .filter(|generation| generation.output == key)
        {
            if generation.ticket.request == request {
                generation.role = Role::Ordinary;
                generation.intent = intent;
            } else {
                generation.role = Role::Superseded;
            }
        }
    }
    /// The generation of `ticket` was launched under an earlier intent of its
    /// output than the current one.
    pub(super) fn holds_earlier_intent(&self, ticket: Ticket) -> bool {
        self.generations
            .get(&ticket.request)
            .is_some_and(|generation| {
                let current = self.intents.get(&generation.output).copied().unwrap_or(0);
                !generation.closed && generation.intent != current
            })
    }
    /// The running generation of `ticket` serves the current intent of its
    /// output although it was launched under an earlier one. What a process
    /// launched for that intent left behind is not its history.
    pub(super) fn keep_for_current_intent(&mut self, ticket: Ticket) {
        let Some(generation) = self.generations.get(&ticket.request) else {
            return;
        };
        let key = generation.output.clone();
        self.episodes.remove(&key);
        self.give_intent(&key, ticket.request);
    }
    pub(super) fn doubt(&self, request: u64) -> Option<&Doubt> {
        self.generations.get(&request)?.doubt.as_ref()
    }
    pub(super) fn doubts(&self) -> impl Iterator<Item = &Doubt> {
        self.generations
            .values()
            .filter_map(|generation| generation.doubt.as_ref())
    }
    /// The generations whose end is in doubt, with their outputs.
    pub(super) fn doubted(&self) -> impl Iterator<Item = (u64, &str)> {
        self.generations
            .iter()
            .filter(|(_, generation)| generation.doubt.is_some())
            .map(|(request, generation)| (*request, generation.output.as_str()))
    }
    pub(super) fn doubt_slot(&mut self, request: u64) -> Option<&mut Option<Doubt>> {
        self.generations
            .get_mut(&request)
            .map(|generation| &mut generation.doubt)
    }
    /// The output of generation `request` needs `recover` for `doubt`, unless
    /// a command already answered an earlier one about the same process.
    pub(super) fn doubt_own_end(&mut self, request: u64, doubt: Doubt) {
        if let Some(generation) = self.generations.get_mut(&request) {
            Doubt::raise(&mut generation.doubt, doubt);
            let held = generation.doubt.as_mut().expect("just raised");
            if !held.answered_for(&generation.output) {
                held.need(&generation.output);
            }
        }
    }
    pub(super) fn answer_doubts(&mut self, name: &str) {
        for generation in self.generations.values_mut() {
            if let Some(doubt) = &mut generation.doubt {
                doubt.answer(name, generation.output == name);
            }
        }
    }
    /// The outputs among `waiting` whose wait for their own process ran out,
    /// with the reason; `bounded` generations end a wait themselves.
    pub(super) fn expire_waits(
        &mut self,
        waiting: &BTreeSet<String>,
        bounded: &BTreeSet<u64>,
        now: Instant,
    ) -> Vec<(String, String)> {
        self.generations
            .iter_mut()
            .filter(|(request, _)| !bounded.contains(request))
            .filter_map(|(_, generation)| {
                let output = &generation.output;
                let doubt = generation.doubt.as_mut()?;
                doubt
                    .wait_ran_out(output, waiting.contains(output), now)
                    .then(|| {
                        let reason = doubt.problem.message.clone().unwrap_or_default();
                        (output.clone(), reason)
                    })
            })
            .collect()
    }
    /// A held doubt gets a better reason; an answer to it stays.
    pub(super) fn explain_doubt(&mut self, request: u64, problem: &wlr_control::protocol::Problem) {
        if let Some(doubt) = self
            .generations
            .get_mut(&request)
            .and_then(|generation| generation.doubt.as_mut())
        {
            doubt.problem = problem.clone();
        }
    }
    /// The doubt about the process that `name` itself was left with.
    pub(super) fn own_doubt(&self, name: &str) -> Option<&Doubt> {
        self.generations
            .values()
            .filter(|generation| generation.output == name && generation.role == Role::Ordinary)
            .find_map(|generation| generation.doubt.as_ref())
    }
    /// The root of generation `request` is reaped and nothing can prove more:
    /// an accepted command releases it.
    pub(super) fn unprovable(&self, request: u64) -> bool {
        self.generations
            .get(&request)
            .is_some_and(|generation| generation.closed && generation.unprovable())
    }
    /// The generation `request` is still held: its scope, root or audio
    /// may still change.
    pub(super) fn has_generation(&self, request: u64) -> bool {
        self.generations.contains_key(&request)
    }
    /// [`Self::restart_ready`] of one generation of `name`: that generation
    /// is gone and the failure of `name` is durably recorded, although
    /// another generation of `name` (a candidate) may still be held.
    pub(super) fn restart_ready_generation(&self, name: &str, request: u64) -> bool {
        !self.has_generation(request)
            && self.episodes.get(name).is_some_and(|episode| {
                episode.durable && !matches!(episode.phase, RetryPhase::Retiring)
            })
    }
    /// The terminal receipt of a retired candidate or superseded generation
    /// (`clean-scope-retired` or `scope-extinct`); an ordinary generation's
    /// history is its key's episode.
    pub(super) fn generation_history(&self, request: u64) -> Option<&Value> {
        self.receipts
            .iter()
            .find(|(held, _)| *held == request)
            .map(|(_, receipt)| receipt)
    }
    fn remember(&mut self, request: u64, receipt: Value) {
        self.receipts.push_back((request, receipt));
        while self.receipts.len() > MAX_GENERATION_RECEIPTS {
            self.receipts.pop_front();
        }
    }
    pub(super) fn has_output(&self, name: &str) -> bool {
        self.generations
            .values()
            .any(|generation| generation.output == name)
    }
    pub(super) fn restart_ready(&self, name: &str) -> bool {
        self.episodes.get(name).is_some_and(|episode| {
            episode.durable && !matches!(episode.phase, RetryPhase::Retiring)
        }) && !self.has_output(name)
    }
    pub(super) fn replace_ready(&self, name: &str) -> bool {
        self.episodes.get(name).is_some_and(|episode| {
            episode.durable
                && !episode.auto_retry
                && episode
                    .retired_at
                    .is_some_and(|at| Instant::now() >= at + RETRY_DELAY)
        }) && self
            .generations
            .values()
            .filter(|generation| generation.output == name)
            .all(|generation| {
                !generation.closed && generation.authorized && generation.partial.is_none()
            })
    }
    pub(super) fn partial_output(&self, name: &str) -> bool {
        self.generations.values().any(|generation| {
            generation.output == name && (generation.partial.is_some() || generation.launch_pending)
        })
    }
    /// Why the last retired generation of `name` ended. Its receipts stay in
    /// the diagnostics (`owned_recovery.episodes[].history`).
    pub(super) fn last_failure(&self, name: &str) -> Option<String> {
        let receipt = self.episodes.get(name)?.history.last()?;
        receipt["failure"].as_str().map(str::to_owned)
    }
}

impl Server {
    fn recovery_assignments(&self, now: Instant) -> Vec<Assignment> {
        if self.uncertain
            || self.unclean_owner
            || self.quiesce.is_some()
            || self.recovery.capability.is_none()
        {
            return Vec::new();
        }
        // An unrecovered `last_error` holds back automatic restarts only: an
        // output that owes an accepted change its event still launches it.
        let blocked = self.last_error.is_some();
        self.recovery
            .episodes
            .iter()
            .filter(|(name, episode)| {
                episode.ready(
                    now,
                    self.recovery.intents.get(*name).copied().unwrap_or(0),
                    self.enabled.contains(*name),
                ) && !self.recovery.has_output(name)
                    // A group member still holds it (a separate process
                    // next to it failed): no independent restart there.
                    && !self.output_held_by_group(name)
                    && !self.active.contains_key(*name)
                    && !self.candidates.contains_key(*name)
                    && !self.quarantine.iter().any(|worker| worker.output == **name)
                    && !self.audio.contains_key(*name)
                    && (!blocked || self.rejections.owes(name))
            })
            .filter_map(|(name, _)| self.desired.get(name).cloned())
            .collect()
    }
    /// Apply the worker poll's exit outcome before releasing the generation.
    fn retire_independent_worker(&mut self, request: u64) -> Result<()> {
        let shutting_down = self.recovery.shutdown_started();
        if shutting_down {
            for worker in self
                .active
                .values()
                .chain(self.candidates.values())
                .chain(self.quarantine.iter())
                .filter(|worker| worker.ticket.request == request)
            {
                worker.record_shutdown_failure(&mut self.state)?;
            }
        }
        let candidates = &self.candidates;
        let recovery = &self.recovery;
        let active = self
            .active
            .extract_if(.., |name, worker| {
                if worker.ticket.request != request {
                    return false;
                }
                // The candidate owns the handoff even if recovery observes exit first.
                let awaiting_handoff = !shutting_down
                    && worker.stage == Stage::Retiring
                    && worker.exit.is_some_and(|exit| {
                        candidates.get(name).is_some_and(|candidate| {
                            !recovery.closed(candidate.ticket)
                                && match candidate.stage {
                                    Stage::RetiringOld => !candidate.replaces_member,
                                    Stage::AudioHandoff => {
                                        worker.clean == Some(true) && exit.success()
                                    }
                                    _ => false,
                                }
                        })
                    });
                !awaiting_handoff
            })
            .next();
        if let Some((name, worker)) = active {
            // A retiring worker with a candidate is the candidate's
            // handoff to finish, as in the active poll.
            let exited = if shutting_down {
                if let Some(output) = self.state.outputs.get_mut(&name) {
                    output.running = false;
                }
                Ok(())
            } else if worker.exit.is_some()
                && (worker.stage != Stage::Retiring || !self.candidates.contains_key(&name))
            {
                self.active_exited(&name, &worker).map(drop)
            } else if worker.exit.is_some() && worker.exhausted.is_some() {
                let diagnostic =
                    worker.retirement_diagnostic("previous worker failed during retirement");
                let (code, diagnostic) = worker.failure(ProblemCode::ProcessExited, &diagnostic);
                self.store_owed = true;
                self.state
                    .failed(&name, code, &diagnostic)
                    .map(|()| worker.stop_failures.mark_recorded())
            } else {
                Ok(())
            };
            self.quarantine.push(worker);
            exited?;
        }
        let candidate = self
            .candidates
            .extract_if(.., |_, worker| worker.ticket.request == request)
            .next();
        if let Some((name, worker)) = candidate {
            // A root that was never authorized has no cleanup receipt to owe.
            let cleanup_unconfirmed = self.recovery.generations[&request].authorized
                && !shutting_down
                && self.leaves_doubt(&worker);
            let exited = self.candidate_exited(&name, &worker, cleanup_unconfirmed);
            self.quarantine_candidate(worker);
            exited?;
        }
        Ok(())
    }

    /// Finishes the worker outcome for a release without an output scope history write.
    fn release_independent_worker(&mut self, request: u64) -> Result<()> {
        self.retire_independent_worker(request)?;
        if !self.recovery.shutdown_started() {
            for worker in self
                .quarantine
                .iter()
                .filter(|worker| worker.ticket.request == request)
            {
                self.store_owed |= worker.record_clean_quarantine_failure(&mut self.state)?;
            }
        }
        Ok(())
    }

    fn consume_scope_extinction(
        &mut self,
        name: String,
        proofs: Vec<ScopeExtinct>,
        now: Instant,
    ) -> Result<()> {
        let intent = self.recovery.intents.get(&name).copied().unwrap_or(0);
        let requested = self.recovery.queued_apply.remove(&name);
        let episode = self
            .recovery
            .episodes
            .entry(name.clone())
            .or_insert_with(|| Episode::new(intent, requested));
        // A failed durable write leaves original scopes/Child handles and
        // the exact receipts pending. Do not append duplicate history.
        if !episode.pending_proof {
            episode
                .history
                .extend(proofs.iter().map(ScopeExtinct::value));
            while episode.history.len() > 3 {
                episode.history.remove(1);
            }
            // The retry after a destructive failure needs every retired
            // worker's clean receipt, not only its extinct scope.
            let unconfirmed = episode.retry_after_retirement
                && episode.auto_retry
                && proofs.iter().any(|proof| proof.clean != Some(true));
            episode.retired(now);
            episode.pending_proof = true;
            if unconfirmed {
                episode.auto_retry = false;
                episode.phase = RetryPhase::Blocked(RETRY_CLEANUP_UNCONFIRMED.into());
                journal(&format!(
                    "manager output {name}: {RETRY_CLEANUP_UNCONFIRMED}"
                ));
            } else if !episode.auto_retry {
                episode.phase = RetryPhase::Blocked("explicit Start/recover required".into());
            }
        }
        let compositor_lost = proofs
            .iter()
            .any(|proof| self.recovery.generations[&proof.request].compositor_lost);
        // Quarantine retains the reaped handles until the Store records the outcome.
        for proof in &proofs {
            self.retire_independent_worker(proof.request)?;
        }
        if name.starts_with("@shared:") {
            let reason = proofs
                .iter()
                .rev()
                .find_map(|proof| self.recovery.generations[&proof.request].failure.clone());
            self.group_scope_failure(&name, reason.as_deref())?;
        } else {
            // What the process or its stop reported. Without either, the exit
            // recorded above says more than the receipt does.
            let reason = proofs.iter().rev().find_map(|proof| {
                let generation = &self.recovery.generations[&proof.request];
                generation
                    .retirement_observation
                    .as_ref()
                    .filter(|_| clean_exit(proof.clean, proof.exit.as_ref()))
                    .or(generation.failure.as_ref())
                    .cloned()
            });
            let recorded = self
                .state
                .outputs
                .get(&name)
                .and_then(|output| output.last_failure.as_ref());
            // Keeps the failure code of the exit.
            let code = recorded.map_or(
                wlr_control::protocol::ProblemCode::ProcessExited,
                |failure| failure.code.clone(),
            );
            let reason = match (reason, recorded) {
                (Some(reason), _) => Some(reason),
                (None, Some(_)) => None,
                (None, None) => self.recovery.last_failure(&name),
            };
            if let Some(reason) = reason {
                self.state.failed(&name, code, &reason)?;
            }
            if self.recovery.exhausted(&name) && !self.recovery.shutdown_started() {
                self.give_up_restarts(&name, compositor_lost)?;
            }
        }
        // Independent quiesce commits these receipts in the certificate save.
        // Until then the original Store still marks this epoch as active.
        let quiescing_output = self.quiesce.is_some() && !name.starts_with("@shared:");
        if !quiescing_output {
            // Keep the marker while other work is owned. Durability gates retry.
            self.persist(None, self.runtime_active())?;
        }
        let episode = self
            .recovery
            .episodes
            .get_mut(&name)
            .expect("retained episode");
        episode.durable = !quiescing_output;
        episode.pending_proof = false;
        let mut doubted = false;
        for proof in proofs {
            self.record_scope_shutdown(&proof);
            self.recovery
                .generations
                .get_mut(&proof.request)
                .expect("held proof")
                .proof_committed = true;
            // Retain the actual extinction observation even if directory removal
            // needs a later retry; this snapshot is not retirement authority.
            self.observe_group_scope(&proof.output, proof.request, proof.value());
            let generation = self
                .recovery
                .generations
                .get_mut(&proof.request)
                .expect("held scope proof consumed once");
            let removed = generation.scope.as_mut().map_or(Ok(()), Scope::remove);
            self.complete_removal_scope(proof.request, removed)?;
            doubted |= self
                .recovery
                .generations
                .remove(&proof.request)
                .and_then(|generation| generation.doubt)
                .is_some_and(|doubt| !doubt.answered_for(&name));
            self.release_quarantined_worker(proof.request);
        }
        // A command that answered for this process has its own launch.
        if doubted {
            self.store_owed = true;
            self.refuse_blocked_restart(&name)?;
        }
        Ok(())
    }
    /// The restart of independent `name` stopped at its limit. From here the
    /// output waits for the user: the requirement names the limit, not the end
    /// of the last process, and outlives this service. The reason of the last
    /// failure stays beside it.
    fn give_up_restarts(&mut self, name: &str, compositor_lost: bool) -> Result<()> {
        let (failures, window) = self.recovery.episodes.get(name).map_or((0, 0), |episode| {
            (episode.budget.failures, episode.budget.recent.len())
        });
        let what = if compositor_lost {
            "lost its compositor"
        } else {
            "failed"
        };
        let reason = format!(
            "automatic restart stopped: the wallpaper process {what} again ({failures} failures in a row, {window} within an hour); run `manager recover` to start it again"
        );
        journal(&format!("manager output {name}: {reason}"));
        self.require_recover(
            name,
            wlr_control::protocol::ProblemCode::RestartExhausted,
            &reason,
        )
    }
    /// The process whose end was in doubt is gone, and the restart of
    /// independent `name` is blocked: starting the same wallpaper would repeat
    /// the failure. The output now waits for the user, also across a service
    /// restart. An earlier stop of its launches stays as it is, and a launch
    /// already owed is another command's: this process ending lets it start.
    fn refuse_blocked_restart(&mut self, name: &str) -> Result<()> {
        if self.recovery.shutdown_started()
            || !self.recovery.blocked(name)
            || !self.enabled.contains(name)
            || self.owners(name).has_process()
            || self.launch_owed_for(name)
        {
            return Ok(());
        }
        let Some(output) = self.state.outputs.get(name) else {
            return Ok(());
        };
        if output.recovery_required.is_some() {
            return Ok(());
        }
        self.store_owed = true;
        let reason = output
            .last_failure
            .as_ref()
            .and_then(|failure| failure.message.clone())
            .unwrap_or_else(|| UNREPORTED_END.to_owned());
        self.require_recover(
            name,
            wlr_control::protocol::ProblemCode::RestartBlocked,
            &reason,
        )
    }
    /// Independent `name` waits for `recover` for `reason`. The last failure
    /// stays beside the requirement, and an owed change ends here.
    fn require_recover(
        &mut self,
        name: &str,
        code: wlr_control::protocol::ProblemCode,
        reason: &str,
    ) -> Result<()> {
        let last_failure = self
            .state
            .outputs
            .get(name)
            .and_then(|output| output.last_failure.clone());
        self.state.cleanup_refused(name, code, reason)?;
        if let Some(output) = self.state.outputs.get_mut(name)
            && last_failure.is_some()
        {
            output.last_failure = last_failure;
        }
        self.fail_transaction(
            &rejection::Subject::Output(name.to_owned()),
            wlr_control::protocol::RejectedCode::RecoveryRequired,
            reason,
        );
        Ok(())
    }
    /// Retires a proven-extinct candidate or superseded generation
    /// (decision `shared/group-candidate-generation-scope`): its receipt is
    /// history of that generation; the key's episode and the Store are not
    /// touched. Shutdown and quiesce account for failures of their cleanup.
    fn consume_detached_extinction(&mut self, proof: ScopeExtinct) -> Result<()> {
        self.record_scope_shutdown(&proof);
        let receipt = proof.value();
        self.observe_group_scope(&proof.output, proof.request, receipt.clone());
        let generation = self
            .recovery
            .generations
            .get_mut(&proof.request)
            .expect("held detached proof consumed once");
        let removed = generation.scope.as_mut().map_or(Ok(()), Scope::remove);
        self.complete_removal_scope(proof.request, removed)?;
        self.recovery.generations.remove(&proof.request);
        self.release_quarantined_worker(proof.request);
        self.recovery.remember(proof.request, receipt);
        // An Apply accepted while this generation retired waited for it
        // (`defer_apply`); compositor loss brings it here instead of
        // `consume_scope_extinction`. Launch it on the next pass through the
        // ordinary restart path without counting a failure.
        let output = proof.output;
        if !output.starts_with("@shared:")
            && !self.recovery.has_output(&output)
            && self.recovery.queued_apply.remove(&output)
        {
            let intent = self.recovery.intents.get(&output).copied().unwrap_or(0);
            let now = Instant::now();
            let mut episode = Episode::new(intent, true);
            episode.phase = RetryPhase::Backoff(now);
            // A later Start or Apply retargets a closed episode from its
            // retirement time (`retarget_closed`).
            episode.retired_at = Some(now);
            episode.durable = true;
            self.recovery.episodes.insert(output, episode);
        }
        Ok(())
    }

    fn record_scope_shutdown(&mut self, proof: &ScopeExtinct) {
        // ScopeExtinct includes reap, an empty held scope and terminal audio.
        // Shared ExecStop also requires the worker receipt and zero exit.
        if self
            .recovery
            .shutdown
            .is_some_and(|mode| !mode.cleanup_only_for(&proof.output))
            && !clean_exit(proof.clean, proof.exit.as_ref())
        {
            // Hold on to the shutdown outcome after the extinct owner is released.
            self.recovery.shutdown_unclean = true;
        }
    }

    fn complete_removal_scope(&mut self, request: u64, result: Result<()>) -> Result<()> {
        match result {
            Ok(()) => {
                self.complete_removal_worker(request, None);
                Ok(())
            }
            Err(error) => Err(self.fail_removal_scope(request, error)),
        }
    }

    fn fail_removal_scope(&mut self, request: u64, error: anyhow::Error) -> anyhow::Error {
        let reason = format!("cleaning up owned worker scope: {}", bounded(&error));
        self.complete_removal_worker(request, Some(&reason));
        error
    }

    pub(super) fn poll_owned_recovery(&mut self) -> Result<()> {
        self.poll_owned_recovery_at(Instant::now())
    }

    pub(super) fn poll_owned_recovery_at(&mut self, now: Instant) -> Result<()> {
        self.recovery.poll_spares(now);
        self.recovery.poll_parked(now);
        let mut removals = Vec::new();
        for (worker, quarantined) in self
            .active
            .values_mut()
            .chain(self.candidates.values_mut())
            .map(|worker| (worker, false))
            .chain(self.quarantine.iter_mut().map(|worker| (worker, true)))
        {
            if self.recovery.closed(worker.ticket) || worker.superseded() {
                let previous_exhaustion = worker.exhausted;
                // A broken control transport cannot prevent actual child reap
                // or scope retirement. Invalid receipts never become clean ACKs.
                if let Err(error) = apply_worker_events(worker, |worker, event| {
                    let previous_error = worker.error.take();
                    let applied = record_retirement(worker, event);
                    if let Some(error) = previous_error {
                        worker.error = Some(error);
                    }
                    applied
                }) {
                    worker.record_observation_error(&error, ObservationContext::Retirement);
                }
                let was_exited = worker.exit.is_some();
                match worker.owned.try_wait() {
                    Ok(exit) => worker.exit = exit,
                    Err(error) => {
                        worker.record_observation_error(&error, ObservationContext::Retirement);
                    }
                }
                if !was_exited && worker.exit.is_some() {
                    worker.trace_handoff("owned-exit");
                }
                if quarantined && previous_exhaustion.is_none() && worker.exhausted.is_some() {
                    self.store_owed |=
                        worker.record_quarantined_exhaustion(&mut self.state, &mut self.recovery);
                }
            }
            // This pass runs even when a group or audio poll returns early.
            if worker.superseded() {
                let kill = self.recovery.bound_root_stop(worker, now);
                worker.settle_root_kill(kill);
            }
            if let Some(outcome) = worker.removal_outcome(&self.recovery) {
                removals.push((worker.ticket.request, outcome));
            }
            self.recovery.note(worker);
        }
        for (request, outcome) in removals {
            self.complete_removal_worker(request, outcome.as_ref().err().map(String::as_str));
        }
        for group in self
            .groups
            .values_mut()
            .chain(self.group_candidates.values_mut())
        {
            // Also when the group poll returned early. Its exit and receipts
            // are left to the group poll, the stream's only reader.
            self.recovery.bound_root_stop(&mut group.worker, now);
            self.recovery.note(&group.worker);
        }
        // The proofs go first: a long pass can find both a process gone and the
        // wait for it overdue. A failed proof still leaves the waits bounded.
        let mut settled = self.retire_proven_generations(now);
        if !self.recovery.shutdown_started() {
            settled = crate::web::finish(settled, self.expire_superseded_candidates(now));
            self.expire_doubt_waits(now);
            settled = crate::web::finish(settled, self.expire_group_successor_waits(now));
        }
        settled?;
        self.observe_restarted_owners(now);
        // Every retry due at `now` is taken below or blocked by a state that
        // changes only on a request or an observed transition.
        self.recovery.observed_at = Some(now);
        if self.uncertain
            || self.unclean_owner
            || self.quiesce.is_some()
            || self.recovery.shutdown_started()
        {
            return Ok(());
        }
        // Capability loss strands a deferred apply or retry in backoff.
        // A candidate, a running Shared generation or an owed launch can
        // still settle the transaction through its own path.
        if self.recovery.capability.is_none() {
            let stranded: Vec<String> = self
                .recovery
                .queued_apply
                .iter()
                .chain(self.recovery.episodes.keys().filter(|name| {
                    !self.recovery.queued_apply.contains(*name)
                        && self.recovery.awaiting_retry(name)
                }))
                .filter(|name| {
                    self.rejections.owes(name)
                        && !self.candidates.contains_key(*name)
                        && !self.desired_group_of(name).is_some_and(|id| {
                            self.group_candidates.contains_key(&id)
                                || self.groups.get(&id).is_some_and(|group| {
                                    !group_runtime::transitions::group_retiring(group)
                                })
                        })
                        && !self.launch_owed_for(name)
                })
                .cloned()
                .collect();
            self.fail_outputs(
                &stranded,
                wlr_control::protocol::RejectedCode::ActivationFailed,
                "the delegated process capability is gone: the waiting launch cannot run",
            );
        }
        // An unrecovered `last_error` stops the automatic restarts, not the
        // launches of accepted changes (`restart_automatically`).
        self.restart_automatically(now)?;
        // Launches owed after accepted changes (decision `groups/running-change-internal-action`). An unrecovered
        // `last_error` stops only the automatic restarts above: the debt was
        // accepted by a user command, and `launch_owed` starts it only once
        // the previous owners are gone (decision `groups/stop-self-removed-root-not-failure`).
        self.launch_owed(false)
    }

    /// Retires every closed generation whose end is proven at `now`.
    fn retire_proven_generations(&mut self, now: Instant) -> Result<()> {
        let mut ready_to_release = Vec::new();
        let shutdown = self.recovery.shutdown;
        let force_allowed = shutdown.is_none() || self.recovery.shutdown_escalated;
        for (&request, generation) in &mut self.recovery.generations {
            if !generation.closed {
                continue;
            }
            if let Some(root) = &mut generation.partial
                && let Some(exit) = root.retire(force_allowed)?
            {
                generation.root_reaped = true;
                generation.exit = Some(WorkerExit::observed(exit).value());
                generation.partial = None;
            }
            let cleanup_only =
                shutdown.is_some_and(|mode| mode.cleanup_only_for(&generation.output));
            let clean_exit = generation.clean_exit();
            if let Some(scope) = &mut generation.scope {
                // After its worker root is reaped a browser scope has no root
                // left to retire gracefully: its remaining members are killed
                // at the generation's own deadline, also during shutdown.
                let force = if scope.holds_root {
                    force_allowed
                } else {
                    generation.root_reaped
                };
                let ready: Result<bool> =
                    'ready: {
                        if force && generation.force_at.is_some_and(|at| now >= at) {
                            match scope.empty() {
                                Ok(true) => {}
                                Ok(false) => {
                                    // Retry an interface error no faster than once per second.
                                    generation.force_at = Some(now + RETRY_DELAY);
                                    if let Err(error) = scope.kill() {
                                        break 'ready Err(error);
                                    }
                                }
                                Err(error) => break 'ready Err(error),
                            }
                        }
                        if generation.proof_committed {
                            break 'ready Ok(true);
                        }
                        if !(generation.root_reaped && generation.audio.terminal() && clean_exit) {
                            break 'ready Ok(false);
                        }
                        match scope.settle_empty() {
                            Ok(true) => {}
                            Ok(false) => break 'ready Ok(false),
                            Err(error) => break 'ready Err(error),
                        }
                        // Only an ordinary generation writes its key's episode.
                        Ok(generation.role != Role::Ordinary
                            || (!self.recovery.episodes.get(&generation.output).is_some_and(
                                |episode| matches!(episode.phase, RetryPhase::Retiring),
                            ) && !self.recovery.queued_apply.contains(&generation.output)))
                    };
                match ready {
                    Ok(true) => ready_to_release.push((request, false)),
                    Ok(false) => {}
                    Err(error) => return Err(self.fail_removal_scope(request, error)),
                }
            } else if generation.root_reaped && generation.audio.terminal() {
                // Its receipt was the only proof. A shutdown accounts for the
                // missing one itself.
                let unprovable = shutdown.is_none() && generation.unprovable();
                if unprovable || generation.unconfirmed_web() {
                    if unprovable {
                        let doubt = generation.doubt.get_or_insert_with(|| {
                            self.store_owed = true;
                            Doubt::new(
                                ProblemCode::CleanupUnconfirmed,
                                &format!(
                                    "the wallpaper process ended without confirming its cleanup: {}",
                                    generation.failure.as_deref().unwrap_or(UNREPORTED_END)
                                ),
                            )
                            .needed_by(&generation.output)
                        });
                        // Only the user's answer lets it go unproven. An output
                        // without a wallpaper has nobody left to ask.
                        if doubt.stands_for(&generation.output)
                            && self.desired.contains_key(&generation.output)
                        {
                            continue;
                        }
                    }
                    if generation.force_at.is_none_or(|at| now < at) {
                        continue;
                    }
                    self.recovery.unconfirmed_release = true;
                    ready_to_release.push((request, true));
                    continue;
                }
                if generation.authorized && generation.clean != Some(true) && !cleanup_only {
                    continue;
                }
                // Removing an unfenced generation also drops the worker.
                // Preserve its cleanup outcome as for a scope extinction proof.
                if generation.authorized
                    && shutdown.is_some()
                    && if cleanup_only {
                        generation.clean != Some(true)
                    } else {
                        !generation.clean_exit()
                    }
                {
                    self.recovery.shutdown_unclean = true;
                }
                ready_to_release.push((request, false));
            }
        }
        for (request, unproven) in ready_to_release {
            let scope_receipt = if let Some(generation) =
                self.recovery.generations.get_mut(&request)
                && let Some(scope) = &mut generation.scope
            {
                let receipt = if generation.proof_committed {
                    ScopeExtinct {
                        request,
                        output: generation.output.clone(),
                        identity: scope.identity(),
                        clean: generation.clean,
                        root_created: generation.root_created,
                        exit: generation.exit.clone(),
                        failure: receipt_failure(generation.failure.as_deref()),
                    }
                    .value()
                } else {
                    json!({"kind":"clean-scope-retired","request":request,"output":generation.output,
                        "scope":scope.identity(),"clean_receipt":generation.clean,"root_exit":generation.exit})
                };
                let removed = scope.remove();
                let observation = (
                    generation.output.clone(),
                    receipt,
                    generation.role != Role::Ordinary,
                );
                self.complete_removal_scope(request, removed)?;
                Some(observation)
            } else {
                self.complete_removal_worker(request, None);
                None
            };
            if let Some((output, receipt, detached)) = scope_receipt {
                if detached {
                    self.recovery.remember(request, receipt.clone());
                }
                self.observe_group_scope(&output, request, receipt);
            }
            let exited = self.release_independent_worker(request);
            let released = self.recovery.generations.remove(&request);
            self.release_quarantined_worker(request);
            exited?;
            if let Some(generation) = released {
                if unproven {
                    journal(&format!(
                        "manager output {} (request={request}): released without proof that all its processes ended",
                        generation.output
                    ));
                } else if generation.role == Role::Ordinary
                    && generation
                        .doubt
                        .is_some_and(|doubt| !doubt.answered_for(&generation.output))
                {
                    self.store_owed = true;
                    self.refuse_blocked_restart(&generation.output)?;
                }
            }
        }
        // A browser scope is proven empty only by its removal (decision
        // `web/browser-scope-in-generation`); try it once every other
        // barrier holds, before the proofs below read it.
        let mut settle_failure = None;
        for (&request, generation) in &mut self.recovery.generations {
            if !(generation.closed
                && !generation.launch_pending
                && generation.root_reaped
                && generation.audio.terminal())
            {
                continue;
            }
            if let Some(scope) = generation.scope.as_mut().filter(|scope| !scope.holds_root)
                && let Err(error) = scope.settle_empty()
            {
                settle_failure = Some((request, error));
                break;
            }
        }
        if let Some((request, error)) = settle_failure {
            return Err(self.fail_removal_scope(request, error));
        }
        // A generation that lost its compositor is a failure only of an owner
        // that restarts; one already stopped or superseded just retires.
        let restarting: BTreeSet<String> = self
            .recovery
            .episodes
            .iter()
            .filter(|(_, episode)| episode.retry_pending())
            .map(|(name, _)| name.clone())
            .collect();
        let has_restart_episode = |generation: &Generation| {
            generation.role == Role::Ordinary
                && (shutdown.is_some()
                    || !generation.compositor_lost
                    || restarting.contains(&generation.output))
        };
        let names: BTreeSet<_> = self
            .recovery
            .generations
            .values()
            .filter(|generation| {
                generation.closed && generation.scope.is_some() && has_restart_episode(generation)
            })
            .map(|generation| generation.output.clone())
            .collect();
        for name in names {
            // Retire only these closed generation domains. Healthy owners are
            // untouched; any remaining owner (including unfenced Web) blocks retry.
            let entries: Vec<_> = self
                .recovery
                .generations
                .values()
                .filter(|generation| {
                    generation.output == name
                        && generation.closed
                        && generation.scope.is_some()
                        && has_restart_episode(generation)
                })
                .collect();
            let mut proofs = Vec::new();
            for generation in &entries {
                match generation.extinct() {
                    Ok(Some(proof)) => proofs.push(proof),
                    Ok(None) => break,
                    Err(error) => {
                        let request = generation.ticket.request;
                        return Err(self.fail_removal_scope(request, error));
                    }
                }
            }
            if proofs.is_empty() || proofs.len() != entries.len() {
                continue;
            }
            self.consume_scope_extinction(name, proofs, now)?;
        }
        // The others need the same ownership proof, but leave no failure.
        let mut detached = Vec::new();
        for generation in self.recovery.generations.values().filter(|generation| {
            generation.closed && generation.scope.is_some() && !has_restart_episode(generation)
        }) {
            match generation.extinct() {
                Ok(Some(proof)) => detached.push((proof, generation.compositor_lost)),
                Ok(None) => {}
                Err(error) => {
                    let request = generation.ticket.request;
                    return Err(self.fail_removal_scope(request, error));
                }
            }
        }
        for (proof, compositor_lost) in detached {
            let superseded_worker = self
                .candidates
                .get(&proof.output)
                .into_iter()
                .chain(&self.quarantine)
                .any(|worker| worker.superseded() && worker.ticket.request == proof.request);
            if compositor_lost || superseded_worker {
                // This pass can observe an exit or a late stop error first.
                // Record the worker outcome before releasing its last handle.
                self.release_independent_worker(proof.request)?;
            }
            self.consume_detached_extinction(proof)?;
        }
        Ok(())
    }
    /// Automatic restarts of failed independent outputs and Shared groups.
    /// Also the launch of an accepted change that waited for the previous
    /// owner's retirement (a deferred `apply`, a change accepted during the
    /// backoff): that one is a debt to the user, so an unrecovered
    /// `last_error` does not hold it back, and a launch that fails ends its
    /// change `failed`.
    ///
    /// Without a display none runs (decision
    /// `manager/compositor-loss-is-a-restart`).
    pub(super) fn restart_automatically(&mut self, now: Instant) -> Result<()> {
        if self.launches_wait_for_display() {
            return Ok(());
        }
        let ready = self.recovery_assignments(now);
        for assignment in ready {
            let name = assignment.output.clone();
            if !self
                .recovery
                .consume_retry(&name, now, self.enabled.contains(&name))
            {
                continue;
            }
            if let Err(error) = self.restart_output(&assignment, now) {
                // Its change, if one was accepted, ends here: the error is
                // the manager's (decision `protocol/transaction-terminal-event`).
                self.fail_transaction(
                    &rejection::Subject::Output(name),
                    wlr_control::protocol::RejectedCode::ActivationFailed,
                    &bounded(&error),
                );
                return Err(error);
            }
        }
        if self.last_error.is_some() {
            return Ok(());
        }
        self.restart_groups(now)
    }

    /// One automatic restart (or deferred launch) of independent `assignment`.
    fn restart_output(&mut self, assignment: &Assignment, now: Instant) -> Result<()> {
        let name = assignment.output.clone();
        self.state.recovered(&name)?;
        let ticket = self.state.begin(assignment.clone(), now)?;
        if self.recovery.retry_after_retirement_armed(&name) {
            journal(&format!(
                "manager output {name}: automatic retry after destructive retirement started (request={})",
                ticket.request
            ));
        }
        if let Some(reason) = self.recovery.last_failure(&name) {
            self.state.failed(
                &name,
                wlr_control::protocol::ProblemCode::ProcessExited,
                &reason,
            )?;
        }
        // Existing spawn registration/admission is reused. Content or
        // admission failures are deterministic for this input: do not loop.
        if let Err(error) = self.spawn_output_candidate(assignment, ticket) {
            let reason = bounded(&error);
            self.fail_transaction(
                &rejection::Subject::Output(name.clone()),
                wlr_control::protocol::RejectedCode::ActivationFailed,
                &reason,
            );
            self.state.cancel(&name);
            self.recovery.block(&name, &reason);
            self.state.cleanup_refused(
                &name,
                wlr_control::protocol::ProblemCode::RestartBlocked,
                &reason,
            )?;
            self.persist(None, self.runtime_active())?;
        }
        Ok(())
    }
    /// CPU test input only: the held generation `request` of `name` is
    /// extinct. Its stand-in scope is dropped first, so no directory of the
    /// test tree is removed; the production consumer runs unchanged.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_extinguish(&mut self, name: &str, request: u64, now: Instant) -> Result<()> {
        let generation = self
            .recovery
            .generations
            .get_mut(&request)
            .context("no held test generation")?;
        let identity = generation
            .scope
            .take()
            .map_or(Value::Null, |scope| scope.identity());
        generation.root_reaped = true;
        let proof = ScopeExtinct {
            request,
            output: name.to_owned(),
            identity,
            clean: generation.clean,
            root_created: true,
            exit: generation.exit.clone(),
            failure: receipt_failure(generation.failure.as_deref()),
        };
        self.consume_scope_extinction(name.to_owned(), vec![proof], now)
    }
    /// Feeds every restarted owner's run state to its episode, so a stable
    /// run resets the failures in a row (decision `groups/unified-restart-backoff-policy`).
    fn observe_restarted_owners(&mut self, now: Instant) {
        let names: Vec<_> = self
            .recovery
            .episodes
            .iter()
            .filter(|(_, episode)| matches!(episode.phase, RetryPhase::Monitoring))
            .map(|(name, _)| name.clone())
            .collect();
        for name in names {
            let running = self.restarted_owner_running(&name);
            if let Some(episode) = self.recovery.episodes.get_mut(&name) {
                episode.observe_running(running, now);
            }
        }
    }
    /// The owner restarted for episode `name` (an output, or `@shared:ID`)
    /// runs.
    fn restarted_owner_running(&self, name: &str) -> bool {
        if name.starts_with("@shared:") {
            self.group_running(name)
        } else {
            self.active
                .get(name)
                .is_some_and(|worker| worker.stage == Stage::Active)
        }
    }
    /// The user still wants `name` running: the output is enabled, or for
    /// `@shared:ID` some member of that configured group is.
    fn restart_wanted(&self, name: &str) -> bool {
        match name.strip_prefix("@shared:") {
            Some(id) => self.shared_desired.as_ref().is_some_and(|shared| {
                shared.specifications().iter().any(|specification| {
                    specification.id == id
                        && specification
                            .members
                            .iter()
                            .any(|member| self.enabled.contains(&member.output))
                })
            }),
            None => self.enabled.contains(name),
        }
    }
    /// When bounded automatic restart needs a loop pass although no fd is
    /// ready (decision `manager/restart-deadlines-in-loop`): the end of a retry backoff, the end of the stable
    /// run that resets the failures in a row, or the poll tick while a fact is
    /// observed only by polling. `None`: nothing here changes with time alone.
    ///
    /// A deadline already passed at the last observation (`observed_at`) was
    /// taken or is blocked by a state that only a request or an observed
    /// transition clears; those wake the loop themselves.
    pub(super) fn restart_deadline(&self, now: Instant) -> Option<Instant> {
        let tick = now + super::event_loop::POLL_TICK;
        let observed = self.recovery.observed_at;
        let pending = |at: Instant| observed.is_none_or(|observed| at > observed);
        let mut due: Option<Instant> = None;
        for (name, episode) in &self.recovery.episodes {
            let at = match episode.phase {
                // A failure not yet durably recorded: the write is retried
                // on the poll tick (as before the event loop).
                RetryPhase::Backoff(_) if !episode.durable => return Some(tick),
                RetryPhase::Backoff(at) => {
                    let intent = self.recovery.intents.get(name).copied().unwrap_or(0);
                    if !episode.auto_retry
                        || episode.intent != intent
                        || !pending(at)
                        || !self.restart_wanted(name)
                    {
                        continue;
                    }
                    at
                }
                RetryPhase::Monitoring if episode.budget.failures > 0 => {
                    if !self.restarted_owner_running(name) {
                        continue;
                    }
                    match episode.budget.running_since {
                        // Running, but its start is not recorded yet.
                        None => return Some(tick),
                        Some(since) if pending(since + STABLE_RUN) => since + STABLE_RUN,
                        Some(_) => continue,
                    }
                }
                _ => continue,
            };
            due = Some(due.map_or(at, |due| due.min(at)));
        }
        due
    }
}
impl Recovery {
    pub(super) fn bind_audio(&mut self, output: &str, request: u64, actor: u64) {
        if let Some(generation) = self
            .generations
            .get_mut(&request)
            .filter(|generation| generation.output == output)
        {
            generation.audio = AudioOwnership::Registered(actor);
        }
    }
    pub(super) fn submit_audio(&mut self, output: &str, request: u64, actor: u64) {
        if let Some(generation) = self.generations.get_mut(&request).filter(|generation| {
            generation.output == output && generation.audio == AudioOwnership::Registered(actor)
        }) {
            generation.audio = AudioOwnership::Submitted(actor);
        }
    }
    pub(super) fn transfer_audio(
        &mut self,
        (from, source): (&str, u64),
        (to, successor): (&str, u64),
        actor: u64,
    ) -> Result<()> {
        ensure!(
            self.generations.get(&successor).is_some_and(|generation| {
                generation.output == to && !generation.closed && generation.audio.terminal()
            }),
            "audio handover requires the successor's retained silent generation"
        );
        ensure!(
            self.audio_terminal(from, source, actor),
            "audio handover requires the leaving generation's submitted actor"
        );
        // The successor's old worker owns this obligation until cut or actor
        // join, even though it has no audio endpoint of its own.
        self.bind_audio(to, successor, actor);
        self.submit_audio(to, successor, actor);
        Ok(())
    }
    pub(super) fn audio_terminal(&mut self, output: &str, request: u64, actor: u64) -> bool {
        if let Some(generation) = self.generations.get_mut(&request).filter(|generation| {
            generation.output == output
                && matches!(generation.audio,AudioOwnership::Submitted(id) if id==actor)
        }) {
            generation.audio = AudioOwnership::Retired(actor);
            true
        } else {
            false
        }
    }
    pub(super) fn actor_terminal(&mut self, output: &str, actor: u64) {
        for generation in self.generations.values_mut().filter(|generation|generation.output==output && matches!(generation.audio,AudioOwnership::Submitted(id)|AudioOwnership::Registered(id) if id==actor)){generation.audio=AudioOwnership::Retired(actor);}
    }
    pub(super) fn abort_unsubmitted_audio(&mut self, request: u64) {
        if let Some(generation) = self.generations.get_mut(&request)
            && let AudioOwnership::Registered(actor) = generation.audio
        {
            generation.audio = AudioOwnership::Retired(actor);
        }
    }
    pub(super) fn failed_actor_spawn(&mut self, output: &str, request: u64, actor: u64) {
        let _ = self.audio_terminal(output, request, actor);
    }
    pub(super) fn block(&mut self, name: &str, reason: &str) {
        if let Some(episode) = self.episodes.get_mut(name) {
            episode.auto_retry = false;
            episode.phase = RetryPhase::Blocked(bounded_reason(reason));
        }
    }
    /// Ends a deferred launch along with its presentation debt.
    pub(super) fn block_waiting_apply(&mut self, name: &str, reason: &str) {
        self.queued_apply.remove(name);
        self.block(name, reason);
    }
    /// [`Self::block`] for a Shared group root that failed before its first
    /// frame. A launch (`launch_group`) starts a fresh episode, so such a
    /// failure usually has none to block; without one the group retired
    /// cleanly and status showed a stopped group with no error while the
    /// user still wanted it (live incident 2026-11-20, decision `groups/recover-while-tearing-down-deferred`). The
    /// episode is created blocked: status shows the fault and `recover`.
    pub(super) fn block_group(&mut self, name: &str, reason: &str) {
        let intent = self.intents.get(name).copied().unwrap_or(0);
        self.episodes
            .entry(name.to_owned())
            .or_insert_with(|| Episode::new(intent, false));
        self.block(name, reason);
    }
    pub(super) fn can_defer(&self, name: &str) -> bool {
        let owners: Vec<_> = self
            .generations
            .values()
            .filter(|generation| generation.output == name)
            .collect();
        !owners.is_empty()
            && owners
                .iter()
                .all(|generation| generation.scope.is_some() && generation.closed)
    }
    /// An accepted `apply` of `name` waits for the previous generation's
    /// retirement (`defer_apply`).
    pub(super) fn apply_queued(&self, name: &str) -> bool {
        self.queued_apply.contains(name)
    }
    pub(super) fn defer_apply(&mut self, name: &str) {
        self.queued_apply.insert(name.to_owned());
        for generation in self
            .generations
            .values_mut()
            .filter(|generation| generation.output == name)
        {
            generation.close(None, Instant::now());
        }
    }
    #[cfg(test)]
    pub(super) fn cleanup_test_partials(&mut self) {
        for generation in self.generations.values_mut() {
            if let Some(root) = &mut generation.partial {
                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    if root.retire(true).ok().flatten().is_some() {
                        break;
                    }
                    if Instant::now() >= deadline {
                        match &mut *root {
                            PartialRoot::Pinned(root) => root.force_stop_for_test(),
                            PartialRoot::Unpinned(child) => {
                                let _ = child.kill();
                            }
                        }
                        let _ = root.retire(true);
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }
    /// CPU test input only: a synthetic delegated capability. Every kernel
    /// operation on it fails, so it never admits a real generation.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_capability(&mut self, root: &Path) {
        self.set_capability(Ok(Capability {
            delegation: cgroup::ServiceDelegation::fixture(
                File::open(root).expect("test capability root"),
                File::open(root).expect("test capability manager"),
            ),
            epoch: "CPU test capability".into(),
        }));
    }
    /// CPU test input only: a launched, authorized generation of `output`
    /// under its current intent, holding a stand-in scope (not kernel proof).
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_hold_generation(&mut self, output: &str, ticket: Ticket, root: &Path) {
        self.test_hold_worker(output, ticket, Some(stand_in_scope(root)), false);
    }
    /// CPU test input only: [`Self::test_hold_generation`] with a removable
    /// stand-in scope `parent/worker-<request>`: its retirement is proven and
    /// removed like a kernel scope's once the test empties it.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_hold_removable_generation(
        &mut self,
        output: &str,
        ticket: Ticket,
        parent: &Path,
    ) {
        let scope = stand_in_child_scope(parent, &scope_name(ticket.request, true), true);
        self.test_hold_worker(output, ticket, Some(scope), false);
    }
    /// CPU test input only: the launched root generation of a group of
    /// `owner`, holding a removable stand-in scope of its kind as a
    /// registration would ([`Self::register_role`]): the root's scope
    /// `parent/worker-<request>` of a Scene/Video group, the browser scope
    /// `parent/web-<request>` of a Web group.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_hold_removable_group_root(
        &mut self,
        owner: &Assignment,
        ticket: Ticket,
        parent: &Path,
    ) -> Result<()> {
        let web = crate::project_selection::resolve(&owner.project, &owner.dependencies)?
            .project()
            .kind()
            == wlr_content::ProjectKind::Web;
        let scope = stand_in_child_scope(parent, &scope_name(ticket.request, !web), !web);
        self.test_hold_worker(&owner.output, ticket, Some(scope), web);
        Ok(())
    }
    /// CPU test input only: a launched Web generation of `output` holding a
    /// removable stand-in browser scope `parent/web-<request>`. Its root
    /// lies outside that scope, as a Web launch's does.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_hold_browser_generation(
        &mut self,
        output: &str,
        ticket: Ticket,
        parent: &Path,
    ) {
        let scope = stand_in_child_scope(parent, &scope_name(ticket.request, false), false);
        self.test_hold_worker(output, ticket, Some(scope), true);
    }
    /// CPU test input only: a generation of `assignment` registered like
    /// [`Self::register`] and launched. With the capability its scope is a
    /// stand-in directory `parent/<worker|web>-<request>` of its kind.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_launch_generation(
        &mut self,
        assignment: &Assignment,
        ticket: Ticket,
        parent: &Path,
    ) -> Result<()> {
        self.register_role(assignment, ticket, Role::Ordinary, stand_in_create(parent))?;
        self.test_launched(ticket);
        Ok(())
    }
    /// Records a launched CPU worker whose child must be reaped without a scope.
    #[cfg(test)]
    pub(super) fn test_hold_unfenced_generation(&mut self, output: &str, ticket: Ticket) {
        self.test_hold_worker(output, ticket, None, false);
    }
    /// CPU test input only: a make-before-break candidate registered and
    /// launched next to the running generation of `assignment.output`.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_launch_group_candidate(
        &mut self,
        assignment: &Assignment,
        ticket: Ticket,
        parent: &Path,
    ) -> Result<()> {
        self.test_register_group_candidate(assignment, ticket, parent)?;
        self.test_launched(ticket);
        Ok(())
    }
    /// The registered generation `ticket` spawned its root and finished launch.
    #[cfg(all(test, target_os = "linux"))]
    fn test_launched(&mut self, ticket: Ticket) {
        self.generations
            .get_mut(&ticket.request)
            .expect("registered generation")
            .root_created = true;
        self.launch_finished(ticket);
    }
    /// CPU test input only: generation `request` is no longer held.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_forget_generation(&mut self, request: u64) {
        self.generations.remove(&request);
    }
    #[cfg(test)]
    fn test_hold_worker(&mut self, output: &str, ticket: Ticket, scope: Option<Scope>, web: bool) {
        let intent = self.intents.get(output).copied().unwrap_or(0);
        self.generations.insert(
            ticket.request,
            Generation {
                output: output.to_owned(),
                ticket,
                intent,
                role: Role::Ordinary,
                web,
                scope,
                partial: None,
                launch_pending: false,
                authorized: true,
                root_created: true,
                root_reaped: false,
                closed: false,
                proof_committed: false,
                audio: AudioOwnership::None,
                clean: None,
                exit: None,
                failure: None,
                retirement_observation: None,
                compositor_lost: false,
                force_at: None,
                doubt: None,
            },
        );
    }
    /// CPU test input only: one more failure of `name` under its current
    /// intent, durably recorded.
    #[cfg(test)]
    pub(super) fn test_retired(&mut self, name: &str, now: Instant) {
        let intent = self.intents.get(name).copied().unwrap_or(0);
        let episode = self
            .episodes
            .entry(name.to_owned())
            .or_insert_with(|| Episode::new(intent, true));
        episode.retired(now);
        episode.durable = true;
    }
    /// CPU test input only: the restarted owner of `name` runs since `since`
    /// with failures in a row still counted.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_running_since(&mut self, name: &str, since: Instant) {
        let episode = self.episodes.get_mut(name).expect("test episode");
        episode.phase = RetryPhase::Monitoring;
        episode.budget.failures = episode.budget.failures.max(1);
        episode.budget.running_since = Some(since);
    }
    pub(super) fn shutdown_unclean(&self) -> bool {
        self.shutdown_unclean
            || self.shutdown_escalated
            || self.unconfirmed_release
            || self
                .generations
                .values()
                .any(|generation| generation.doubt.is_some() && generation.unprovable())
    }
    pub(super) fn shutdown_started(&self) -> bool {
        self.shutdown.is_some()
    }
    pub(super) fn signal_shutdown(&self) -> bool {
        matches!(self.shutdown, Some(Shutdown::Signal))
    }
    pub(super) fn mark_shutdown_unclean(&mut self) {
        self.shutdown_unclean = true;
    }
    /// Shutdown escalation: SIGKILL partial roots and make every held scope
    /// due for `cgroup.kill` on the next poll. Generations stay held until the
    /// ordinary extinction path observes them; nothing becomes clean here.
    pub(super) fn force_extinction(&mut self) -> Result<()> {
        self.shutdown_escalated = true;
        let now = Instant::now();
        self.spares.close("manager shutdown escalated to SIGKILL");
        self.evict_parked(EvictReason::Stop);
        let mut result = crate::web::finish(self.force_spares(), self.force_parked());
        for generation in self.generations.values_mut() {
            generation.close(Some("manager shutdown escalated to SIGKILL"), now);
            generation.force_at = Some(now);
            if let Some(root) = &mut generation.partial {
                result = crate::web::finish(result, root.force_kill());
            }
        }
        result
    }
    /// No held generation can still change: every created root is reaped,
    /// every partial root retired and every held scope empty. Remaining
    /// generations then have no outcome left to wait for.
    pub(super) fn processes_extinct(&self) -> Result<bool> {
        if self.spares.retiring() || self.parked.retiring() {
            return Ok(false);
        }
        for generation in self.generations.values() {
            if generation.partial.is_some()
                || generation.launch_pending
                || (generation.root_created && !generation.root_reaped)
                // Let the shutdown poll release unconfirmed Web generations
                // and account for their outcome before the early exit.
                || generation.unconfirmed_web()
            {
                return Ok(false);
            }
            if let Some(scope) = &generation.scope
                && !scope.empty()?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
    pub(super) fn stop_all(&mut self, mode: Shutdown) {
        if self.shutdown_started() {
            return;
        }
        self.shutdown = Some(mode);
        // The processes that show nothing go first.
        self.spares.close("manager shutdown");
        self.evict_parked(match mode {
            Shutdown::Signal => EvictReason::Stop,
            Shutdown::Quiesce => EvictReason::Quiesce,
        });
        self.queued_apply.clear();
        for episode in self.episodes.values_mut() {
            episode.auto_retry = false;
        }
        let now = Instant::now();
        for generation in self.generations.values_mut() {
            if mode.cleanup_only_for(&generation.output) {
                generation.begin_retirement(now);
            } else {
                generation.close(None, now);
            }
        }
    }
}

/// CPU test input only: a held scope standing in for a kernel cgroup at
/// `root` (not kernel proof). Its emptiness is what `root/cgroup.events`
/// says; without that file every kernel read fails.
#[cfg(all(test, target_os = "linux"))]
fn stand_in_scope(root: &Path) -> Scope {
    let parent = root.parent().expect("test scope root has a parent");
    let name = root
        .file_name()
        .and_then(|name| name.to_str())
        .expect("test scope root name");
    Scope {
        group: cgroup::Group::fixture(File::open(parent).expect("test scope parent"), name)
            .expect("test scope directory"),
        epoch: "CPU test generation".into(),
        holds_root: true,
    }
}

/// CPU test input only: a held scope standing in for the kernel cgroup
/// `parent/name`, created empty (`populated 0`) with a writable
/// `cgroup.kill`. Its emptiness is what the test writes to
/// `cgroup.events`; it is removed like a kernel scope (not kernel proof),
/// together with the interface files it wrote itself.
#[cfg(all(test, target_os = "linux"))]
fn stand_in_child_scope(parent: &Path, name: &str, holds_root: bool) -> Scope {
    let path = parent.join(name);
    fs::create_dir(&path).expect("test scope directory");
    fs::write(path.join("cgroup.events"), b"populated 0\n").expect("test scope events");
    fs::write(path.join("cgroup.kill"), b"").expect("test scope kill");
    Scope {
        group: cgroup::Group::fixture(File::open(parent).expect("test scope parent"), name)
            .expect("test scope directory"),
        epoch: "CPU test removable scope".into(),
        holds_root,
    }
}

/// CPU test input only: the `create` of a registration
/// ([`Capability::create_scope`]) making the stand-in scope
/// `parent/<worker|web>-<request>` instead of a kernel cgroup.
#[cfg(all(test, target_os = "linux"))]
fn stand_in_create(parent: &Path) -> impl FnOnce(&Capability, u64, bool) -> Result<Scope> + '_ {
    move |_, request, holds_root| {
        Ok(stand_in_child_scope(
            parent,
            &scope_name(request, holds_root),
            holds_root,
        ))
    }
}

#[cfg(test)]
#[path = "../tests/manager/owned_scope.rs"]
mod tests;
