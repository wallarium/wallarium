//! Per-output transaction state; backend readiness is supplied by the owning worker.

use std::{
    collections::BTreeMap,
    net::Shutdown,
    os::fd::{BorrowedFd, OwnedFd},
    os::unix::net::UnixStream,
    path::PathBuf,
    process::{Child, ExitStatus},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    task::Wake,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};

use crate::{
    config::{Assignment, Config},
    media::{Received, ThumbnailImage, Update},
    wake::Waker,
};
use serde_json::{Value, json};
use wlr_control::protocol::{Problem, ProblemCode};

/// The diagnostic a display process reports when a SceneScript wallpaper
/// has no script worker: the one worker failure text the manager names by
/// its own code, `script-worker-missing` (decision `protocol/status-error-codes`).
pub(crate) const SCRIPT_WORKER_MISSING: &str =
    "SceneScript scenes require an explicit --script-worker";

/// A status problem; a failure whose diagnostic carries
/// [`SCRIPT_WORKER_MISSING`] (the worker's own text, quoted in the
/// manager's) is that cause unless the worker reported typed resource exhaustion.
pub(crate) fn problem(code: ProblemCode, reason: &str) -> Problem {
    let code = if code != ProblemCode::ResourceExhausted && reason.contains(SCRIPT_WORKER_MISSING) {
        ProblemCode::ScriptWorkerMissing
    } else {
        code
    };
    bounded_problem(code, reason)
}

/// Keeps the caller's code and fits the diagnostic into the wire and Store limit.
pub(crate) fn bounded_problem(code: ProblemCode, reason: &str) -> Problem {
    Problem::new(
        code,
        bounded_text(reason, wlr_control::protocol::MAX_PROBLEM_MESSAGE_BYTES),
    )
}

/// `text` in at most `bytes`, cut between characters and marked with `…`.
pub(crate) fn bounded_text(text: &str, bytes: usize) -> String {
    const CUT: &str = "…";
    if text.len() <= bytes {
        return text.to_owned();
    }
    let end = text.floor_char_boundary(bytes.saturating_sub(CUT.len()));
    format!("{}{CUT}", &text[..end])
}

/// `error` with its causes, outermost first. A cause that the text before it
/// already ends with is not repeated: an error type may show its source both
/// in its own text and as its source.
pub(crate) fn error_text(error: &anyhow::Error) -> String {
    let mut text = String::new();
    for cause in error.chain() {
        let cause = cause.to_string();
        if text.is_empty() {
            text = cause;
        } else if !text.ends_with(&cause) {
            text.push_str(": ");
            text.push_str(&cause);
        }
    }
    text
}

const PREPARE_LIMIT: Duration = Duration::from_secs(30);

/// What a worker runs between `preparing-content` and its result. The
/// manager bounds the Content stage by its own limit for each kind, above
/// the worker's limits so the worker reports the reason (decision
/// `scenescript/init-inside-content-preparation`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContentPreparation {
    /// A scene load.
    Scene,
    /// A SceneScript `init`, then the scene load.
    Scripted,
}

impl ContentPreparation {
    fn wire(self) -> &'static str {
        match self {
            Self::Scene => "scene",
            Self::Scripted => "scripted",
        }
    }

    pub(crate) fn from_event(event: &Value) -> Result<Self> {
        match event["preparation"].as_str() {
            Some("scene") => Ok(Self::Scene),
            Some("scripted") => Ok(Self::Scripted),
            _ => anyhow::bail!("invalid content preparation kind"),
        }
    }

    /// The Content stage limit of this kind.
    pub(crate) fn limit(self) -> Duration {
        match self {
            Self::Scene => Duration::from_secs(30),
            Self::Scripted => crate::scene_script_live::PREPARE_DEADLINE
                .saturating_add(crate::shader_host::LOAD_LIMIT)
                .saturating_add(crate::shader_host::RETIRE_WAIT)
                .saturating_add(Duration::from_secs(5)),
        }
    }
}

pub(crate) fn worker_prepare_limit(kind: Option<wlr_content::ProjectKind>) -> Duration {
    if kind == Some(wlr_content::ProjectKind::Web) {
        // A Web candidate can spend a full startup attempt on each profile.
        PREPARE_LIMIT + wlr_web::CEF_FIRST_PAINT_BUDGET * 2
    } else {
        PREPARE_LIMIT
    }
}

/// An output cannot prepare or commit an assignment until it is recovered.
#[derive(Debug)]
pub(crate) struct OutputRecoveryRequired;

impl OutputRecoveryRequired {
    pub(crate) const MESSAGE: &str = "output requires recovery before another apply";
}

impl std::fmt::Display for OutputRecoveryRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(Self::MESSAGE)
    }
}

impl std::error::Error for OutputRecoveryRequired {}

#[path = "worker_audio_clock.rs"]
pub(crate) mod audio_clock_reader;

#[path = "worker_parking.rs"]
pub(crate) mod parking;

#[path = "manager_containment.rs"]
pub(crate) mod containment;
pub(crate) use containment::Containment;

#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Staged pure shared member protocol; runtime wiring is separate"
    )
)]
#[path = "manager_group_control.rs"]
pub(crate) mod group_control;

/// Both request identity and connection generation must match every worker receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ticket {
    pub request: u64,
    pub connection: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Connection {
    Unknown,
    Absent,
    Present,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    WaitingForOutput,
    Preparing {
        deadline: Instant,
    },
    Ready {
        deadline: Instant,
    },
    /// The first frame is shown; the process it replaces has not left yet.
    Activated,
    /// Nothing but the durable commit is left.
    OldRetired,
}

impl Phase {
    /// The process of a ticket got its output and has until `deadline` to
    /// prepare, or (`None`) has none and waits for it without a limit.
    fn bound(deadline: Option<Instant>) -> Self {
        deadline.map_or(Self::WaitingForOutput, |deadline| Self::Preparing {
            deadline,
        })
    }
}

/// Receipt from the retained source's renderer, never inferred from a live PID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RenderReceipt {
    pub ticket: Ticket,
    pub width: u32,
    pub height: u32,
    pub rgba_bytes: usize,
}

impl RenderReceipt {
    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=16_384).contains(&self.width) && (1..=16_384).contains(&self.height),
            "invalid candidate renderer extent"
        );
        let bytes = (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|value| value.checked_mul(4))
            .context("candidate extent overflow")?;
        ensure!(
            bytes == self.rgba_bytes && bytes <= 256 << 20,
            "candidate renderer result does not match its extent/budget"
        );
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct Pending {
    pub ticket: Ticket,
    pub assignment: Assignment,
    pub phase: Phase,
}

impl Pending {
    /// Intent parked for an absent output: no preparation deadline and no
    /// activation step has started, so nothing is in exchange with a worker.
    pub(crate) fn awaits_output(&self) -> bool {
        self.phase == Phase::WaitingForOutput
    }

    /// The first frame of this ticket is shown.
    pub(crate) fn presented(&self) -> bool {
        matches!(self.phase, Phase::Activated | Phase::OldRetired)
    }
}

#[derive(Debug, Clone)]
pub(crate) enum PresentationCleanupBlocker {
    Independent { output: String, request: u64 },
    Member { output: String, root: u64 },
    GroupRoot(u64),
}

#[derive(Debug)]
pub(crate) struct Output {
    pub confirmed: Option<Assignment>,
    pub pending: Option<Pending>,
    /// The ticket of a make-before-break candidate member, next to the
    /// running member's `pending` (decision `shared/group-make-before-break`).
    /// Ticket-matched operations (`ready`, `activated`, `committed`, ...) find
    /// it by ticket; the others leave it to its `*_candidate` counterparts.
    pub candidate: Option<Pending>,
    pub connection: Connection,
    pub generation: u64,
    pub running: bool,
    /// Blocks a new candidate until explicit recovery.
    pub recovery_required: Option<Problem>,
    /// A Shared member's retirement can clear only the cleanup refusal it owns.
    pub(crate) group_cleanup_ticket: Option<Ticket>,
    /// Identifies a recovery refusal owned solely by an independent non-owner.
    /// Recording a member's refusal replaces this ticket along with the refusal.
    pub(crate) stale_cleanup_ticket: Option<Ticket>,
    /// Cleanup of these exact displaced generations can clear this refusal.
    pub(crate) presentation_cleanup: Vec<PresentationCleanupBlocker>,
    pub last_failure: Option<Problem>,
}

impl Output {
    /// The pending ticket (running or candidate) that is exactly `ticket`.
    pub(crate) fn slot(&self, ticket: Ticket) -> Option<&Pending> {
        [self.pending.as_ref(), self.candidate.as_ref()]
            .into_iter()
            .flatten()
            .find(|pending| pending.ticket == ticket)
    }
    fn slot_mut(&mut self, ticket: Ticket) -> Option<&mut Pending> {
        [self.pending.as_mut(), self.candidate.as_mut()]
            .into_iter()
            .flatten()
            .find(|pending| pending.ticket == ticket)
    }
    /// A ticket opened now: it prepares at once on a connected output.
    fn open(&self, request: u64, assignment: Assignment, now: Instant) -> Pending {
        let connected = self.connection == Connection::Present;
        Pending {
            ticket: Ticket {
                request,
                connection: self.generation,
            },
            assignment,
            phase: Phase::bound(connected.then_some(now + PREPARE_LIMIT)),
        }
    }
    /// The candidate member is bound to its output and preparing or beyond.
    fn candidate_bound(&self) -> bool {
        self.candidate
            .as_ref()
            .is_some_and(|candidate| candidate.phase != Phase::WaitingForOutput)
    }

    pub(crate) fn can_record_group_member_failure(&self, ticket: Ticket) -> bool {
        self.recovery_required.is_none()
            || self.group_cleanup_ticket == Some(ticket)
            || self.stale_cleanup_ticket.is_some()
    }

    pub(crate) fn clear_group_member_cleanup(&mut self, ticket: Ticket) {
        if self.group_cleanup_ticket == Some(ticket) {
            self.group_cleanup_ticket = None;
            self.recovery_required = None;
        }
    }

    pub(crate) fn record_presentation_cleanup(
        &mut self,
        blockers: Vec<PresentationCleanupBlocker>,
        reason: &str,
    ) -> bool {
        if self.recovery_required.is_some() {
            return false;
        }
        let problem = problem(ProblemCode::CleanupUnconfirmed, reason);
        self.recovery_required = Some(problem.clone());
        self.last_failure = Some(problem);
        self.presentation_cleanup = blockers;
        true
    }

    /// The recovery requirement only doubts that one of the output's own
    /// processes ended; any other waits for the user's decision. A Shared
    /// member's and a superseded process's doubt have their own owner.
    pub(crate) fn recovery_doubts_own_cleanup(&self) -> bool {
        self.group_cleanup_ticket.is_none()
            && self.stale_cleanup_ticket.is_none()
            && self.presentation_cleanup.is_empty()
            && self.recovery_required.as_ref().is_some_and(|problem| {
                matches!(
                    problem.code,
                    ProblemCode::CleanupUnconfirmed | ProblemCode::ObservationFailed
                )
            })
    }
    pub(crate) fn clear_recovery(&mut self) {
        self.recovery_required = None;
        self.group_cleanup_ticket = None;
        self.stale_cleanup_ticket = None;
        self.presentation_cleanup.clear();
    }
}

impl Default for Output {
    fn default() -> Self {
        Self {
            confirmed: None,
            pending: None,
            candidate: None,
            connection: Connection::Unknown,
            generation: 0,
            running: false,
            recovery_required: None,
            group_cleanup_ticket: None,
            stale_cleanup_ticket: None,
            presentation_cleanup: Vec::new(),
            last_failure: None,
        }
    }
}

/// Hands out the request numbers of every ticket, each once.
#[derive(Debug, Default)]
struct Requests(u64);

impl Requests {
    fn next(&mut self) -> Result<u64> {
        self.0 = self
            .0
            .checked_add(1)
            .context("request sequence exhausted")?;
        Ok(self.0)
    }
}

/// Refuses programmatically constructed settings before any worker exists.
fn validate(assignment: &Assignment) -> Result<()> {
    let config = Config {
        assignments: vec![assignment.clone()],
    };
    config.encode().map(drop)
}

#[derive(Debug, Default)]
pub(crate) struct Manager {
    pub outputs: BTreeMap<String, Output>,
    requests: Requests,
}

impl Manager {
    /// Restored assignments are stopped, never adopted from stale PID diagnostics.
    pub fn restore(config: Config) -> Self {
        let outputs = config
            .assignments
            .into_iter()
            .map(|assignment| {
                (
                    assignment.output.clone(),
                    Output {
                        confirmed: Some(assignment),
                        ..Output::default()
                    },
                )
            })
            .collect();
        Self {
            outputs,
            requests: Requests::default(),
        }
    }

    pub fn confirmed(&self) -> Config {
        Config {
            assignments: self
                .outputs
                .values()
                .filter_map(|output| output.confirmed.clone())
                .collect(),
        }
    }

    /// Binds receipts from an already-owned worker channel to its configure sequence.
    /// The controller supplies the same deadline it uses for the connected worker.
    pub fn observed_connection(
        &mut self,
        name: &str,
        request: u64,
        sequence: u64,
        prepare_deadline: Option<Instant>,
    ) -> Result<Ticket> {
        let output = self.outputs.get_mut(name).context("unknown output")?;
        ensure!(
            output.pending.is_some() || output.candidate.is_some(),
            "no pending candidate"
        );
        // A separate process next to a running Shared member holds the
        // candidate slot (decision `shared/refusal-cache`).
        let pending = [output.pending.as_mut(), output.candidate.as_mut()]
            .into_iter()
            .flatten()
            .find(|pending| pending.ticket.request == request)
            .context("superseded worker connection")?;
        let connected = prepare_deadline.is_some();
        // A process that has not had its output yet cannot tell that it is
        // gone: the one that shows there knows better.
        let shown = output.running && output.connection == Connection::Present;
        if connected {
            output.connection = Connection::Present;
        } else if sequence != 0 || !shown {
            output.connection = Connection::Absent;
        }
        output.generation = sequence;
        pending.ticket.connection = sequence;
        pending.phase = Phase::bound(prepare_deadline);
        Ok(pending.ticket)
    }

    /// The process that shows `name` reported that its output went away or came
    /// back. Every process on an output reports each change, so the last
    /// report stands. It is a fact about the output only: the phase of a
    /// ticket next to it follows from the reports of that ticket's process.
    pub(crate) fn shown_connection(&mut self, name: &str, connected: bool) {
        if let Some(output) = self.outputs.get_mut(name) {
            output.connection = if connected {
                Connection::Present
            } else {
                Connection::Absent
            };
        }
    }

    /// Only the concrete owner can attest that all failed owned scopes retired.
    pub fn recovered(&mut self, name: &str) -> Result<()> {
        let output = self.outputs.get_mut(name).context("unknown output")?;
        ensure!(
            output.pending.is_none(),
            "candidate still requires retirement"
        );
        output.clear_recovery();
        output.running = false;
        Ok(())
    }

    pub(crate) fn group_member_bound(
        &mut self,
        name: &str,
        ticket: Ticket,
        now: Instant,
    ) -> Result<()> {
        let output = self.outputs.get_mut(name).context("unknown group member")?;
        if let Some(candidate) = output
            .candidate
            .as_mut()
            .filter(|candidate| candidate.ticket == ticket)
        {
            // The running member keeps showing its frames meanwhile.
            output.connection = Connection::Present;
            candidate.phase = Phase::bound(Some(now + PREPARE_LIMIT));
            return Ok(());
        }
        if let Some(pending) = &mut output.pending {
            if pending.ticket != ticket {
                // A committed member can reconfigure next to an independent
                // candidate in the main slot. Leave that ticket's gate alone.
                return Ok(());
            }
            pending.phase = Phase::bound(Some(now + PREPARE_LIMIT));
        }
        output.connection = Connection::Present;
        output.running = false;
        Ok(())
    }
    pub(crate) fn group_member_unbound(&mut self, name: &str) -> Result<()> {
        let output = self.outputs.get_mut(name).context("unknown group member")?;
        // A running member withdrawn next to a bound candidate leaves the
        // output connected: the candidate is on it.
        if !output.candidate_bound() {
            output.connection = Connection::Absent;
        }
        output.running = false;
        if let Some(pending) = &mut output.pending {
            pending.phase = Phase::bound(None);
        }
        Ok(())
    }

    /// A running member can lose its binding while an independent ticket prepares.
    pub(crate) fn group_member_unbound_for(&mut self, name: &str, ticket: Ticket) -> Result<()> {
        let output = self.outputs.get(name).context("unknown group member")?;
        if output
            .pending
            .as_ref()
            .is_some_and(|pending| pending.ticket != ticket)
        {
            // The other ticket owns its configure gate and connection.
            return Ok(());
        }
        self.group_member_unbound(name)
    }

    /// The running member `member` of a Shared process left output `name`
    /// for good (detached or cancelled unbound). Only the member's own
    /// pending ticket goes; an independent candidate already bound to the
    /// output (transition 2 of decision `shared/auto-topology`: the output's
    /// own process shows before the member leaves) keeps its ticket and the
    /// output stays connected.
    pub(crate) fn group_member_released(&mut self, name: &str, member: Ticket) -> Result<()> {
        let output = self.outputs.get_mut(name).context("unknown group member")?;
        if output
            .pending
            .as_ref()
            .is_some_and(|pending| pending.ticket == member)
        {
            output.pending = None;
        }
        let handover = output
            .pending
            .as_ref()
            .is_some_and(|pending| pending.phase != Phase::WaitingForOutput);
        if handover {
            return Ok(());
        }
        if output.pending.is_none() {
            return self.group_member_unbound(name);
        }
        // An independent candidate that waits for the output keeps waiting.
        output.running = false;
        if !output.candidate_bound() {
            output.connection = Connection::Absent;
        }
        Ok(())
    }

    /// Opens the ticket of a make-before-break candidate member next to the
    /// running member of `assignment.output` (decision
    /// `shared/group-make-before-break`); the running member's state stays.
    pub(crate) fn begin_candidate(
        &mut self,
        assignment: Assignment,
        now: Instant,
    ) -> Result<Ticket> {
        validate(&assignment)?;
        let output = self.outputs.entry(assignment.output.clone()).or_default();
        ensure!(
            output.candidate.is_none(),
            "retire the previous candidate member before another"
        );
        ensure!(output.recovery_required.is_none(), OutputRecoveryRequired);
        let candidate = output.open(self.requests.next()?, assignment, now);
        Ok(output.candidate.insert(candidate).ticket)
    }

    /// The candidate member `ticket` lost its output.
    pub(crate) fn candidate_unbound(&mut self, name: &str, ticket: Ticket) -> Result<()> {
        let output = self.outputs.get_mut(name).context("unknown group member")?;
        if let Some(candidate) = output
            .candidate
            .as_mut()
            .filter(|candidate| candidate.ticket == ticket)
        {
            candidate.phase = Phase::bound(None);
            output.connection = Connection::Absent;
        }
        Ok(())
    }

    /// Drops the candidate member `ticket` (refused or retired); the running
    /// member's state stays.
    pub(crate) fn cancel_candidate(&mut self, name: &str, ticket: Ticket) -> Option<Pending> {
        let output = self.outputs.get_mut(name)?;
        if output
            .candidate
            .as_ref()
            .is_some_and(|candidate| candidate.ticket == ticket)
        {
            output.candidate.take()
        } else {
            None
        }
    }

    /// The running generation is gone and the candidate becomes the group's
    /// generation: its member ticket takes the running slot.
    pub(crate) fn promote_candidate(&mut self, name: &str, ticket: Ticket) -> Result<()> {
        let output = self.outputs.get_mut(name).context("unknown group member")?;
        ensure!(
            output.pending.is_none(),
            "running member still holds its ticket"
        );
        ensure!(
            output
                .candidate
                .as_ref()
                .is_some_and(|candidate| candidate.ticket == ticket),
            "stale candidate member ticket"
        );
        output.pending = output.candidate.take();
        Ok(())
    }

    /// Group roots consume their own allocator request, never a member ticket.
    pub(crate) fn reserve_group_root(&mut self) -> Result<Ticket> {
        Ok(Ticket {
            request: self.requests.next()?,
            connection: 0,
        })
    }

    pub fn begin(&mut self, assignment: Assignment, now: Instant) -> Result<Ticket> {
        validate(&assignment)?;
        let output = self.outputs.entry(assignment.output.clone()).or_default();
        ensure!(
            output.pending.is_none(),
            "cancel and retire the previous candidate before replacing it"
        );
        ensure!(output.recovery_required.is_none(), OutputRecoveryRequired);
        output.last_failure = None;
        let pending = output.open(self.requests.next()?, assignment, now);
        Ok(output.pending.insert(pending).ticket)
    }

    pub fn retired_old(&mut self, name: &str, ticket: Ticket) -> Result<()> {
        let output = self.outputs.get_mut(name).context("unknown output")?;
        let pending = output.slot_mut(ticket).context("no pending candidate")?;
        ensure!(
            pending.presented(),
            "old retirement acknowledgement does not match active candidate"
        );
        pending.phase = Phase::OldRetired;
        Ok(())
    }

    /// False means stale/cancelled: release that worker, never activate its result.
    /// The ticket's own phase tells that its process has the output; the
    /// connection may already hold a newer report of another process there.
    pub fn ready(&mut self, name: &str, receipt: RenderReceipt, now: Instant) -> Result<bool> {
        let Some(output) = self.outputs.get_mut(name) else {
            return Ok(false);
        };
        let Some(pending) = output.slot_mut(receipt.ticket) else {
            return Ok(false);
        };
        let Phase::Preparing { deadline } = pending.phase else {
            return Ok(false);
        };
        ensure!(now < deadline, "candidate readiness timed out");
        receipt.validate()?;
        pending.phase = Phase::Ready { deadline };
        Ok(true)
    }

    /// The production worker invokes this only after its native first-present ACK.
    pub fn activated(&mut self, name: &str, ticket: Ticket, now: Instant) -> Result<()> {
        let output = self.outputs.get_mut(name).context("unknown output")?;
        let pending = output.slot_mut(ticket).context("no pending candidate")?;
        let Phase::Ready { deadline } = pending.phase else {
            bail!("stale or unprepared activation");
        };
        ensure!(now < deadline, "candidate activation timed out");
        pending.phase = Phase::Activated;
        // The shown frame proves the output. The process it replaces may have
        // reported an earlier loss late and leaves without reporting a return.
        output.connection = Connection::Present;
        Ok(())
    }

    /// Keeps a live Shared member's pending assignment current while its ticket owns a slot.
    pub(crate) fn update_pending_assignment(&mut self, ticket: Ticket, assignment: &Assignment) {
        if let Some(pending) = self
            .outputs
            .get_mut(&assignment.output)
            .and_then(|output| output.slot_mut(ticket))
        {
            pending.assignment.clone_from(assignment);
        }
    }

    /// Builds the next config without changing confirmed state before durable commit.
    pub fn next_config(&self, name: &str, ticket: Ticket) -> Result<Config> {
        let output = self.outputs.get(name).context("unknown output")?;
        let pending = output.slot(ticket).context("no pending candidate")?;
        ensure!(
            pending.presented(),
            "candidate is not activated for the current generation"
        );
        ensure!(
            pending.phase == Phase::OldRetired,
            "old session retirement has not been acknowledged"
        );
        ensure!(output.recovery_required.is_none(), OutputRecoveryRequired);
        let mut config = self.confirmed();
        config
            .assignments
            .retain(|assignment| assignment.output != name);
        config.assignments.push(pending.assignment.clone());
        config.encode()?;
        Ok(config)
    }

    /// Call only after old retirement and durable state replacement have succeeded.
    pub fn committed(&mut self, name: &str, ticket: Ticket) -> Result<()> {
        self.next_config(name, ticket)?;
        let output = self.outputs.get_mut(name).context("unknown output")?;
        let slot = if output
            .candidate
            .as_ref()
            .is_some_and(|candidate| candidate.ticket == ticket)
        {
            &mut output.candidate
        } else {
            &mut output.pending
        };
        let pending = slot.take().context("no pending candidate")?;
        output.confirmed = Some(pending.assignment);
        output.running = true;
        Ok(())
    }

    /// The pending handle remains caller-owned until explicit retirement completes.
    pub fn cancel(&mut self, name: &str) -> Option<Pending> {
        self.outputs
            .get_mut(name)
            .and_then(|output| output.pending.take())
    }

    /// Cancels this ticket in either slot without taking a different owner's ticket.
    pub(crate) fn cancel_ticket(&mut self, name: &str, ticket: Ticket) -> Option<Pending> {
        let output = self.outputs.get_mut(name)?;
        if output
            .pending
            .as_ref()
            .is_some_and(|slot| slot.ticket == ticket)
        {
            output.pending.take()
        } else {
            self.cancel_candidate(name, ticket)
        }
    }

    /// The root's retirement proves cleanup of its member, including a failed
    /// member whose slot was already taken. Other recovery requirements survive.
    pub(crate) fn finish_group_member_retirement(
        &mut self,
        name: &str,
        ticket: Ticket,
    ) -> Result<()> {
        self.cancel_ticket(name, ticket);
        let output = self.outputs.get_mut(name).context("unknown group member")?;
        output.clear_group_member_cleanup(ticket);
        if output.pending.is_some() || output.candidate.is_some() {
            return Ok(());
        }
        self.group_member_unbound(name)
    }

    /// The output needs `recover`: `code` names the cause (decision
    /// `protocol/status-error-codes`), `reason` is its diagnostic.
    pub fn cleanup_refused(
        &mut self,
        name: &str,
        code: ProblemCode,
        reason: &str,
    ) -> Result<Option<Pending>> {
        Ok(self
            .record_cleanup_refusal(name, code, reason, None)?
            .pending
            .take())
    }

    /// Records uncertain cleanup while releasing only the affected ticket.
    pub(crate) fn candidate_cleanup_refused(
        &mut self,
        name: &str,
        ticket: Ticket,
        code: ProblemCode,
        reason: &str,
    ) -> Result<()> {
        self.record_cleanup_refusal(name, code, reason, None)?;
        self.cancel_ticket(name, ticket);
        Ok(())
    }

    /// A failed member's ticket remains the cleanup authority after its slot is gone.
    pub(crate) fn group_member_cleanup_refused(
        &mut self,
        name: &str,
        ticket: Ticket,
        code: ProblemCode,
        reason: &str,
    ) -> Result<()> {
        let output = self.outputs.get(name).context("unknown group member")?;
        if output.can_record_group_member_failure(ticket) {
            self.record_cleanup_refusal(name, code, reason, Some(ticket))?;
        }
        self.cancel_ticket(name, ticket);
        Ok(())
    }

    fn record_cleanup_refusal(
        &mut self,
        name: &str,
        code: ProblemCode,
        reason: &str,
        group_cleanup_ticket: Option<Ticket>,
    ) -> Result<&mut Output> {
        ensure!(!reason.is_empty(), "invalid cleanup diagnostic");
        let output = self.outputs.get_mut(name).context("unknown output")?;
        let problem = problem(code, reason);
        output.recovery_required = Some(problem.clone());
        output.group_cleanup_ticket = group_cleanup_ticket;
        output.stale_cleanup_ticket = None;
        output.presentation_cleanup.clear();
        output.last_failure = Some(problem);
        Ok(output)
    }

    /// The last failure of the output: `code` names the cause, `reason` is
    /// its diagnostic.
    pub fn failed(&mut self, name: &str, code: ProblemCode, reason: &str) -> Result<()> {
        ensure!(!reason.is_empty(), "invalid failure diagnostic");
        self.outputs
            .get_mut(name)
            .context("unknown output")?
            .last_failure = Some(problem(code, reason));
        Ok(())
    }

    pub fn stopped(&mut self, name: &str) -> Result<()> {
        let output = self.outputs.get_mut(name).context("unknown output")?;
        ensure!(
            output.pending.is_none(),
            "cancel pending candidate before stopping"
        );
        output.running = false;
        Ok(())
    }
}

/// Only a child actually spawned by this owner can acquire a signalling handle.
/// Persisted PIDs and executable names never enter this API.
pub(crate) struct OwnedProcess {
    child: Child,
    handle: OwnedFd,
    #[cfg(test)]
    force_kill_failures: usize,
}

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    static DEFERRED_REAP_PID: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

pub(crate) enum ForceKillOutcome {
    Signalled,
    /// An exit won the race. ESRCH can arrive before a status is available.
    Exited(Option<ExitStatus>),
}

impl OwnedProcess {
    /// Pins a freshly spawned, unreaped child before cgroup admission. No wait
    /// operation may run before its reserved PID has been migrated/validated.
    pub fn new_unreaped(child: Child) -> std::result::Result<Self, (Child, anyhow::Error)> {
        match crate::process_supervisor::exit_handle(&child) {
            Ok(handle) => Ok(Self {
                child,
                handle,
                #[cfg(test)]
                force_kill_failures: 0,
            }),
            Err(error) => Err((child, error.into())),
        }
    }

    #[cfg(test)]
    pub fn new(mut child: Child) -> std::result::Result<Self, (Child, anyhow::Error)> {
        let result = (|| -> Result<OwnedFd> {
            ensure!(
                child.try_wait()?.is_none(),
                "worker exited before ownership was established"
            );
            Ok(crate::process_supervisor::exit_handle(&child)?)
        })();
        match result {
            Ok(handle) => Ok(Self {
                child,
                handle,
                force_kill_failures: 0,
            }),
            Err(error) => Err((child, error)), // Failed setup must not lose a live child.
        }
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Becomes readable when the process exits and stays readable after that.
    pub fn exit_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        use std::os::fd::AsFd;
        self.handle.as_fd()
    }

    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
        #[cfg(all(test, target_os = "linux"))]
        if DEFERRED_REAP_PID.get() == Some(self.id()) {
            return Ok(None);
        }
        self.child
            .try_wait()
            .context("reaping owned manager worker")
    }

    /// Requests RUN-01A graceful retirement of exactly this kernel process.
    /// A request is not a cleanup ACK; callers must wait for worker receipt + exit.
    pub fn request_stop(&mut self) -> Result<()> {
        if self.try_wait()?.is_some() {
            return Ok(());
        }
        match crate::process_supervisor::signal_child(
            &self.child,
            &self.handle,
            rustix::process::Signal::TERM,
        ) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(error) => Err(error).context("signalling exact owned manager worker"),
        }
    }

    /// Shutdown escalation after the graceful window: SIGKILL exactly this
    /// kernel process (its pidfd on Linux). Never a cleanup ACK; the caller still
    /// observes the exit and keeps the outcome unclean.
    pub fn force_kill(&mut self) -> Result<()> {
        self.force_kill_with_outcome().map(drop)
    }

    pub(crate) fn force_kill_with_outcome(&mut self) -> Result<ForceKillOutcome> {
        if let Some(exit) = self.try_wait()? {
            return Ok(ForceKillOutcome::Exited(Some(exit)));
        }
        #[cfg(test)]
        if self.force_kill_failures > 0 {
            self.force_kill_failures -= 1;
            anyhow::bail!("injected force_kill failure");
        }
        match crate::process_supervisor::signal_child(
            &self.child,
            &self.handle,
            rustix::process::Signal::KILL,
        ) {
            Ok(()) => Ok(ForceKillOutcome::Signalled),
            Err(rustix::io::Errno::SRCH) => Ok(ForceKillOutcome::Exited(None)),
            Err(error) => Err(error).context("killing exact owned manager worker"),
        }
    }

    #[cfg(test)]
    pub(crate) fn fail_force_kill_for_test(&mut self, times: usize) {
        self.force_kill_failures = times;
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn with_deferred_reap_for_test(pid: u32, poll: impl FnOnce()) {
        struct RestoreReap(Option<u32>);
        impl Drop for RestoreReap {
            fn drop(&mut self) {
                DEFERRED_REAP_PID.set(self.0);
            }
        }

        let _restore = RestoreReap(DEFERRED_REAP_PID.replace(Some(pid)));
        poll();
    }

    #[cfg(test)]
    pub fn force_stop_for_test(&mut self) {
        let _ = self.force_kill();
    }
}

/// Concrete worker-side control. The event loop still owns all backend resources.
#[derive(Clone)]
pub(crate) struct WorkerControl(Arc<WorkerState>);

pub(crate) struct MediaBootstrap {
    pub(crate) directory: PathBuf,
    pub(crate) update: Option<Value>,
    pub(crate) pending_until: Option<Instant>,
}

pub(crate) struct WorkerConnection<T> {
    pub(crate) control: WorkerControl,
    pub(crate) wire: JoinHandle<Result<()>>,
    pub(crate) bootstrap: Result<T>,
}

#[derive(Default)]
struct WireMedia {
    failed_ids: [Option<u64>; 2],
}

#[derive(Default)]
struct WorkerMedia {
    latest: Option<Received>,
    wire_revision: u64,
    pending_until: Option<Instant>,
    // A late manager snapshot may arrive while the renderer is starting up.
    // Keep the timeout result available for the consumer's first tick.
    initial_stopped: Option<Received>,
    wire_closed: bool,
}

impl WorkerMedia {
    fn expire_discovery(&mut self, now: Instant) {
        if self.pending_until.is_some_and(|deadline| deadline <= now) {
            self.pending_until = None;
            self.initial_stopped = Some(Received::initial_stopped(now));
        }
    }

    fn delivery_revision(&self, wire_revision: u64) -> Result<u64> {
        // Local deliveries can include a timeout or a separate cover update.
        let latest = self.latest.as_ref().or(self.initial_stopped.as_ref());
        match latest {
            Some(latest)
                if self.initial_stopped.is_some() || latest.update.revision >= wire_revision =>
            {
                latest
                    .update
                    .revision
                    .checked_add(1)
                    .context("worker media delivery revision exhausted")
            }
            _ => Ok(wire_revision),
        }
    }
}

struct WakeOnWireExit<'a>(&'a WorkerState);

impl Drop for WakeOnWireExit<'_> {
    fn drop(&mut self) {
        // A poisoned slot also ends the wait. Avoid a second panic on unwind.
        if let Ok(mut media) = self.0.media.lock() {
            media.wire_closed = true;
        }
        self.0.media_changed.notify_one();
    }
}

/// A terminal worker error whose treatment does not depend on its diagnostic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum WorkerFailureCause {
    CompositorLost,
}

impl WorkerFailureCause {
    pub(crate) fn from_error(error: &anyhow::Error) -> Option<Self> {
        error
            .chain()
            .any(|cause| {
                // `PlatformError::Cleanup` keeps its primary error as a boxed
                // source: the chain then holds a `Box<PlatformError>`.
                let platform = cause
                    .downcast_ref::<wlr_platform::PlatformError>()
                    .or_else(|| {
                        cause
                            .downcast_ref::<Box<wlr_platform::PlatformError>>()
                            .map(AsRef::as_ref)
                    });
                matches!(
                    platform,
                    Some(wlr_platform::PlatformError::WaylandCompositorLost { .. })
                )
            })
            .then_some(Self::CompositorLost)
    }
}

/// A resource limit reported by the display worker at retirement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ResourceLimit {
    Memory,
}

impl ResourceLimit {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Memory => "memory",
        }
    }
}

/// What one request asks of the process: its ticket and how far showing it
/// has come. The process keeps everything else across requests; a show from
/// parking replaces the transaction (under `transition`) with the new request's.
struct Transaction {
    ticket: Ticket,
    sequence: AtomicU64,
    prepared: AtomicBool,
    presented: AtomicBool,
    confirmation: AtomicU64,
    committed: AtomicBool,
}

impl Transaction {
    fn new(ticket: Ticket) -> Self {
        Self {
            ticket,
            sequence: AtomicU64::new(0),
            prepared: AtomicBool::new(false),
            presented: AtomicBool::new(false),
            confirmation: AtomicU64::new(0),
            committed: AtomicBool::new(false),
        }
    }

    /// The current source and geometry no longer have a prepared frame.
    fn unprepare(&self) {
        self.prepared.store(false, Ordering::Release);
        self.presented.store(false, Ordering::Release);
    }

    /// The `(sequence, confirmation)` a submission belongs to.
    fn submission(&self) -> (u64, u64) {
        (
            self.sequence.load(Ordering::Acquire),
            self.confirmation.load(Ordering::Acquire),
        )
    }
}

struct WorkerState {
    /// Serializes the transaction's steps and guards the process phase
    /// (showing, parking, parked: decision `manager/output-change-parked-processes`).
    transition: Mutex<parking::ProcessPhase>,
    /// Read through [`WorkerState::transaction`]; replaced only under `transition`.
    transaction: Mutex<Arc<Transaction>>,
    /// The gate of the process's sound: native playback and a held analysis
    /// capture wait for it, and they live as long as the process. Opened by
    /// the current transaction's `permit-audio`; a new transaction (a show
    /// from parking) starts with it closed.
    allow_audio: Arc<AtomicBool>,
    /// Keeps the independent surface withdrawn while parked.
    hold: wlr_platform::SurfaceHold,
    /// What decides whether the process may park, bound when its display starts.
    park_terms: std::sync::OnceLock<parking::ParkTerms>,
    /// What a show must agree with, fixed by the bootstrap.
    show_terms: std::sync::OnceLock<parking::ShowTerms>,
    /// The hosted sound's endpoint, clock reader and script sound link, while
    /// the manager hosts it. `controller_audio` stays apart: it says whether
    /// the picture follows hosted time (also before the endpoint attaches and
    /// after a detach), not whether an endpoint is open.
    hosted_sound: Mutex<Option<audio_clock_reader::HostedSound>>,
    commit_policy: Arc<CommitPolicy>,
    finished: AtomicBool,
    /// Why the control thread takes no more commands: the first one refused.
    refused_command: std::sync::OnceLock<String>,
    exhausted: std::sync::OnceLock<ResourceLimit>,
    /// The source's preparation was cut short: its failure is no verdict
    /// about the wallpaper.
    preparation_interrupted: AtomicBool,
    owned_work_started: AtomicBool,
    /// What holds this launch, from the bootstrap (decision `manager/launch-containment-one-value`).
    containment: std::sync::OnceLock<Containment>,
    desktop_mute: AtomicBool,
    /// The wallpaper's own volume (percent) and mute, set at launch and
    /// changed live by `wallpaper-sound` (decision `audio/sound-belongs-to-wallpaper`).
    wallpaper_volume: std::sync::atomic::AtomicU8,
    wallpaper_mute: AtomicBool,
    desktop_policy: Mutex<DesktopPolicy>,
    media_directory: std::sync::OnceLock<PathBuf>,
    media: Mutex<WorkerMedia>,
    media_changed: Condvar,
    cleanup_clean: AtomicBool,
    run_ending: AtomicBool,
    stop: wlr_platform::StopToken,
    events: WorkerEvents,
    #[cfg(test)]
    wire_wait_probe: std::sync::OnceLock<mpsc::SyncSender<()>>,
    script_stop: Mutex<Option<ScriptStop>>,
    controller_audio: AtomicBool,
    /// A make-before-break candidate root of a Shared group: its sound
    /// analysis capture opens only with `permit-audio`, when the group's one
    /// capture moves to it (decision `audio/group-generation-handoff`).
    analysis_held: AtomicBool,
    /// Hosted sound was detached while running (decision `groups/sound-failure-keeps-picture`): late clock
    /// commands of the old sound are ignored instead of failing the picture.
    audio_detached: AtomicBool,
    group: Mutex<Option<Arc<crate::manager_runtime::group_runtime::Control>>>,
    visual: Mutex<crate::manager_visual::State>,
    audio_clock: Mutex<crate::managed_audio::clock::MediaClock>,
    /// Media time of the picture shown last, in nanoseconds: a parked source's
    /// next sound starts from it.
    picture_time: AtomicU64,
    properties: Mutex<crate::live_properties::PropertyInbox>,
    /// Pictures the manager asked for (`save-still`).
    stills: Mutex<crate::still::Stills>,
    /// Woken after a `set-property` or `save-still` is queued: a Shared group source applies
    /// changes on its participants' loops, which may sleep until a deadline.
    property_waker: Mutex<Option<std::task::Waker>>,
    /// The independent surface owns the strong reference for its lifetime.
    presentation_waker: Mutex<Weak<std::task::Waker>>,
}

impl WorkerState {
    /// The current transaction. A caller holding `transition` sees the same
    /// one on every call; others see one of the two around a show.
    fn transaction(&self) -> Arc<Transaction> {
        Arc::clone(
            &self
                .transaction
                .lock()
                .expect("worker transaction poisoned"),
        )
    }
}

/// Producer handle shared by worker and group control for the same wire.
#[derive(Clone)]
pub(crate) struct WorkerEvents {
    sender: mpsc::SyncSender<Value>,
    waker: Waker,
}

impl WorkerEvents {
    pub(crate) fn channel(capacity: usize) -> std::io::Result<(Self, mpsc::Receiver<Value>)> {
        let (sender, receiver) = mpsc::sync_channel(capacity);
        let waker = Waker::new()?;
        Ok((Self { sender, waker }, receiver))
    }

    pub(crate) fn try_send(&self, event: Value) -> Result<(), mpsc::TrySendError<Value>> {
        // A failed send adds no work for the wire thread.
        self.sender.try_send(event)?;
        self.waker.wake();
        Ok(())
    }
}

struct ScriptStop {
    generation: u64,
    fd: OwnedFd,
}

/// A `cap` field of the desktop envelope: null or frames per second in
/// `wlr_control::protocol::FPS_RANGE`.
pub(crate) fn desktop_cap(value: &Value) -> Result<Option<u32>> {
    use wlr_control::protocol::{FPS_RANGE, MAX_FPS};
    match value {
        Value::Null => Ok(None),
        value => value
            .as_u64()
            .and_then(|fps| u32::try_from(fps).ok())
            .filter(|fps| FPS_RANGE.contains(fps))
            .map(Some)
            .with_context(|| format!("desktop cap must be null or 1..{MAX_FPS}")),
    }
}

/// One group member's `{"paused":bool,"cap":null|fps}` desktop policy.
pub(crate) fn member_policy(value: &Value) -> Result<(bool, Option<u32>)> {
    ensure!(
        value.as_object().is_some_and(|fields| fields.len() == 2),
        "desktop member policy requires paused and cap"
    );
    let paused = value["paused"]
        .as_bool()
        .context("desktop member paused missing")?;
    let cap = desktop_cap(&value["cap"])?;
    ensure!(!(paused && cap.is_some()), "paused member cannot be capped");
    Ok((paused, cap))
}

/// The status form of a platform desktop profile: the one place that maps
/// the platform's desktop vocabulary to the protocol codes
/// (`wlr_control::protocol::status`), so a new platform variant fails to
/// compile here instead of being dropped on the way to status.
pub(crate) fn desktop_stacking_status(
    stacking: wlr_platform::DesktopStacking,
) -> wlr_control::protocol::DesktopStacking {
    use wlr_control::protocol as wire;
    use wlr_platform as platform;
    let manager = stacking.manager.map(|manager| match manager {
        platform::DesktopManager::NemoDesktop => wire::DesktopManager::NemoDesktop,
        platform::DesktopManager::Xfdesktop => wire::DesktopManager::Xfdesktop,
        platform::DesktopManager::Caja => wire::DesktopManager::Caja,
        platform::DesktopManager::Plasma => wire::DesktopManager::Plasma,
        platform::DesktopManager::Unknown => wire::DesktopManager::Unknown,
    });
    let rule = match stacking.rule {
        platform::StackingRule::BelowManager => wire::StackingRule::BelowManager,
        platform::StackingRule::AboveManager => wire::StackingRule::AboveManager,
        platform::StackingRule::Bottom => wire::StackingRule::Bottom,
    };
    let warnings = stacking
        .warnings()
        .into_iter()
        .map(|warning| match warning {
            platform::StackingWarning::DesktopIconsHidden => {
                wire::StackingWarning::DesktopIconsHidden
            }
            platform::StackingWarning::UnknownDesktopManager => {
                wire::StackingWarning::UnknownDesktopManager
            }
            platform::StackingWarning::StackingNotHeld => wire::StackingWarning::StackingNotHeld,
        })
        .collect();
    wire::DesktopStacking {
        manager,
        rule,
        held: stacking.held,
        warnings,
    }
}

/// The `desktop-stacking` worker event for a profile: its status form
/// ([`desktop_stacking_status`]) with the event name.
pub(crate) fn desktop_stacking_event(stacking: wlr_platform::DesktopStacking) -> Value {
    let status = desktop_stacking_status(stacking);
    json!({"event":"desktop-stacking","manager":status.manager,"rule":status.rule,
        "held":status.held,"warnings":status.warnings})
}

#[derive(Default)]
struct DesktopPolicy {
    visual: Option<Value>,
    mute_revision: u64,
}

/// Policy and notification for one output holding a composed frame.
#[derive(Debug, Default)]
pub(crate) struct CommitPolicy {
    state: Mutex<CommitPolicyState>,
    changed: Condvar,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CommitPolicyState {
    epoch: u64,
    pub(crate) paused: bool,
    pub(crate) cap: Option<u32>,
    pub(crate) allowed: bool,
    pub(crate) stopped: bool,
    withdrawing: bool,
}

impl CommitPolicyState {
    pub(crate) fn allows_commit(&self) -> bool {
        self.allowed && !self.paused && !self.stopped && !self.withdrawing
    }
}

impl CommitPolicy {
    pub(crate) fn lock(&self) -> MutexGuard<'_, CommitPolicyState> {
        self.state.lock().expect("output commit policy poisoned")
    }

    pub(crate) fn update(&self, change: impl FnOnce(&mut CommitPolicyState)) -> bool {
        let mut state = self.lock();
        let previous = *state;
        change(&mut state);
        if *state == previous {
            return false;
        }
        state.epoch = state.epoch.wrapping_add(1);
        self.changed.notify_one();
        true
    }

    pub(crate) fn wait<'a>(
        &self,
        state: MutexGuard<'a, CommitPolicyState>,
        remaining: Duration,
    ) -> MutexGuard<'a, CommitPolicyState> {
        let epoch = state.epoch;
        self.changed
            .wait_timeout_while(state, remaining, |state| state.epoch == epoch)
            .expect("output commit policy poisoned while waiting")
            .0
    }
}

impl WorkerControl {
    pub(crate) fn install_group(
        &self,
        members: Vec<(Assignment, Ticket)>,
    ) -> Result<Arc<crate::manager_runtime::group_runtime::Control>> {
        let group = crate::manager_runtime::group_runtime::Control::new(
            self.0.transaction().ticket,
            members,
            self.0.events.clone(),
            self.stop_token(),
        )?;
        let mut slot = self
            .0
            .group
            .lock()
            .map_err(|_| anyhow::anyhow!("group registration poisoned"))?;
        ensure!(slot.is_none(), "group source control already installed");
        if let Some(policy) = self
            .0
            .desktop_policy
            .lock()
            .expect("desktop policy poisoned")
            .visual
            .as_ref()
            && let Some(members) = policy["members"].as_object()
        {
            group.set_desktop_pause(
                policy["revision"]
                    .as_u64()
                    .context("desktop revision missing")?,
                members,
            )?;
        }
        *slot = Some(Arc::clone(&group));
        Ok(group)
    }
    pub(crate) fn shared_profile_prepared(&self) -> Result<()> {
        self.0.owned_work_started.store(true, Ordering::Release);
        self.0.cleanup_clean.store(false, Ordering::Release);
        self.0.transaction().sequence.store(1, Ordering::Release);
        self.0.transaction().prepared.store(true, Ordering::Release);
        self.wake_audio_clock();
        self.emit(json!({"event":"shared-profile-prepared","sequence":1}))
    }
    pub(crate) fn shared_presented(&self, confirmation: u64) {
        self.0
            .transaction()
            .presented
            .store(true, Ordering::Release);
        self.0
            .transaction()
            .confirmation
            .fetch_max(confirmation, Ordering::AcqRel);
    }
    pub(crate) fn shared_source_retired(&self, clean: bool) -> Result<()> {
        self.emit(json!({"event":"shared-source-retired","clean":clean}))
    }

    pub(crate) fn desktop_paused(&self) -> bool {
        self.0.commit_policy.lock().paused
    }

    pub(crate) fn desktop_muted(&self) -> bool {
        self.0.desktop_mute.load(Ordering::Acquire)
    }

    /// Whether the process's own playback is silent: desktop mute
    /// (automute) or the wallpaper's mute.
    pub(crate) fn playback_muted(&self) -> bool {
        self.desktop_muted() || self.0.wallpaper_mute.load(Ordering::Acquire)
    }

    /// The wallpaper's volume as a playback gain in 0..=1.
    pub(crate) fn wallpaper_gain(&self) -> f32 {
        f32::from(self.0.wallpaper_volume.load(Ordering::Acquire)) / 100.
    }

    /// The sound the worker was launched with, before any thread reads it.
    pub(crate) fn init_wallpaper_sound(&self, volume: u8, mute: bool) {
        self.0
            .wallpaper_volume
            .store(volume.min(100), Ordering::Release);
        self.0.wallpaper_mute.store(mute, Ordering::Release);
    }

    /// `wallpaper-sound`: the wallpaper's volume (above 0) or mute changed
    /// live; the process's playback follows on its next service.
    fn apply_wallpaper_sound(&self, sound: &Value) -> Result<()> {
        ensure!(
            sound.as_object().is_some_and(|fields| fields.len() == 2),
            "invalid wallpaper sound"
        );
        let volume = sound["volume"]
            .as_u64()
            .filter(|volume| (1..=100).contains(volume))
            .context("wallpaper sound volume must be 1..100")?;
        let mute = sound["mute"]
            .as_bool()
            .context("wallpaper sound mute must be a boolean")?;
        self.init_wallpaper_sound(
            u8::try_from(volume).expect("the volume was checked to be at most 100"),
            mute,
        );
        let group = self
            .0
            .group
            .lock()
            .expect("group registration poisoned")
            .clone();
        match group {
            Some(group) => group.wake_desktop_mute(),
            None => self.wake_presentation(),
        }
        Ok(())
    }

    /// Property changes the manager sent since the last call, oldest first.
    pub(crate) fn take_property_changes(&self) -> Vec<crate::live_properties::PropertyChange> {
        self.0
            .properties
            .lock()
            .expect("property inbox poisoned")
            .take()
    }

    /// Changes applied in place so far; a recreated presenter replays them.
    pub(crate) fn applied_properties(&self) -> Vec<(String, wlr_content::PropertyValue)> {
        self.0
            .properties
            .lock()
            .expect("property inbox poisoned")
            .applied()
    }

    /// Installs (`Some`) or removes (`None`) the waker run after each queued
    /// `set-property`. The Shared group source holds it while it runs.
    pub(crate) fn set_property_waker(&self, waker: Option<std::task::Waker>) {
        let previous = std::mem::replace(
            &mut *self
                .0
                .property_waker
                .lock()
                .expect("property waker poisoned"),
            waker,
        );
        // A Waker's destructor may re-enter; never drop it under the lock.
        drop(previous);
    }

    /// Wakes the source for a queued property change or picture request.
    fn wake_source(&self) {
        let waker = self
            .0
            .property_waker
            .lock()
            .expect("property waker poisoned")
            .clone();
        // Woken outside the slot lock: a waker may re-enter this control.
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// The pictures this process owes and saves.
    pub(crate) fn stills(&self) -> MutexGuard<'_, crate::still::Stills> {
        self.0.stills.lock().expect("still requests poisoned")
    }

    /// Reports a requested picture as saved or refused (`still` event).
    pub(crate) fn still_outcome(&self, id: u64, saved: &Result<()>) {
        let error = saved.as_ref().err().map(bounded_error);
        if let Err(error) = self.emit(json!({"event":"still","id":id,"error":error})) {
            eprintln!("still outcome not reported: {error:#}");
        }
    }

    /// Installs a wake target for the independent surface's presentation policy.
    pub(crate) fn register_presentation_waker(
        &self,
        waker: std::task::Waker,
    ) -> Arc<std::task::Waker> {
        let waker = Arc::new(waker);
        *self
            .0
            .presentation_waker
            .lock()
            .expect("worker presentation waker poisoned") = Arc::downgrade(&waker);
        waker
    }

    fn wake_presentation(&self) {
        let waker = self
            .0
            .presentation_waker
            .lock()
            .expect("worker presentation waker poisoned")
            .upgrade();
        if let Some(waker) = waker {
            waker.wake_by_ref();
        }
    }

    /// Records the outcome and reports it to the manager (`property` event).
    pub(crate) fn property_outcome(
        &self,
        change: &crate::live_properties::PropertyChange,
        outcome: &wlr_content::ApplyOutcome,
    ) {
        self.0
            .properties
            .lock()
            .expect("property inbox poisoned")
            .record(change, outcome);
        let event = json!({"event":"property","revision":change.revision,
            "name":change.name,"result":outcome});
        if let Err(error) = self.emit(event) {
            eprintln!("property outcome not reported: {error:#}");
        }
    }

    /// Presentation cap of a `reduce` policy. Not a pause: clocks, sound and
    /// capture keep running; only the presented-frame interval grows.
    pub(crate) fn desktop_cap(&self) -> Option<u32> {
        self.0.commit_policy.lock().cap
    }

    pub(crate) fn commit_policy(&self) -> &Arc<CommitPolicy> {
        &self.0.commit_policy
    }

    /// The request and revision fence mute for the whole process. Visual activity
    /// additionally belongs to a surface sequence, which can change in flight.
    pub(crate) fn apply_desktop_policy(&self, policy: &Value) -> Result<()> {
        ensure!(
            policy["request"].as_u64() == Some(self.0.transaction().ticket.request),
            "desktop policy root ticket mismatch"
        );
        ensure!(
            policy.as_object().is_some_and(|fields| fields.len() == 7)
                && serde_json::to_vec(policy)?.len() <= 4096,
            "invalid desktop policy envelope"
        );
        let sequence = policy["sequence"]
            .as_u64()
            .context("desktop sequence missing")?;
        let muted = policy["muted"]
            .as_bool()
            .context("desktop mute missing or not boolean")?;
        let revision = policy["revision"]
            .as_u64()
            .context("desktop revision missing")?;
        ensure!(revision > 0, "zero desktop revision");
        let paused = policy["paused"]
            .as_bool()
            .context("desktop pause missing")?;
        let cap = desktop_cap(policy.get("cap").context("desktop cap missing")?)?;
        ensure!(policy.get("members").is_some(), "desktop members missing");
        let group = self.0.group.lock().expect("group registration poisoned");
        let mut old = self
            .0
            .desktop_policy
            .lock()
            .expect("desktop policy poisoned");
        if revision < old.mute_revision {
            return Ok(());
        }
        if revision == old.mute_revision {
            ensure!(
                self.desktop_muted() == muted,
                "desktop revision reused with different mute"
            );
        }
        let members = if !policy["members"].is_null() {
            let members = policy["members"]
                .as_object()
                .context("desktop members must be object/null")?;
            ensure!(
                (1..=4).contains(&members.len())
                    && members.iter().all(|(output, value)| !output.is_empty()
                        && output.len() <= 255
                        && !output.chars().any(char::is_control)
                        && member_policy(value).is_ok()),
                "invalid desktop member set"
            );
            Some(members)
        } else {
            None
        };
        let visual_changed = if sequence == self.0.transaction().sequence.load(Ordering::Acquire) {
            if let Some(previous) = &old.visual
                && previous["revision"].as_u64() == Some(revision)
            {
                ensure!(
                    previous == policy,
                    "desktop revision reused with different data"
                );
                return Ok(());
            }
            if let Some(group) = group.as_ref() {
                let members = members.context("ordinary pause cannot replace group policy")?;
                group.set_desktop_pause(revision, members)?;
            }
            old.visual = Some(policy.clone()); // Bounded latest command for group installation.
            self.0.commit_policy.update(|state| {
                state.paused = paused;
                state.cap = cap;
            })
        } else {
            false
        };
        let mute_changed = self.0.desktop_mute.swap(muted, Ordering::AcqRel) != muted;
        let mute_group = group.as_ref().filter(|_| mute_changed).cloned();
        old.mute_revision = revision;
        drop(old);
        drop(group);
        if let Some(group) = mute_group {
            group.wake_desktop_mute();
        } else if visual_changed || mute_changed {
            self.wake_presentation();
        }
        Ok(())
    }

    /// Binds the launch to its containment once per worker bootstrap.
    pub(crate) fn set_containment(&self, containment: Containment) -> Result<()> {
        self.0
            .containment
            .set(containment)
            .map_err(|_| anyhow::anyhow!("launch containment already set"))
    }

    /// Unset before the bootstrap, like an [`Containment::Open`] launch.
    pub(crate) fn containment(&self) -> &Containment {
        self.0.containment.get().unwrap_or(&Containment::Open)
    }

    /// Must be called with the actual resolved dispatch kind before constructing
    /// any backend. Parent metadata alone cannot fence mutable project inputs.
    pub(crate) fn validate_project_kind(&self, kind: wlr_content::ProjectKind) -> Result<()> {
        self.containment().permits(kind)
    }

    /// The token must already have its RUN-01A signal registration installed.
    #[cfg(test)]
    pub fn connect(
        stream: UnixStream,
        ticket: Ticket,
        stop: wlr_platform::StopToken,
    ) -> Result<(Self, JoinHandle<Result<()>>)> {
        let WorkerConnection {
            control,
            wire,
            bootstrap,
        } = Self::connect_with_bootstrap(stream, ticket, stop, false, false, None, |_| Ok(()))?;
        bootstrap?;
        Ok((control, wire))
    }

    /// Initializes the launch policy before either the source or the control thread can run.
    pub(crate) fn connect_with_bootstrap<T>(
        stream: UnixStream,
        ticket: Ticket,
        stop: wlr_platform::StopToken,
        hosted: bool,
        muted: bool,
        media: Option<MediaBootstrap>,
        initialize: impl FnOnce(&Self) -> Result<T>,
    ) -> Result<WorkerConnection<T>> {
        let (control, receiver) = Self::channel(ticket, stop)?;
        control.set_controller_audio(hosted);
        control.0.desktop_mute.store(muted, Ordering::Release);
        let launch_media = media.and_then(|media| {
            let _ = control.0.media_directory.set(media.directory);
            control
                .0
                .media
                .lock()
                .expect("worker media slot poisoned")
                .pending_until = media.pending_until;
            media.update
        });
        // Register Shared member addresses before the first command can arrive.
        // Keep setup errors for the retirement receipt through the wire.
        let initialized = initialize(&control);
        let owner = control.clone();
        let (ready, bootstrap) = mpsc::channel();
        let wire = thread::Builder::new()
            .name("manager-worker-control".into())
            .spawn(move || {
                let mut loader = WireMedia::default();
                let _wake_on_exit = WakeOnWireExit(&owner.0);
                let initial = launch_media
                    .as_ref()
                    .map_or(Ok(()), |update| loader.store(&owner, update));
                // The source waits for the initial snapshot. Keep the wire alive
                // even for malformed bootstrap so finish can send retirement.
                let _ = ready.send(initial);
                let result = worker_wire_loop(stream, &owner, receiver, loader);
                if result.is_err() {
                    owner.request_source_stop();
                }
                result
            })?;
        let bootstrap = bootstrap
            .recv()
            .context("worker control ended during media bootstrap")?;
        Ok(WorkerConnection {
            control,
            wire,
            bootstrap: bootstrap.and(initialized),
        })
    }

    /// A control without a connection, for tests outside this module.
    #[cfg(test)]
    pub(crate) fn for_test(ticket: Ticket) -> (Self, mpsc::Receiver<Value>) {
        Self::channel(ticket, wlr_platform::StopToken::default()).unwrap()
    }

    /// Runs one manager command as the connection thread would.
    #[cfg(test)]
    pub(crate) fn command_for_test(&self, command: &Value) -> Result<()> {
        self.command(command)
    }

    pub(crate) fn channel(
        ticket: Ticket,
        stop: wlr_platform::StopToken,
    ) -> Result<(Self, mpsc::Receiver<Value>)> {
        let (events, receiver) = WorkerEvents::channel(16).context("creating worker wire waker")?;
        let control = Self(Arc::new(WorkerState {
            transition: Mutex::new(parking::ProcessPhase::Showing),
            transaction: Mutex::new(Arc::new(Transaction::new(ticket))),
            allow_audio: Arc::new(AtomicBool::new(false)),
            hold: wlr_platform::SurfaceHold::default(),
            park_terms: std::sync::OnceLock::new(),
            show_terms: std::sync::OnceLock::new(),
            hosted_sound: Mutex::new(None),
            commit_policy: Arc::default(),
            finished: AtomicBool::new(false),
            refused_command: std::sync::OnceLock::new(),
            exhausted: std::sync::OnceLock::new(),
            preparation_interrupted: AtomicBool::new(false),
            owned_work_started: AtomicBool::new(false),
            containment: std::sync::OnceLock::new(),
            desktop_mute: AtomicBool::new(false),
            wallpaper_volume: std::sync::atomic::AtomicU8::new(0),
            wallpaper_mute: AtomicBool::new(false),
            desktop_policy: Mutex::new(DesktopPolicy::default()),
            media_directory: std::sync::OnceLock::new(),
            media: Mutex::default(),
            media_changed: Condvar::new(),
            cleanup_clean: AtomicBool::new(true),
            run_ending: AtomicBool::new(false),
            stop,
            events,
            #[cfg(test)]
            wire_wait_probe: std::sync::OnceLock::new(),
            script_stop: Mutex::new(None),
            controller_audio: AtomicBool::new(false),
            analysis_held: AtomicBool::new(false),
            audio_detached: AtomicBool::new(false),
            group: Mutex::new(None),
            visual: Mutex::new(crate::manager_visual::State::default()),
            audio_clock: Mutex::new(crate::managed_audio::clock::MediaClock::default()),
            picture_time: AtomicU64::new(0),
            properties: Mutex::new(crate::live_properties::PropertyInbox::default()),
            stills: Mutex::default(),
            property_waker: Mutex::new(None),
            presentation_waker: Mutex::new(Weak::new()),
        }));
        Ok((control, receiver))
    }

    /// The owned script Stop descriptor is separate from protocol/result credit.
    pub fn register_script_stop(&self, generation: u64, fd: OwnedFd) -> Result<()> {
        {
            let mut wake = self
                .0
                .script_stop
                .lock()
                .expect("script Stop registration lock poisoned");
            ensure!(
                wake.is_none(),
                "previous script Stop endpoint still registered"
            );
            *wake = Some(ScriptStop { generation, fd });
        }
        if self.0.stop.is_stopped() {
            self.request_source_stop();
        }
        Ok(())
    }

    pub fn clear_script_stop(&self, generation: u64) {
        let mut wake = self
            .0
            .script_stop
            .lock()
            .expect("script Stop registration lock poisoned");
        if wake
            .as_ref()
            .is_some_and(|wake| wake.generation == generation)
        {
            *wake = None;
        }
    }

    fn request_source_stop(&self) {
        self.0.commit_policy.update(|state| state.stopped = true);
        self.0.stop.stop();
        let wake = self
            .0
            .script_stop
            .lock()
            .expect("script Stop registration lock poisoned");
        if let Some(wake) = wake.as_ref() {
            // A full wake socket is already readable. Failure is never a cleanup
            // receipt; the ordinary source owner remains responsible for reap.
            let _ = rustix::net::send(&wake.fd, b"S", crate::control_transport::SEND_NOW);
        }
    }

    /// The spacing of presented frames the platform applies now (n refresh
    /// periods after the FPS mode and a power cap), for the manager status.
    pub fn frame_interval(&self, interval: Duration) -> Result<()> {
        let nanos = u64::try_from(interval.as_nanos()).context("frame interval overflow")?;
        self.emit(json!({"event":"frame-interval","interval_ns":nanos}))
    }

    /// The measured frame rate of this process's output moved (decision
    /// `protocol/status-frame-stats`), for the manager status `frames`.
    pub fn frame_stats(&self, stats: wlr_platform::FrameStats) -> Result<()> {
        let mut event = frame_stats_value(stats);
        event["event"] = json!("frame-stats");
        self.emit(event)
    }

    /// The playback rate this process's own media clock runs at, for the
    /// manager status (`applied_playback_rate`). Not sent while the clock
    /// follows hosted sound: the manager's actor reports that rate.
    pub fn playback_rate(&self, rate: wlr_control::protocol::PlaybackRate) -> Result<()> {
        self.emit(json!({"event":"playback-rate","rate":rate.hundredths()}))
    }

    /// State of sound analysis for the manager status (decision `audio/analysis-enabled-by-default`); the
    /// caller sends it only when it changes.
    pub fn audio_analysis(&self, report: &crate::audio::AnalysisReport) -> Result<()> {
        self.emit(analysis_event(report))
    }

    /// What the status shows of the page of a web wallpaper; the caller sends each change
    /// once.
    #[cfg(target_os = "linux")]
    pub fn page_status(&self, page: &wlr_control::protocol::PageStatus) -> Result<()> {
        self.emit(json!({"event":"page-status","page":page}))
    }

    /// Reports that the prepared Video has no playback track.
    pub(crate) fn video_without_audio(&self) -> Result<()> {
        self.emit(json!({"event":"status","video_has_audio":false}))
    }

    /// The session asked for surface-local pointer input that its display
    /// cannot deliver (X11 click-through), for the manager diagnostics.
    pub fn pointer_unavailable(&self, reason: &str) -> Result<()> {
        let reason: String = reason.chars().take(64).collect();
        self.emit(json!({"event":"pointer-input","state":"unavailable","reason":reason}))
    }

    /// The desktop profile of the X11 background (desktop manager, rule,
    /// whether it holds, warnings such as covered icons), for diagnostics.
    pub fn desktop_stacking(&self, stacking: wlr_platform::DesktopStacking) -> Result<()> {
        self.emit(desktop_stacking_event(stacking))
    }

    pub fn source_degraded(&self, reason: &str, generation: u64) -> Result<()> {
        let reason: String = reason.chars().take(512).collect();
        self.emit(json!({"event":"source-degraded","sequence":self.0.transaction().sequence.load(Ordering::Acquire),"reason":reason,"generation":generation}))
    }

    pub fn script_lifecycle(&self, phase: &str, generation: u64, elapsed_ns: u64) -> Result<()> {
        ensure!(
            matches!(
                phase,
                "ready" | "fault" | "retired" | "restart" | "recovered"
            ),
            "invalid script lifecycle phase"
        );
        if phase == "ready" {
            let owner = self
                .0
                .script_stop
                .lock()
                .map_err(|_| anyhow::anyhow!("script Stop registration lock poisoned"))?;
            ensure!(
                generation != 0
                    && owner
                        .as_ref()
                        .is_some_and(|owner| owner.generation == generation),
                "stale initial script ready owner"
            );
            return self.emit(json!({"event":"script-lifecycle","sequence":self.0.transaction().sequence.load(Ordering::Acquire),"phase":phase,"generation":generation,"elapsed_ns":elapsed_ns}));
        }
        self.emit(json!({"event":"script-lifecycle","sequence":self.0.transaction().sequence.load(Ordering::Acquire),"phase":phase,"generation":generation,"elapsed_ns":elapsed_ns}))
    }

    pub fn stop_token(&self) -> wlr_platform::StopToken {
        self.0.stop.clone()
    }
    pub fn audio_permission(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.0.allow_audio)
    }
    pub fn audio_allowed(&self) -> bool {
        self.0.allow_audio.load(Ordering::Acquire)
    }

    /// See `analysis_held`: set once from the bootstrap message.
    pub fn hold_analysis(&self, held: bool) {
        self.0.analysis_held.store(held, Ordering::Release);
    }
    /// The gate a held analysis capture waits for (`permit-audio`); `None`
    /// when the capture opens with the source.
    pub(crate) fn analysis_gate(&self) -> Option<Arc<AtomicBool>> {
        self.0
            .analysis_held
            .load(Ordering::Acquire)
            .then(|| Arc::clone(&self.0.allow_audio))
    }
    pub fn set_controller_audio(&self, hosted: bool) {
        self.0.controller_audio.store(hosted, Ordering::Release);
    }
    fn wake_audio_clock(&self) {
        if let Some(hosted) = self
            .0
            .hosted_sound
            .lock()
            .expect("hosted sound slot poisoned")
            .as_ref()
        {
            hosted.wake();
        }
    }
    /// The script sound link of the current hosted sound, read at each use so
    /// that a released or replaced sound is never written to.
    pub(crate) fn sound_link(&self) -> Option<Arc<crate::managed_audio::sound_ipc::WorkerLink>> {
        self.0
            .hosted_sound
            .lock()
            .expect("hosted sound slot poisoned")
            .as_ref()
            .map(|hosted| Arc::clone(hosted.link()))
    }
    /// Starts reading the hosted sound's clock from `socket`, the endpoint of
    /// request `identity`: at launch from the bootstrap, after parking from
    /// the show. The slot is empty then: launch has had none, parking released it.
    pub(crate) fn attach_hosted_sound(
        &self,
        socket: std::os::unix::net::UnixDatagram,
        identity: crate::managed_audio::ipc::Identity,
    ) -> Result<()> {
        let hosted = audio_clock_reader::attach(socket, identity, self)?;
        *self
            .0
            .hosted_sound
            .lock()
            .expect("hosted sound slot poisoned") = hosted;
        Ok(())
    }
    /// Ends the hosted sound: the reader thread ends and the endpoint closes;
    /// whether there was one. Never called under `transition`: the reader takes it.
    pub(crate) fn release_hosted_sound(&self) -> Result<bool> {
        let hosted = self
            .0
            .hosted_sound
            .lock()
            .expect("hosted sound slot poisoned")
            .take();
        hosted
            .map(audio_clock_reader::HostedSound::finish)
            .transpose()
            .map(|finished| finished.is_some())
    }
    pub fn controller_audio(&self) -> bool {
        self.0.controller_audio.load(Ordering::Acquire)
    }
    /// Stops using the hosted sound clock for good: the manager detached the
    /// failed sound, or its clock was lost. The picture continues on local
    /// time; a sound failure never stops it (decision `groups/sound-failure-keeps-picture`).
    pub fn detach_controller_audio(&self) {
        if self.0.controller_audio.swap(false, Ordering::AcqRel) {
            self.0.audio_detached.store(true, Ordering::Release);
        }
    }
    /// A late clock command of sound that was detached: ignored.
    fn detached_audio_command(&self) -> bool {
        !self.controller_audio() && self.0.audio_detached.load(Ordering::Acquire)
    }
    /// The hosted sound clock, for the Independent and the Shared presenter
    /// alike. `None` without hosted sound, and once its clock is lost: the
    /// hosted sound is then detached for good and the picture continues on
    /// local time from its last hosted position. A sound failure never stops
    /// the picture (decision `groups/sound-failure-keeps-picture`); the manager learns of it from its audio
    /// actor.
    pub fn hosted_media_time(&self) -> Option<Duration> {
        self.hosted_media_sample(None).map(|sample| sample.position)
    }

    pub(crate) fn hosted_media_sample(
        &self,
        sample_at: Option<Instant>,
    ) -> Option<crate::managed_audio::clock::MediaTime> {
        if !self.controller_audio() {
            return None;
        }
        match self.controller_media_sample(sample_at) {
            Ok(observed) => Some(observed),
            Err(error) => {
                eprintln!(
                    "hosted sound clock lost ({error:#}); the picture continues on local time"
                );
                self.detach_controller_audio();
                None
            }
        }
    }
    /// The source clock's media time of the picture, whichever clock drives it.
    pub(crate) fn note_picture_time(&self, time: Duration) {
        let nanos = u64::try_from(time.as_nanos()).unwrap_or(u64::MAX);
        self.0.picture_time.store(nanos, Ordering::Release);
    }
    /// Where the picture shown last stands.
    pub(crate) fn picture_time(&self) -> Duration {
        Duration::from_nanos(self.0.picture_time.load(Ordering::Acquire))
    }
    /// The raw hosted clock sample. Presenters take [`Self::hosted_media_time`],
    /// which detaches a lost clock instead of failing the frame.
    #[cfg(test)]
    pub(crate) fn controller_media_time(&self) -> Result<Duration> {
        Ok(self.controller_media_sample(None)?.position)
    }

    fn controller_media_sample(
        &self,
        sample_at: Option<Instant>,
    ) -> Result<crate::managed_audio::clock::MediaTime> {
        let mut clock = self
            .0
            .audio_clock
            .lock()
            .expect("hosted media clock poisoned");
        let now = crate::managed_audio::clock::monotonic_ns()?;
        let lead = sample_at.map_or(Duration::ZERO, |at| {
            at.saturating_duration_since(Instant::now())
        });
        clock.sample_with_lead(now, lead)
    }
    pub fn visual_state(
        &self,
        binding: wlr_platform::VisualBinding,
        supported: bool,
    ) -> Result<()> {
        let mut visual = self.0.visual.lock().expect("visual control poisoned");
        // Restating the unchanged binding at a new configure sequence (decision
        // 760) is not a change, so it stays allowed after a withdrawal intent.
        ensure!(
            (!visual.fenced && visual.request.is_none())
                || (visual.binding == Some(binding) && visual.supported == supported),
            "visual state changed after withdrawal intent"
        );
        visual.binding = Some(binding);
        visual.supported = supported;
        drop(visual);
        self.emit(
            json!({"event":"visual-state","sequence":self.0.transaction().sequence.load(Ordering::Acquire),
            "supported":supported,"binding":crate::manager_visual::binding_value(binding)}),
        )
    }
    pub fn take_visual_withdrawal(&self) -> Option<wlr_platform::VisualWithdrawalRequest> {
        self.0
            .visual
            .lock()
            .expect("visual control poisoned")
            .take()
    }
    pub fn visual_fenced(&self, request: wlr_platform::VisualWithdrawalRequest) -> Result<()> {
        self.0
            .visual
            .lock()
            .expect("visual control poisoned")
            .fence(request)
    }
    pub fn visual_withdrawn(&self, receipt: wlr_platform::VisualWithdrawalReceipt) -> Result<()> {
        let visual = self.0.visual.lock().expect("visual control poisoned");
        visual.withdrawn(receipt)?;
        self.0.commit_policy.update(|state| {
            state.allowed = false;
            state.withdrawing = false;
        });
        drop(visual);
        self.emit(
            json!({"event":"visual-withdrawn","sequence":self.0.transaction().sequence.load(Ordering::Acquire),
            "receipt":crate::manager_visual::receipt_value(receipt)}),
        )
    }
    pub fn presentation_allowed(&self) -> bool {
        if let Some(group) = self
            .0
            .group
            .lock()
            .expect("group registration poisoned")
            .as_ref()
        {
            return group.any_allowed();
        }
        let policy = self.0.commit_policy.lock();
        policy.allowed && !policy.withdrawing
    }
    fn set_presentation_allowed(&self, allowed: bool) {
        let visual = self.0.visual.lock().expect("visual control poisoned");
        let allowed = allowed && !visual.fenced;
        if self.0.commit_policy.update(|state| state.allowed = allowed) {
            drop(visual);
            self.wake_presentation();
        }
    }
    pub fn needs_preparation(&self) -> bool {
        !self.0.transaction().prepared.load(Ordering::Acquire)
    }

    pub fn factory_enter(&self) -> Result<()> {
        let _transition = self
            .0
            .transition
            .lock()
            .expect("worker transition lock poisoned");
        self.0.owned_work_started.store(true, Ordering::Release);
        self.0.cleanup_clean.store(false, Ordering::Release);
        self.emit(json!({"event":"preparing-source"}))
    }

    /// The factory entered by [`Self::factory_enter`] refused the surface
    /// before a presenter existed: nothing it owned is left. What the source
    /// left behind is reported on its own ([`Self::cleanup_unconfirmed`]).
    pub(crate) fn factory_refused(&self) {
        let _transition = self
            .0
            .transition
            .lock()
            .expect("worker transition lock poisoned");
        self.0.cleanup_clean.store(true, Ordering::Release);
    }

    pub fn content_preparing(&self, preparation: ContentPreparation) -> Result<()> {
        let _transition = self
            .0
            .transition
            .lock()
            .expect("worker transition lock poisoned");
        self.0.owned_work_started.store(true, Ordering::Release);
        self.0.cleanup_clean.store(false, Ordering::Release);
        self.emit(json!({"event":"preparing-content","preflight":"scene CPU content preparation; renderer not started","preparation":preparation.wire()}))
    }

    pub fn content_retired(&self) {
        let _transition = self
            .0
            .transition
            .lock()
            .expect("worker transition lock poisoned");
        self.0.cleanup_clean.store(true, Ordering::Release);
    }

    pub fn cleanup_unconfirmed(&self, reason: &str) -> Result<()> {
        let _transition = self
            .0
            .transition
            .lock()
            .expect("worker transition lock poisoned");
        self.0.cleanup_clean.store(false, Ordering::Release);
        let reason: String = reason.chars().take(512).collect();
        self.emit(json!({"event":"cleanup-unconfirmed","error":reason}))
    }

    /// Marks native retirement as the end of this worker's run.
    pub(crate) fn mark_run_ending(&self) {
        self.0.run_ending.store(true, Ordering::Release);
    }

    pub fn native_retired(&self, clean: bool) -> Result<()> {
        let transition = self
            .0
            .transition
            .lock()
            .expect("worker transition lock poisoned");
        self.0.cleanup_clean.store(clean, Ordering::Release);
        self.0.transaction().unprepare();
        let mut visual = self.0.visual.lock().expect("visual control poisoned");
        *visual = crate::manager_visual::State::default();
        let changed = self.0.commit_policy.update(|state| {
            state.allowed = false;
            state.withdrawing = false;
        });
        drop(visual);
        if changed {
            self.wake_presentation();
        }
        // A surface withdrawn for parking waits for no output: the process
        // answers `parked` instead.
        if clean
            && *transition == parking::ProcessPhase::Showing
            && !self.0.run_ending.load(Ordering::Acquire)
            && self.0.exhausted.get().is_none()
            && !self.0.stop.is_stopped()
        {
            self.report_waiting("retained assignment; native source retired")?;
        }
        Ok(())
    }

    pub fn native_retiring(&self) {
        let _transition = self
            .0
            .transition
            .lock()
            .expect("worker transition lock poisoned");
        self.0.cleanup_clean.store(false, Ordering::Release);
        self.0.transaction().unprepare();
        self.set_presentation_allowed(false);
    }

    /// Configure/resize/recreation invalidates the previous source+geometry receipt.
    ///
    /// `restate` is the presenter's bound visual when it still describes the
    /// new geometry: it is re-sent as `visual-state` at the new sequence, so
    /// every configure sequence that keeps a binding carries it (decision `manager/worker-visual-state-per-configure`).
    /// `None` means no binding yet, or a new one the platform delivers next.
    pub fn geometry_changed(
        &self,
        restate: Option<(wlr_platform::VisualBinding, bool)>,
    ) -> Result<u64> {
        let _transition = self
            .0
            .transition
            .lock()
            .expect("worker transition lock poisoned");
        let sequence = self
            .0
            .transaction()
            .sequence
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                current.checked_add(1)
            })
            .map_err(|_| anyhow::anyhow!("worker generation exhausted"))?
            + 1;
        self.0.transaction().unprepare();
        self.set_presentation_allowed(false);
        self.emit(json!({"event":"configuring","sequence":sequence}))?;
        if let Some((binding, supported)) = restate {
            self.visual_state(binding, supported)?;
        }
        Ok(sequence)
    }

    pub fn prepared(&self, width: u32, height: u32, rgba_bytes: usize) -> Result<()> {
        let _transition = self
            .0
            .transition
            .lock()
            .expect("worker transition lock poisoned");
        RenderReceipt {
            ticket: self.0.transaction().ticket,
            width,
            height,
            rgba_bytes,
        }
        .validate()?;
        let sequence = self.0.transaction().sequence.load(Ordering::Acquire);
        self.0.transaction().prepared.store(true, Ordering::Release);
        self.wake_audio_clock();
        self.emit(json!({"event":"prepared","sequence":sequence,"width":width,
            "height":height,"rgba_bytes":rgba_bytes}))?;
        // A committed worker can recover/reconfigure itself; a new candidate
        // still needs the exact-sequence manager Activate command.
        if self.0.transaction().committed.load(Ordering::Acquire) {
            self.set_presentation_allowed(true);
        }
        Ok(())
    }

    pub fn submission_identity(&self) -> (u64, u64) {
        let _transition = self
            .0
            .transition
            .lock()
            .expect("worker transition lock poisoned");
        self.0.transaction().submission()
    }

    /// Return true only when this actual submission belongs to the current gate.
    pub fn first_present_submitted(&self, submitted: (u64, u64)) -> Result<bool> {
        let _transition = self
            .0
            .transition
            .lock()
            .expect("worker transition lock poisoned");
        if !self.0.transaction().prepared.load(Ordering::Acquire)
            || !self.0.commit_policy.lock().allowed
            || submitted != self.0.transaction().submission()
        {
            return Ok(false);
        }
        if !self.0.transaction().presented.swap(true, Ordering::AcqRel) {
            self.emit(json!({"event":"first-present-submitted",
                "sequence":submitted.0,"confirmation":submitted.1}))?;
        }
        Ok(true)
    }

    pub fn waiting(&self, preflight: &'static str) -> Result<()> {
        let _transition = self
            .0
            .transition
            .lock()
            .expect("worker transition lock poisoned");
        self.0.transaction().unprepare();
        self.set_presentation_allowed(false);
        self.report_waiting(preflight)
    }

    /// The process holds no surface and waits for its output. The caller
    /// holds the transition lock.
    fn report_waiting(&self, preflight: &'static str) -> Result<()> {
        self.emit(
            json!({"event":"waiting-for-output","source":"not-started","renderer":"not-started","preflight":preflight}),
        )
    }

    /// Retains the first exhausted resource for the terminal receipt.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn resource_exhausted(&self, limit: ResourceLimit) {
        let _ = self.0.exhausted.set(limit);
    }

    pub(crate) fn preparation_interrupted(&self) {
        self.0
            .preparation_interrupted
            .store(true, Ordering::Release);
    }

    /// How a run ended for the one who asked it to stop: a preparation cut
    /// short by the request, with everything it started gone, ended as asked
    /// (decision `manager/stop-before-ready-is-no-failure`). A refusal of the
    /// wallpaper and a cleanup in doubt stay failures.
    pub(crate) fn as_requested(&self, result: Result<()>) -> Result<()> {
        match result {
            Err(error)
                if self.0.stop.is_stopped()
                    && self.clean()
                    && (self.0.preparation_interrupted.load(Ordering::Acquire)
                        || crate::cleanup::interrupted(&error))
                    && !crate::cleanup::left_running(&error) =>
            {
                eprintln!("stopped as requested: {error:#}");
                Ok(())
            }
            result => result,
        }
    }

    fn clean(&self) -> bool {
        !self.0.owned_work_started.load(Ordering::Acquire)
            || self.0.cleanup_clean.load(Ordering::Acquire)
    }

    pub fn finish(&self, result: &Result<()>) -> Result<()> {
        let clean = self.clean();
        // The run's own failure tells more than the command it could not take
        // any more.
        let error = result
            .as_ref()
            .err()
            .map(bounded_error)
            .or_else(|| self.0.refused_command.get().cloned());
        let mut receipt = json!({"event":"retired","clean":clean,"ok":error.is_none(),
            "error":error});
        if let Some(cause) = result
            .as_ref()
            .err()
            .and_then(WorkerFailureCause::from_error)
        {
            receipt["cause"] = json!(cause);
        }
        if result.is_err()
            && let Some(limit) = self.0.exhausted.get()
        {
            receipt["exhausted"] = json!(limit);
        }
        // A Shared root whose content is unfit for sharing says so in a typed
        // field, not in the free text (decision `shared/auto-topology`, transition 7).
        if let Some(kind) = crate::manager_runtime::group_runtime::refusal_kind(result) {
            receipt["refusal"] = json!(kind);
        }
        let notification = self.emit(receipt);
        self.0.finished.store(true, Ordering::Release);
        self.0.events.waker.wake();
        notification
    }

    fn emit(&self, mut event: Value) -> Result<()> {
        event["request"] = json!(self.0.transaction().ticket.request);
        event["connection"] = json!(self.0.transaction().ticket.connection);
        self.0
            .events
            .try_send(event)
            .context("worker control queue unavailable/full")
    }

    /// Waits on the starting thread while the wire continues processing commands.
    pub(crate) fn wait_for_media(&self) -> bool {
        let state = &self.0;
        let _wake = state
            .stop
            .register_waker(std::task::Waker::from(Arc::clone(state)));
        let mut media = state.media.lock().expect("worker media slot poisoned");
        loop {
            if media.wire_closed || state.stop.is_stopped() {
                return false;
            }
            let now = Instant::now();
            media.expire_discovery(now);
            let Some(deadline) = media.pending_until else {
                return true;
            };
            // Signal handlers set the stop flag directly. Normal StopToken
            // requests wake this condvar through the registered waker.
            (media, _) = state
                .media_changed
                .wait_timeout(media, (deadline - now).min(Duration::from_millis(100)))
                .expect("worker media slot poisoned while waiting for discovery");
        }
    }

    pub(crate) fn media_since(&self, seen: u64) -> Option<Received> {
        let media = self.0.media.lock().expect("worker media slot poisoned");
        media
            .initial_stopped
            .iter()
            .chain(media.latest.iter())
            .find(|received| received.update.revision > seen)
            .cloned()
    }

    /// Takes the Web worker's startup timeout once, then samples current media.
    #[cfg(target_os = "linux")]
    pub(crate) fn web_media_since(&self, seen: u64) -> Option<Received> {
        let mut media = self.0.media.lock().expect("worker media slot poisoned");
        if let Some(stopped) = media
            .initial_stopped
            .take_if(|received| received.update.revision > seen)
        {
            // Until the manager publishes, Stopped is the current snapshot.
            media
                .latest
                .get_or_insert_with(|| Received::new(stopped.update.clone(), stopped.at));
            return Some(stopped);
        }
        media
            .latest
            .as_ref()
            .filter(|received| received.update.revision > seen)
            .cloned()
    }

    fn command(&self, command: &Value) -> Result<()> {
        let mut transition = self
            .0
            .transition
            .lock()
            .expect("worker transition lock poisoned");
        let action = command["command"]
            .as_str()
            .context("worker command missing")?;
        if action == "park" {
            return self.park(&mut transition, command);
        }
        // A parked process serves no request: only its status and stop.
        ensure!(
            *transition == parking::ProcessPhase::Showing || matches!(action, "stop" | "status"),
            "{action} for a parking or parked process"
        );
        if action == "desktop-pause" {
            return self.apply_desktop_policy(&command["policy"]);
        }
        if action == "wallpaper-sound" {
            return self.apply_wallpaper_sound(&command["sound"]);
        }
        if action == "set-property" {
            self.0
                .properties
                .lock()
                .expect("property inbox poisoned")
                .push(&command["property"])?;
            self.wake_source();
            return Ok(());
        }
        if action == "save-still" {
            let request = crate::still::StillRequest::parse(&command["still"])?;
            self.stills().ask(request);
            self.wake_source();
            return Ok(());
        }
        if action == "shared-stop-member" {
            let group = self
                .0
                .group
                .lock()
                .map_err(|_| anyhow::anyhow!("group registration poisoned"))?
                .clone()
                .context("member stop without group")?;
            return group.stop_member(
                command["output"]
                    .as_str()
                    .context("member output missing")?,
                Ticket {
                    request: command["member_request"]
                        .as_u64()
                        .context("member ticket missing")?,
                    connection: command["member_connection"]
                        .as_u64()
                        .context("member connection missing")?,
                },
                command["nonce"]
                    .as_u64()
                    .context("member stop nonce missing")?,
            );
        }
        if action == "shared-member" {
            let group = self
                .0
                .group
                .lock()
                .map_err(|_| anyhow::anyhow!("group registration poisoned"))?
                .clone()
                .context("member command without group bootstrap")?;
            let message = group_control::Message::parse(&serde_json::to_vec(&command["message"])?)?;
            if let group_control::Message::Member {
                address,
                event: group_control::MemberEvent::Detach(request),
            } = &message
            {
                group.request_detach(address, *request)?;
            }
            return group.command(message);
        }
        if action == "stop" {
            self.request_source_stop();
            return Ok(());
        }
        if action == "status" {
            return self.emit(
                json!({"event":"status","sequence":self.0.transaction().sequence.load(Ordering::Acquire),
                "prepared":self.0.transaction().prepared.load(Ordering::Acquire),
                    "presented":self.0.transaction().presented.load(Ordering::Acquire),
                    "confirmation":self.0.transaction().confirmation.load(Ordering::Acquire),
                "audio_allowed":self.0.allow_audio.load(Ordering::Acquire)}),
            );
        }
        if action == "audio-none" {
            ensure!(
                command["empty"] == true
                    && (self.controller_audio() || self.detached_audio_command()),
                "invalid empty hosted audio recipe"
            );
            // In `advance_group_candidate`'s Confirming phase, the candidate can
            // start its own sound after its members confirm their first frames.
            if self.0.transaction().presented.load(Ordering::Acquire) {
                self.detach_controller_audio();
            } else {
                self.set_controller_audio(false);
            }
            return Ok(());
        }
        if action == "audio-detach" {
            // The manager's sound of this group failed past the actor's own
            // retries: the picture keeps running on the wall clock, from the
            // last hosted position (decision `groups/sound-failure-keeps-picture`). Idempotent.
            self.detach_controller_audio();
            return Ok(());
        }
        let sequence = command["sequence"]
            .as_u64()
            .context("worker command sequence missing")?;
        ensure!(
            sequence == self.0.transaction().sequence.load(Ordering::Acquire)
                && self.0.transaction().prepared.load(Ordering::Acquire)
                && !self.0.stop.is_stopped(),
            "stale/unprepared worker activation sequence"
        );
        match action {
            "withdraw-visual" => {
                let request = crate::manager_visual::request(&command["withdrawal"])?;
                let mut visual = self.0.visual.lock().expect("visual control poisoned");
                visual.accept(request)?;
                self.0
                    .commit_policy
                    .update(|state| state.withdrawing = true);
                drop(visual);
                self.wake_presentation();
            }
            "audio-cut" => {
                if self.detached_audio_command() {
                    return Ok(());
                }
                ensure!(self.controller_audio(), "unhosted audio cut");
                self.0
                    .audio_clock
                    .lock()
                    .expect("hosted media clock poisoned")
                    .cut(&command["cut"], self.0.transaction().ticket.request)?;
            }
            "audio-draining" => {
                if self.detached_audio_command() {
                    return Ok(());
                }
                ensure!(self.controller_audio(), "unhosted audio drain");
                self.0
                    .audio_clock
                    .lock()
                    .expect("hosted media clock poisoned")
                    .draining(&command["end"], self.0.transaction().ticket.request)?;
            }
            "audio-ended" => {
                if self.detached_audio_command() {
                    return Ok(());
                }
                ensure!(self.controller_audio(), "unhosted audio end");
                self.0
                    .audio_clock
                    .lock()
                    .expect("hosted media clock poisoned")
                    .finish(&command["end"], self.0.transaction().ticket.request)?;
            }
            "activate" => {
                self.set_presentation_allowed(true);
            }
            "confirm-active" => {
                let requested = command["confirmation"]
                    .as_u64()
                    .context("confirmation identity missing")?;
                let previous = self.0.transaction().confirmation.load(Ordering::Acquire);
                ensure!(
                    requested == previous || previous.checked_add(1) == Some(requested),
                    "invalid confirmation identity"
                );
                if requested != previous {
                    ensure!(
                        self.0.transaction().presented.load(Ordering::Acquire),
                        "post-retirement confirmation before first submit"
                    );
                    self.0
                        .transaction()
                        .confirmation
                        .store(requested, Ordering::Release);
                    self.0
                        .transaction()
                        .presented
                        .store(false, Ordering::Release);
                }
            }
            "permit-audio" => {
                ensure!(
                    self.0.transaction().presented.load(Ordering::Acquire)
                        && self.0.transaction().confirmation.load(Ordering::Acquire) >= 1,
                    "audio before post-retirement native submission"
                );
                self.0
                    .transaction()
                    .committed
                    .store(true, Ordering::Release);
                self.0.allow_audio.store(true, Ordering::Release);
                self.emit(json!({"event":"audio-permitted","sequence":sequence}))?;
            }
            _ => anyhow::bail!("unknown worker control command"),
        }
        Ok(())
    }
}

fn bounded_error(error: &anyhow::Error) -> String {
    wire_reason(&error_text(error))
}

/// The reason a worker reports for its failure: complete up to this limit,
/// which every later copy (status, Store, journal) can hold.
pub(crate) fn wire_reason(reason: &str) -> String {
    const MESSAGE_BYTES: usize = 1024;
    // 2048 + 171 fits the 4096-byte frame. The receipt overhead includes both
    // u64 IDs, cause "compositor-lost", and refusal "shared-content".
    const JSON_STRING_BYTES: usize = 2048;

    let mut json_bytes = 2; // Opening and closing quotes.
    let mut end = 0;
    for (offset, ch) in reason.char_indices() {
        let char_bytes = ch.len_utf8();
        let next = offset + char_bytes;
        // Match serde_json's compact string escapes.
        json_bytes += match ch {
            '"' | '\\' | '\u{8}' | '\t' | '\n' | '\u{c}' | '\r' => 2,
            '\0'..='\u{1f}' => 6,
            _ => char_bytes,
        };
        if next > MESSAGE_BYTES || json_bytes > JSON_STRING_BYTES {
            break;
        }
        end = next;
    }
    // The mark replaces at least as many bytes as it takes.
    bounded_text(reason, end)
}

/// Finite protocol write even when a peer drains only occasional bytes.
///
/// Every attempt is a `send` with `MSG_DONTWAIT`, so the write itself never
/// waits whatever the descriptor's mode or `SO_SNDTIMEO`; a slow peer cannot
/// stall the caller beyond `deadline`. The deadline bounds only the `poll` for
/// writability after the socket buffer filled: the first attempt, and every
/// further attempt after progress or readiness, runs even when the deadline
/// has already passed (a thread preempted past a 100 ms delivery budget still
/// delivers into free buffer space). A caller for which an elapsed deadline
/// means "send nothing" checks it before calling. The stream's file status
/// flags and timeouts are left as the caller set them. Socket errors stay
/// `std::io::Error` for callers matching on their kind. Returns an error, with
/// a prefix possibly written, if the frame is incomplete at the deadline.
pub(crate) fn write_bounded(stream: &UnixStream, bytes: &[u8], deadline: Instant) -> Result<()> {
    write_bounded_with(stream, bytes, None, deadline)
}

/// [`write_bounded`] that sends `descriptor` (`SCM_RIGHTS`) with the first
/// bytes that leave: the attempt that moves at least one byte carries it, so
/// the peer collects it by reading the frame's first byte with `recvmsg`. Only
/// a frame the worker declares for descriptors keeps it (`DescriptorFrame`,
/// decision `manager/output-change-parked-processes`).
/// An attempt that moves nothing sends nothing, the descriptor included.
pub(crate) fn write_bounded_with(
    stream: &UnixStream,
    bytes: &[u8],
    mut descriptor: Option<BorrowedFd<'_>>,
    deadline: Instant,
) -> Result<()> {
    use rustix::{event, io::Errno, net};
    ensure!(
        descriptor.is_none() || !bytes.is_empty(),
        "a descriptor needs a frame to travel with"
    );
    let mut sent = 0;
    while sent < bytes.len() {
        let attempt = match descriptor {
            Some(descriptor) => send_with_descriptor(stream, &bytes[sent..], descriptor),
            None => net::send(stream, &bytes[sent..], crate::control_transport::SEND_NOW),
        };
        match attempt {
            Ok(0) => anyhow::bail!("manager peer closed during write"),
            Ok(count) => {
                sent += count;
                descriptor = None;
                continue;
            }
            Err(Errno::INTR) => continue,
            Err(Errno::AGAIN) => {}
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "manager write deadline elapsed");
        let timeout = event::Timespec {
            tv_sec: i64::try_from(remaining.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: i64::from(remaining.subsec_nanos()),
        };
        let mut ready = [event::PollFd::new(stream, event::PollFlags::OUT)];
        // Readiness, timeout and a signal all lead to the next attempt; error
        // and hang-up conditions surface there as the send's own error.
        match event::poll(&mut ready, Some(&timeout)) {
            Ok(_) | Err(Errno::INTR) => {}
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
    }
    Ok(())
}

/// One nonblocking `sendmsg` of `bytes` with `descriptor` attached.
fn send_with_descriptor(
    stream: &UnixStream,
    bytes: &[u8],
    descriptor: BorrowedFd<'_>,
) -> rustix::io::Result<usize> {
    use rustix::net;
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = net::SendAncillaryBuffer::new(&mut space);
    let rights = [descriptor];
    let pushed = control.push(net::SendAncillaryMessage::ScmRights(&rights));
    assert!(pushed, "the control buffer is sized for one descriptor");
    net::sendmsg(
        stream,
        &[std::io::IoSlice::new(bytes)],
        &mut control,
        crate::control_transport::SEND_NOW,
    )
}

/// A frame the manager may send with descriptors (`SCM_RIGHTS`) on its first
/// byte. The worker reads every frame's first byte alone with
/// [`receive_frame_start`]; only a declared frame keeps what came with it,
/// any other frame's descriptors are closed unread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DescriptorFrame {
    /// The worker's bootstrap, with the clock endpoint of hosted audio.
    Bootstrap,
    /// A show from parking, with the clock endpoint of its hosted audio.
    Show,
}

impl DescriptorFrame {
    /// The declared frame a wire command is, if any.
    fn of(command: &Value) -> Option<Self> {
        (command["command"] == "show").then_some(Self::Show)
    }

    pub(crate) fn limit(self) -> usize {
        match self {
            Self::Bootstrap => crate::manager_runtime::WORKER_BOOTSTRAP_BYTES,
            Self::Show => WORKER_COMMAND_BYTES,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Bootstrap => "bootstrap",
            Self::Show => "show",
        }
    }
}

/// Why a worker refuses the descriptors sent with a [`DescriptorFrame`]: a
/// frame whose sound the manager hosts brings exactly one, a datagram socket;
/// one without hosted sound brings none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DescriptorError {
    /// Hosted audio without its clock endpoint.
    Missing(DescriptorFrame),
    /// Hosted audio with more than one descriptor (how many arrived).
    Extra(DescriptorFrame, usize),
    /// Descriptors with a frame that hosts no audio (how many).
    Unexpected(DescriptorFrame, usize),
    /// More descriptors than the worker has room for: the kernel cut them off.
    Truncated(DescriptorFrame),
    /// The endpoint is not a datagram socket.
    NotDatagram(DescriptorFrame),
}

impl std::fmt::Display for DescriptorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(frame) => {
                write!(
                    f,
                    "hosted audio {} without its clock endpoint",
                    frame.name()
                )
            }
            Self::Extra(frame, count) => write!(
                f,
                "hosted audio {} with {count} descriptors, not one",
                frame.name()
            ),
            Self::Unexpected(frame, count) => write!(
                f,
                "{} without hosted audio carries {count} descriptors",
                frame.name()
            ),
            Self::Truncated(frame) => write!(f, "{} descriptors truncated", frame.name()),
            Self::NotDatagram(frame) => write!(
                f,
                "clock endpoint of the {} is not a datagram socket",
                frame.name()
            ),
        }
    }
}

impl std::error::Error for DescriptorError {}

/// A frame's first byte and what came with it.
pub(crate) struct FrameStart {
    pub(crate) byte: u8,
    descriptors: Vec<OwnedFd>,
    /// More descriptors came than there was room for; the kernel closed the rest.
    truncated: bool,
}

impl FrameStart {
    /// The descriptors, for a frame read as `frame`.
    pub(crate) fn descriptors(self, frame: DescriptorFrame) -> Result<Vec<OwnedFd>> {
        if self.truncated {
            return Err(DescriptorError::Truncated(frame).into());
        }
        Ok(self.descriptors)
    }
}

#[cfg(target_os = "linux")]
const RECV_DESCRIPTORS: rustix::net::RecvFlags = rustix::net::RecvFlags::CMSG_CLOEXEC;
#[cfg(not(target_os = "linux"))]
const RECV_DESCRIPTORS: rustix::net::RecvFlags = rustix::net::RecvFlags::empty();

/// Reads a frame's first byte alone, with a non-peek `recvmsg` that has room
/// for one descriptor more than any frame carries: the manager attaches them
/// to that byte, and a peek or a plain read would let the kernel drop them
/// unseen. `None`: the peer closed the stream.
pub(crate) fn receive_frame_start(
    stream: &UnixStream,
    flags: rustix::net::RecvFlags,
) -> rustix::io::Result<Option<FrameStart>> {
    use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, ReturnFlags, recvmsg};
    let mut first = [0; 1];
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let received = recvmsg(
        stream,
        &mut [std::io::IoSliceMut::new(&mut first)],
        &mut control,
        flags | RECV_DESCRIPTORS,
    )?;
    let descriptors: Vec<OwnedFd> = control
        .drain()
        .filter_map(|message| match message {
            RecvAncillaryMessage::ScmRights(rights) => Some(rights),
            _ => None,
        })
        .flatten()
        .collect();
    if received.bytes == 0 {
        return Ok(None);
    }
    // Linux marks them close-on-exec as they arrive (`RECV_DESCRIPTORS`).
    #[cfg(not(target_os = "linux"))]
    for descriptor in &descriptors {
        rustix::io::fcntl_setfd(descriptor, rustix::io::FdFlags::CLOEXEC)?;
    }
    Ok(Some(FrameStart {
        byte: first[0],
        descriptors,
        truncated: received.flags.contains(ReturnFlags::CTRUNC),
    }))
}

/// What one [`read_frame_rest`] took.
pub(crate) enum FrameRest {
    /// The newline arrived: the frame is whole, without it.
    Complete,
    /// More of the frame is still to come.
    Partial,
    /// The peer closed the stream.
    Closed,
}

/// Takes what `stream` holds of the frame whose first bytes are in `bytes`,
/// up to and including its newline and never past it: the next frame's first
/// byte, which may carry descriptors, stays for [`receive_frame_start`].
/// `limit` bounds the frame without its newline. With `RecvFlags::DONTWAIT`
/// it never waits; without, it waits as the socket's read timeout allows.
pub(crate) fn read_frame_rest(
    stream: &UnixStream,
    bytes: &mut Vec<u8>,
    limit: usize,
    flags: rustix::net::RecvFlags,
) -> std::io::Result<FrameRest> {
    use rustix::net::{RecvFlags, recv};
    let exceeded = || std::io::Error::other("manager message exceeds byte limit");
    let mut chunk = [0; 4096];
    // The rest of the frame within the limit, its newline included.
    let room = chunk
        .len()
        .min(limit.saturating_add(1).saturating_sub(bytes.len()));
    if room == 0 {
        return Err(exceeded());
    }
    let (peeked, _) = recv(stream, &mut chunk[..room], RecvFlags::PEEK | flags)?;
    if peeked == 0 {
        return Ok(FrameRest::Closed);
    }
    let end = chunk[..peeked].iter().position(|byte| *byte == b'\n');
    let take = end.map_or(peeked, |end| end + 1);
    let (taken, _) = recv(stream, &mut chunk[..take], flags)?;
    if taken != take {
        return Err(std::io::Error::other(
            "manager frame shrank between peek and read",
        ));
    }
    match end {
        Some(end) => {
            bytes.extend_from_slice(&chunk[..end]);
            Ok(FrameRest::Complete)
        }
        None if bytes.len() + take > limit => Err(exceeded()),
        None => {
            bytes.extend_from_slice(&chunk[..take]);
            Ok(FrameRest::Partial)
        }
    }
}

/// The clock endpoint `sound` announces (`controller_audio`, nonce
/// `audio_endpoint`: the bootstrap, or a show's `sound`), from the
/// descriptors that came with `frame`; `None` when the manager hosts no
/// sound. `token` is the process's launch nonce.
pub(crate) fn audio_endpoint(
    frame: DescriptorFrame,
    sound: &Value,
    token: &str,
    descriptors: Vec<OwnedFd>,
) -> Result<Option<std::os::unix::net::UnixDatagram>> {
    let count = descriptors.len();
    let hosted = sound["controller_audio"] == true;
    match (hosted, <[OwnedFd; 1]>::try_from(descriptors)) {
        (false, _) if count == 0 => Ok(None),
        (false, _) => Err(DescriptorError::Unexpected(frame, count).into()),
        (true, Ok([endpoint])) => {
            ensure!(
                sound["audio_endpoint"] == token,
                "clock {} nonce mismatch",
                frame.name()
            );
            if rustix::net::sockopt::socket_type(&endpoint)? != rustix::net::SocketType::DGRAM {
                return Err(DescriptorError::NotDatagram(frame).into());
            }
            Ok(Some(endpoint.into()))
        }
        (true, Err(_)) if count == 0 => Err(DescriptorError::Missing(frame).into()),
        (true, Err(_)) => Err(DescriptorError::Extra(frame, count).into()),
    }
}

// The media envelope can carry seven escaped text fields, two cover IDs and the
// timeline position revision (up to 41 bytes), with room to spare.
pub(crate) const WORKER_COMMAND_BYTES: usize = 4096 + 128;

impl Wake for WorkerState {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        // Pair with the waiter's predicate check so it cannot miss a stop.
        let _media = self.media.lock().expect("worker media slot poisoned");
        self.media_changed.notify_one();
    }
}

impl WireMedia {
    fn store(&mut self, control: &WorkerControl, value: &Value) -> Result<()> {
        let (mut update, at, discovery_published, current, previous) = {
            // Resolve receipt and expiry under the same lock as the waiter.
            let mut media = control.0.media.lock().expect("worker media slot poisoned");
            let at = Instant::now();
            let update = Update::parse(&value.to_string()).context("worker media update")?;
            ensure!(
                update.revision > 0,
                "worker media revision must be positive"
            );
            if update.revision <= media.wire_revision {
                eprintln!(
                    "worker media: ignoring revision {} (latest {})",
                    update.revision, media.wire_revision
                );
                return Ok(());
            }

            media.expire_discovery(at);
            let discovery_published = media.pending_until.take().is_some();
            if discovery_published {
                // Publish the discovery result before loading any cover. When
                // there's a cover to deliver later, leave room for its revision.
                media.wire_revision = update.revision;
                if update.thumbnail.is_none() && update.previous_thumbnail_id.is_none() {
                    media.latest = Some(Received::new(update, at));
                    control.0.media_changed.notify_one();
                    return Ok(());
                }
                let first = Update {
                    revision: 1,
                    snapshot: update.snapshot.clone(),
                    thumbnail: None,
                    previous_thumbnail_id: None,
                };
                media.latest = Some(Received::new(first, at));
                control.0.media_changed.notify_one();
            }
            let (current, previous) = media.latest.as_ref().map_or((None, None), |latest| {
                (latest.thumbnail.clone(), latest.previous_thumbnail.clone())
            });
            (update, at, discovery_published, current, previous)
        };

        let ids = [
            update.thumbnail.map(|thumbnail| thumbnail.id),
            update.previous_thumbnail_id,
        ];
        let [thumbnail, previous_thumbnail] = ids.map(|id| {
            let id = id?;
            [current.as_ref(), previous.as_ref()]
                .into_iter()
                .flatten()
                .find(|image| image.id == id)
                .cloned()
                .or_else(|| self.load(control, id))
        });
        // Keep failures for both requested IDs before carrying forward older failures.
        let requested_failures = [
            ids[0].filter(|_| thumbnail.is_none()),
            ids[1].filter(|_| previous_thumbnail.is_none()),
        ];
        let mut failures = requested_failures.into_iter().flatten().chain(
            self.failed_ids
                .into_iter()
                .flatten()
                .filter(|id| !ids.contains(&Some(*id))),
        );
        self.failed_ids = [failures.next(), failures.next()];
        if discovery_published && thumbnail.is_none() && previous_thumbnail.is_none() {
            return Ok(());
        }
        if thumbnail.is_none() {
            update.thumbnail = None;
        }
        if previous_thumbnail.is_none() {
            update.previous_thumbnail_id = None;
        }
        let mut snapshot = Received::new(update, at);
        snapshot.thumbnail = thumbnail;
        snapshot.previous_thumbnail = previous_thumbnail;
        let replaced = {
            let mut media = control.0.media.lock().expect("worker media slot poisoned");
            let wire_revision = snapshot.update.revision;
            snapshot.update.revision = media.delivery_revision(wire_revision)?;
            media.wire_revision = wire_revision;
            media.latest.replace(snapshot)
        };
        control.0.media_changed.notify_one();
        drop(replaced);
        Ok(())
    }

    fn load(&self, control: &WorkerControl, id: u64) -> Option<Arc<ThumbnailImage>> {
        let directory = control.0.media_directory.get()?;
        // The manager increments cover IDs and publishes them only after installation.
        if self.failed_ids.contains(&Some(id)) {
            return None;
        }
        match crate::media_source::read_thumbnail(directory, id) {
            Ok(image) => Some(Arc::new(image)),
            Err(_) => {
                eprintln!("worker media: could not load thumbnail {id}");
                None
            }
        }
    }
}

#[cfg(test)]
fn worker_wire(
    stream: UnixStream,
    control: &WorkerControl,
    receiver: mpsc::Receiver<Value>,
) -> Result<()> {
    worker_wire_loop(stream, control, receiver, WireMedia::default())
}

/// Only small bounded protocol frames cross the dedicated worker connection.
fn worker_wire_loop(
    stream: UnixStream,
    control: &WorkerControl,
    receiver: mpsc::Receiver<Value>,
    mut media: WireMedia,
) -> Result<()> {
    use rustix::{event, io::Errno};

    // The read follows readiness and never waits, so the socket has no
    // receive timeout; every source of work (an emitted event, `finish`, a
    // command, the manager closing the socket) wakes the untimed poll
    // (decision `manager/worker-wire-wakes-on-emit`).
    stream.set_nonblocking(false)?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let waker = &control.0.events.waker;
    let readable = event::PollFlags::IN | event::PollFlags::HUP | event::PollFlags::ERR;
    let mut incoming = IncomingFrame::default();
    // A command that cannot be taken ends the process, not this thread: the
    // retirement receipt still has to go out. A process that already ends by
    // itself, as one that lost its compositor, refuses the command that
    // crosses its end, and only its receipt says why it ended.
    let mut refused: Option<anyhow::Error> = None;
    loop {
        // Clear wakes before checking for work so concurrent updates can wake poll
        // (decision `manager/worker-wire-wakes-on-emit`).
        waker.drain();
        // A hold receipt wakes this thread: its answer goes out below.
        control.poll_park()?;
        let finished = control.0.finished.load(Ordering::Acquire);
        while let Ok(event) = receiver.try_recv() {
            let mut output = serde_json::to_vec(&event)?;
            ensure!(output.len() <= 4096, "worker response exceeds 4096 bytes");
            output.push(b'\n');
            let written = write_bounded(&stream, &output, Instant::now() + Duration::from_secs(5));
            if let Err(error) = written {
                return Err(refused.unwrap_or(error));
            }
        }
        if finished {
            stream.shutdown(Shutdown::Write)?;
            return refused.map_or(Ok(()), Err);
        }
        let mut ready = [
            event::PollFd::new(waker, event::PollFlags::IN),
            event::PollFd::new(&stream, event::PollFlags::IN),
        ];
        let sources = if refused.is_none() { 2 } else { 1 };
        #[cfg(test)]
        if let Some(probe) = control.0.wire_wait_probe.get() {
            let _ = probe.try_send(());
        }
        match event::poll(&mut ready[..sources], None) {
            Ok(_) if refused.is_none() && ready[1].revents().intersects(readable) => {}
            Ok(_) | Err(Errno::INTR) => continue,
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
        let taken = match incoming.read(&stream) {
            Ok(Incoming::Closed) => {
                control.request_source_stop();
                return Ok(());
            }
            Ok(Incoming::Partial) => Ok(()),
            Ok(Incoming::Frame { bytes, start }) => {
                take_command(control, &mut media, &bytes, start)
            }
            // A handled signal can interrupt the read; ending the thread would
            // close the event channel and lose the clean retirement receipt
            // (decision `manager/eintr-retry`).
            Err(error) if transient_io(&error) => Ok(()),
            Err(error) => return Err(error.into()),
        };
        if let Err(error) = taken {
            let _ = control.0.refused_command.set(bounded_error(&error));
            control.request_source_stop();
            refused = Some(error);
        }
    }
}

/// Carries out one frame of the manager.
fn take_command(
    control: &WorkerControl,
    media: &mut WireMedia,
    bytes: &[u8],
    start: FrameStart,
) -> Result<()> {
    let command: Value = serde_json::from_slice(bytes)?;
    match DescriptorFrame::of(&command) {
        Some(frame) => control.show(&command, start.descriptors(frame)?),
        // An undeclared frame's descriptors close here, unread.
        None if command["command"] == "media" => media.store(control, &command["media"]),
        None => control.command(&command),
    }
}

/// The manager frame the wire is reading. Its first byte is read alone with
/// [`receive_frame_start`], the rest up to its newline only: a read never
/// takes the next frame's first byte, which may carry descriptors.
#[derive(Default)]
struct IncomingFrame {
    start: Option<FrameStart>,
    bytes: Vec<u8>,
}

enum Incoming {
    /// The manager closed the connection.
    Closed,
    /// The frame continues in a later read.
    Partial,
    /// A whole frame without its newline, and its first byte's descriptors.
    Frame { bytes: Vec<u8>, start: FrameStart },
}

impl IncomingFrame {
    /// Reads what the stream has of the current frame; never waits.
    fn read(&mut self, stream: &UnixStream) -> std::io::Result<Incoming> {
        use rustix::net::RecvFlags;
        let start = match &self.start {
            Some(start) => start,
            None => match receive_frame_start(stream, RecvFlags::DONTWAIT)? {
                None => return Ok(Incoming::Closed),
                Some(start) => self.start.insert(start),
            },
        };
        if self.bytes.is_empty() && start.byte == b'\n' {
            return Ok(self.complete());
        }
        if self.bytes.is_empty() {
            self.bytes.push(start.byte);
        }
        match read_frame_rest(
            stream,
            &mut self.bytes,
            WORKER_COMMAND_BYTES,
            RecvFlags::DONTWAIT,
        ) {
            Ok(FrameRest::Complete) => Ok(self.complete()),
            Ok(FrameRest::Closed) => Ok(Incoming::Closed),
            // The first byte came alone: the rest is still on its way.
            Ok(FrameRest::Partial) => Ok(Incoming::Partial),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(Incoming::Partial),
            Err(error) => Err(error),
        }
    }

    fn complete(&mut self) -> Incoming {
        let frame = std::mem::take(self);
        Incoming::Frame {
            bytes: frame.bytes,
            start: frame.start.expect("a frame starts before it completes"),
        }
    }
}

/// The `audio-analysis` worker event of a report; `unavailable` carries the
/// stable `code` beside the bounded English `reason`.
pub(crate) fn analysis_event(report: &crate::audio::AnalysisReport) -> Value {
    use crate::audio::AnalysisReport;
    match report {
        AnalysisReport::Active => json!({"event":"audio-analysis","state":"active"}),
        AnalysisReport::NotNeeded => json!({"event":"audio-analysis","state":"not-needed"}),
        AnalysisReport::Unavailable { code, reason } => {
            let reason: String = reason.chars().take(512).collect();
            json!({"event":"audio-analysis","state":"unavailable","code":code,"reason":reason})
        }
    }
}

/// Socket outcomes after which the same bounded operation is simply repeated:
/// a timeout or non-blocking poll with nothing ready, or a signal handler run.
pub(crate) fn transient_io(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::Interrupted
    )
}

#[cfg(test)]
#[path = "../tests/manager/transactions.rs"]
mod tests;
#[cfg(test)]
#[path = "../tests/manager/write_bounded.rs"]
mod write_bounded_tests;

/// Largest reported rate in tenths (10 000 fps): a larger one is a defect.
const FRAME_TENTHS_MAX: u64 = 100_000;

/// The fields of a frame-rate report (decision `protocol/status-frame-stats`),
/// shared by the worker event `frame-stats` and the Shared member event of
/// the same name: `discarded_tenths` is `null` without presentation feedback.
pub(crate) fn frame_stats_value(stats: wlr_platform::FrameStats) -> Value {
    let source = match stats.source {
        wlr_platform::FrameSource::Presentation => "presentation",
        wlr_platform::FrameSource::Commit => "commit",
    };
    json!({"fps_tenths":stats.fps_tenths,"discarded_tenths":stats.discarded_tenths,"source":source})
}

/// Reads [`frame_stats_value`]; the sender is this executable, so anything
/// else is a defect.
pub(crate) fn frame_stats_from(value: &Value) -> Result<wlr_platform::FrameStats> {
    let tenths = |value: &Value| {
        value
            .as_u64()
            .filter(|tenths| *tenths <= FRAME_TENTHS_MAX)
            .and_then(|tenths| u32::try_from(tenths).ok())
            .context("frame rate must be 0..=100000 tenths")
    };
    let source = match value["source"].as_str() {
        Some("presentation") => wlr_platform::FrameSource::Presentation,
        Some("commit") => wlr_platform::FrameSource::Commit,
        _ => anyhow::bail!("frame rate source must be presentation or commit"),
    };
    let discarded = &value["discarded_tenths"];
    let discarded_tenths = if discarded.is_null() {
        None
    } else {
        Some(tenths(discarded)?)
    };
    ensure!(
        discarded_tenths.is_some() == (source == wlr_platform::FrameSource::Presentation),
        "discarded frames are reported with presentation feedback only"
    );
    Ok(wlr_platform::FrameStats {
        fps_tenths: tenths(&value["fps_tenths"])?,
        discarded_tenths,
        source,
    })
}

/// The status form of a report: frames per second to 0.1.
pub(crate) fn frame_stats_wire(
    stats: wlr_platform::FrameStats,
) -> wlr_control::protocol::FrameStats {
    let fps = |tenths: u32| f64::from(tenths) / 10.0;
    wlr_control::protocol::FrameStats {
        fps: fps(stats.fps_tenths),
        discarded_fps: stats.discarded_tenths.map(fps),
        source: match stats.source {
            wlr_platform::FrameSource::Presentation => {
                wlr_control::protocol::FrameSource::Presentation
            }
            wlr_platform::FrameSource::Commit => wlr_control::protocol::FrameSource::Commit,
        },
    }
}
