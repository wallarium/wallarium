//! Server side of the control protocol.
//!
//! * **Intake.** The accept thread hands every authenticated connection to a
//!   bounded intake thread. It checks the `hello` version and announces the
//!   supported capabilities before reading and routing the request.
//! * **Out of queue.** `status` (from the published snapshot), `list-outputs`
//!   and `inspect` run on the intake thread under a pool of
//!   [`OUT_OF_QUEUE`] permits; `subscribe` keeps the thread as a subscriber.
//!   None of them touches the dispatch loop, so they answer while it waits
//!   for an `accept`.
//! * **Queue.** Mutations run one at a time, with explicit acceptance for
//!   transactional commands (decision `protocol/bounded-connection-queue`).
//! * **Snapshot.** After every loop iteration the loop publishes a typed
//!   [`Status`] ([`Publisher`]); subscribers get it as `status-changed`,
//!   followed by the iteration's other events (`property-applied`).
//! * **Properties.** `set-property`, `select-preset`, `reset-properties`,
//!   `revert-preview` and the preview coalescing live in
//!   `manager_control_properties.rs`.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt,
    io::{self, Read},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use serde_json::{Value, json};
use wlr_control::{
    framing::{self, FrameError, FrameReader},
    protocol::{
        self, CORE_VERSION, Capability, ClientFrame, ClientHello, Contract, ErrorBody, ErrorCode,
        Event, OutputInfo, PROTOCOL_VERSION, ProblemCode, ProtocolRange, Reply, Request,
        ServerFrame, ServerHello, Status,
        core::{CoreClientFrame, CoreEvent, CoreFrame, CoreState},
    },
};

use super::{
    ApplyOrigin, Assignment, CONTROL_REQUEST_WAIT, ControlSender, MAX_BYTES, ManagerCommand,
    OutputFailures, Queued, RuntimeConfig, Server, Stage, bounded, desktop_policy, latency,
    receive_bytes_until, stop_output_worker,
};
use crate::{
    config::Durability,
    inspect_json::{self, Prepared},
    scene_admission::{ChildError, Launcher},
};

/// Server name announced in the hello.
const SERVER_NAME: &str = concat!("wallarium/", env!("CARGO_PKG_VERSION"));

/// Capabilities this manager executes. Only implemented features are listed
/// (decision `protocol/handshake-capabilities`); output events are not.
/// `fit`: Scene and Video render every mode; which kinds take it is per
/// wallpaper, in inspect `capabilities.fit` (decision `protocol/fit-capability-announced`).
const CAPABILITIES: [Capability; 16] = [
    Capability::Change,
    Capability::Status,
    Capability::Subscribe,
    Capability::ListOutputs,
    Capability::Inspect,
    Capability::SetAssignment,
    Capability::RemoveAssignment,
    Capability::SetProperty,
    Capability::SelectPreset,
    Capability::ResetProperties,
    Capability::Settings,
    Capability::Fit,
    // `playback_rate` is executed: the worker's clock, the actor's stretcher
    // and `applied_playback_rate`.
    Capability::PlaybackRate,
    Capability::AssignmentPrecondition,
    // Every accepted change ends in one terminal `transaction` event
    // (decision `protocol/transaction-terminal-event`).
    Capability::TransactionTerminal,
    // Sound belongs to the wallpaper (decision `audio/sound-belongs-to-wallpaper`).
    Capability::WallpaperAudio,
];
/// What a connection over the core can do beyond `pause` and `resume`.
const CORE_CAPABILITIES: [Capability; 3] = [
    Capability::Subscribe,
    Capability::Pictures,
    Capability::WallpaperAudio,
];

/// Concurrent connections whose hello or request is being read.
/// Beyond it a connection is closed unread so the client can retry.
const MAX_INTAKE: usize = 32;
/// Concurrent out-of-queue requests (`status`, `list-outputs`, `inspect`).
pub(super) const OUT_OF_QUEUE: usize = 4;
/// Bounds live inspect threads, whose child wait ends at the admission deadline.
/// Four allows a full [`OUT_OF_QUEUE`] pool of concurrent inspections.
const MAX_INSPECT_THREADS: usize = 4;
/// Concurrent subscribers.
pub(super) const MAX_SUBSCRIBERS: usize = 8;
/// Undelivered `status-changed` events one subscriber may hold before `lagged`.
pub(super) const SUBSCRIBER_BUFFER: usize = 16;
/// Bound on writing one frame.
const WRITE_WAIT: Duration = Duration::from_secs(5);
/// Bound on waiting for `accept` after an offer.
const ACCEPT_WAIT: Duration = Duration::from_secs(5);
/// One deadline for writing the quiesce offer and reading its accept.
pub(super) const QUIESCE_ACCEPT_WAIT: Duration = Duration::from_secs(2);
/// The final quiesce result or refusal is one small frame.
pub(super) const QUIESCE_REPLY_WAIT: Duration = Duration::from_secs(1);
/// `list-outputs` deadline.
pub(super) const LIST_OUTPUTS_WAIT: Duration = Duration::from_secs(2);
/// `inspect` deadline.
const INSPECT_WAIT: Duration = Duration::from_secs(10);
/// How often the published snapshot refreshes its unstable diagnostics.
pub(super) const DIAGNOSTICS_REFRESH: Duration = Duration::from_secs(1);
/// Diagnostics are dropped from a snapshot whose JSON would exceed this.
const SNAPSHOT_BYTES: usize = 768 * 1024;
/// Minimum time subscription writers get after the final events are queued,
/// even when the worker shutdown used up `SHUTDOWN_GRACE`.
pub(super) const SHUTDOWN_SUBSCRIPTION_DRAIN: Duration = Duration::from_millis(500);

#[path = "manager_control_properties.rs"]
pub(super) mod property_control;
pub(super) use property_control::property_applied;

#[path = "manager_control_groups.rs"]
mod shared_content;
pub(super) use shared_content::check_shared_content;

// ---------------------------------------------------------------------------
// Typed refusals carried through `anyhow`.

/// A refusal with a control protocol error code.
#[derive(Debug)]
pub(super) struct Refusal {
    code: ErrorCode,
    message: Cow<'static, str>,
    rejection: Option<protocol::RejectionCode>,
    /// Current assignment of the target carried by `conflict` (decision `protocol/assignment-precondition`).
    assignment: Option<Box<protocol::Assignment>>,
    /// Current sound of the wallpaper carried by the `conflict` of
    /// `set-wallpaper-audio` (decision `audio/sound-belongs-to-wallpaper`).
    pub(super) audio: Option<protocol::WallpaperAudio>,
}

impl Refusal {
    pub(super) fn new(code: ErrorCode, message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            code,
            message: message.into(),
            rejection: None,
            assignment: None,
            audio: None,
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refusal {}

/// The protocol code of a failed request: the outermost [`Refusal`] (as error or
/// context), else `durability-uncertain` when the store is uncertain, else
/// `internal` (an unclassified failure is a manager defect to fix).
pub(super) fn error_code(error: &anyhow::Error, uncertain: bool) -> ErrorCode {
    if let Some(refusal) = refusal(error) {
        return refusal.code;
    }
    if uncertain {
        ErrorCode::DurabilityUncertain
    } else {
        ErrorCode::Internal
    }
}

/// Classifies an error without changing an existing refusal or losing its error chain.
pub(super) fn refuse_as(code: ErrorCode, error: anyhow::Error) -> anyhow::Error {
    if refusal(&error).is_some() {
        error
    } else {
        Refusal::new(code, format!("{error:#}")).into()
    }
}

/// The outermost [`Refusal`] of `error`, as error or context.
fn refusal(error: &anyhow::Error) -> Option<&Refusal> {
    error.downcast_ref::<Refusal>().or_else(|| {
        error
            .chain()
            .find_map(|cause| cause.downcast_ref::<Refusal>())
    })
}

/// The protocol error body of a failed request (code, message, rejection reason).
pub(super) fn error_body(error: &anyhow::Error, uncertain: bool) -> ErrorBody {
    let mut body = ErrorBody::new(error_code(error, uncertain), bounded(error));
    body.rejection = refusal(error).and_then(|refusal| refusal.rejection);
    body.assignment = refusal(error).and_then(|refusal| refusal.assignment.clone());
    body.audio = refusal(error).and_then(|refusal| refusal.audio.clone().map(Box::new));
    body
}

// ---------------------------------------------------------------------------
// One control exchange.

/// Final reply shape of a queued command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReplyKind {
    /// `status` result (`pause`, `resume`, `desktop-policy`).
    Status,
    /// `accepted` result (offer-based commands).
    Accepted,
    /// `quiesced` result, sent by `serve` after the manager stopped.
    Quiesced,
    /// `property` result; `finish` reports a re-preparation transaction.
    Property,
    /// `wallpaper-audio` result of `set-wallpaper-audio`.
    WallpaperAudio,
    /// `changed` result of `change`.
    Changed,
}

impl ReplyKind {
    fn of(request: &Request) -> Self {
        match request {
            Request::Pause { .. }
            | Request::Resume { .. }
            | Request::DesktopPolicy { .. }
            | Request::SetSettings { .. } => Self::Status,
            Request::Quiesce {} => Self::Quiesced,
            Request::SetProperty { .. }
            | Request::SelectPreset { .. }
            | Request::ResetProperties { .. }
            | Request::RevertPreview { .. } => Self::Property,
            Request::SetWallpaperAudio { .. } => Self::WallpaperAudio,
            _ => Self::Accepted,
        }
    }
}

/// The other end of a connection and what it speaks: every frame is written
/// through it, so that a program outside this release is told only what the
/// core promises.
#[derive(Debug, Clone, Copy)]
pub(super) struct Peer<'a> {
    stream: &'a UnixStream,
    contract: Contract,
}

impl<'a> Peer<'a> {
    pub(super) fn new(stream: &'a UnixStream, contract: Contract) -> Self {
        Self { stream, contract }
    }

    /// A program of this release.
    pub(super) fn release(stream: &'a UnixStream) -> Self {
        Self::new(stream, Contract::PROTOCOL)
    }

    fn encode(self, frame: &ServerFrame) -> Result<Vec<u8>> {
        Ok(match self.contract {
            Contract::Protocol(_) => framing::encode_frame(frame)?,
            Contract::Core(_) => {
                let frame = anyhow::Context::context(
                    CoreFrame::of(frame),
                    "the core of the protocol has no such frame",
                )?;
                framing::encode_frame(&frame)?
            }
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct Exchange {
    id: u64,
    kind: ReplyKind,
}

/// A queued command's exchange over the control protocol, or an in-process command with no peer.
pub(super) struct ControlConn<'a> {
    exchange: Option<(Peer<'a>, Exchange)>,
    accepted_offer: Option<u64>,
    /// Enabled outputs a `set-wallpaper-audio` change applies to.
    wallpaper_outputs: Vec<String>,
    /// What a `changed` reply lists.
    change: (Vec<String>, Vec<protocol::WithoutEffect>),
    deferred_property_revisions: Option<BTreeMap<String, u64>>,
    latency_marks: Option<&'a latency::ExchangeMarks>,
}

impl<'a> ControlConn<'a> {
    fn with_kind(peer: Peer<'a>, id: u64, kind: ReplyKind) -> Self {
        Self {
            exchange: Some((peer, Exchange { id, kind })),
            accepted_offer: None,
            wallpaper_outputs: Vec::new(),
            change: Default::default(),
            deferred_property_revisions: None,
            latency_marks: None,
        }
    }

    /// A connection answering `request` with id `id`.
    #[cfg(test)]
    pub(super) fn for_request(stream: &'a UnixStream, id: u64, request: &Request) -> Self {
        Self::with_kind(Peer::release(stream), id, ReplyKind::of(request))
    }

    /// Startup restore runs the regular command path and accepts its own offers.
    pub(super) fn internal() -> Self {
        Self {
            exchange: None,
            accepted_offer: None,
            wallpaper_outputs: Vec::new(),
            change: Default::default(),
            deferred_property_revisions: None,
            latency_marks: None,
        }
    }

    /// Uses the same offer and accept while the property command finishes its live work.
    fn defer_property_reply(&self) -> Self {
        Self {
            exchange: self.exchange,
            accepted_offer: None,
            wallpaper_outputs: Vec::new(),
            change: Default::default(),
            deferred_property_revisions: Some(BTreeMap::new()),
            latency_marks: self.latency_marks,
        }
    }

    /// The enabled outputs a `set-wallpaper-audio` reply lists: none means
    /// the change was only stored.
    pub(super) fn set_wallpaper_outputs(&mut self, outputs: Vec<String>) {
        self.wallpaper_outputs = outputs;
    }

    /// The outputs a `changed` reply lists, and the keys that do nothing.
    pub(super) fn set_change(
        &mut self,
        outputs: BTreeSet<String>,
        without_effect: Vec<protocol::WithoutEffect>,
    ) {
        self.change = (outputs.into_iter().collect(), without_effect);
    }

    /// The socket and request id, including for peer checks before quiesce.
    pub(super) fn peer(&self) -> Result<(&UnixStream, u64)> {
        self.exchange
            .map(|(peer, exchange)| (peer.stream, exchange.id))
            .ok_or_else(|| anyhow::anyhow!("an internal manager request has no peer"))
    }

    /// Sends the offer and waits for its matching accept. An in-process
    /// command accepts immediately.
    pub(super) fn offer(
        &mut self,
        revision: u64,
        meaning: &str,
        stop: &wlr_platform::StopToken,
    ) -> Result<bool> {
        self.offer_until(revision, meaning, stop, None)
    }

    pub(super) fn offer_quiesce(
        &mut self,
        revision: u64,
        stop: &wlr_platform::StopToken,
    ) -> Result<bool> {
        self.offer_until(
            revision,
            "quiesce-request",
            stop,
            Some(Instant::now() + QUIESCE_ACCEPT_WAIT),
        )
    }

    fn offer_until(
        &mut self,
        revision: u64,
        meaning: &str,
        stop: &wlr_platform::StopToken,
        exchange_deadline: Option<Instant>,
    ) -> Result<bool> {
        let Some((peer, exchange)) = self.exchange else {
            if let Some(marks) = self.latency_marks {
                marks.accept(revision);
            }
            return Ok(true);
        };
        write_until(
            peer,
            &ServerFrame::Offer {
                id: exchange.id,
                offer: protocol::Offer {
                    token: revision,
                    meaning: meaning.to_owned(),
                },
            },
            exchange_deadline.unwrap_or_else(|| Instant::now() + WRITE_WAIT),
        )
        .inspect_err(|_| self.record_reply(latency::ReplyDelivery::Lost))?;
        let mut reader = FrameReader::with_limit(
            Deadline::new(
                peer.stream,
                exchange_deadline.unwrap_or_else(|| Instant::now() + ACCEPT_WAIT),
                Some(stop),
            ),
            framing::MAX_ACCEPT_FRAME_BYTES,
        );
        let accepted = matches!(
            reader.read::<ClientFrame>(),
            Ok(Some(ClientFrame::Accept { id, token })) if id == exchange.id && token == revision
        );
        self.accepted_offer = accepted.then_some(revision);
        if accepted && let Some(marks) = self.latency_marks {
            marks.accept(revision);
        }
        Ok(accepted)
    }

    /// Sends the final reply of a completed command.
    pub(super) fn finish(&mut self, server: &Server) -> Result<()> {
        self.finish_with_property_revisions(server, BTreeMap::new())
    }

    /// Intent and transaction debt are already durable. The loop runs the
    /// continuation after attempting the reply, even if the client is gone.
    pub(super) fn finish_before_worker_io(
        &mut self,
        server: &mut Server,
        work: impl FnOnce(&mut Server) -> BTreeMap<String, u64> + Send + 'static,
    ) -> Result<()> {
        if self
            .exchange
            .is_none_or(|(_, exchange)| exchange.kind == ReplyKind::Property)
        {
            // Startup has no reply; a property reply carries actual live
            // sends and needs their revisions before it can be written.
            let revisions = work(server);
            return self.finish_with_property_revisions(server, revisions);
        }
        assert!(
            server.accepted_work.is_none(),
            "the manager polls accepted work before dispatching the next command"
        );
        server.accepted_work = Some(Box::new(move |server| {
            work(server);
        }));
        self.finish(server)
    }

    /// Sends the final reply, including any live sends made by an accepted
    /// property change routed through the apply transaction.
    pub(super) fn finish_with_property_revisions(
        &mut self,
        server: &Server,
        revisions: BTreeMap<String, u64>,
    ) -> Result<()> {
        if let Some(deferred) = &mut self.deferred_property_revisions {
            *deferred = revisions;
            return Ok(());
        }
        // Execution can save launch failure or rollback after accepting the
        // intent. The reply still identifies the revision the client accepted.
        // A no-op that did not save an intent returns the existing revision.
        let revision = self
            .accepted_offer
            .filter(|offer| *offer <= server.revision)
            .unwrap_or(server.revision);
        self.finish_reply(server, revision, revisions)
    }

    fn finish_reply(
        &mut self,
        server: &Server,
        accepted_revision: u64,
        revisions: BTreeMap<String, u64>,
    ) -> Result<()> {
        let Some((peer, exchange)) = self.exchange else {
            return Ok(());
        };
        let mut status = server.wire_status(&mut WireCache::default());
        status.diagnostics = server.diagnostics();
        // Publish before replying so the next out-of-queue status sees the
        // current state.
        if let Some(hub) = &server.hub {
            hub.publish(cap_diagnostics(status.clone()));
        }
        let reply = match exchange.kind {
            ReplyKind::Status => Reply::Status(status),
            ReplyKind::Accepted | ReplyKind::Quiesced => Reply::Accepted {
                revision: accepted_revision,
                status,
            },
            ReplyKind::Property => Reply::Property {
                outcome: protocol::PropertyOutcome::Reprepared,
                revisions,
            },
            ReplyKind::Changed => {
                let (outputs, without_effect) = self.change.clone();
                Reply::Changed {
                    revision: accepted_revision,
                    outputs,
                    without_effect,
                    status,
                }
            }
            ReplyKind::WallpaperAudio => Reply::WallpaperAudio {
                revision: accepted_revision,
                applied: if self.wallpaper_outputs.is_empty() {
                    protocol::WallpaperAudioApplied::Stored
                } else {
                    protocol::WallpaperAudioApplied::Transaction
                },
                outputs: self.wallpaper_outputs.clone(),
                status,
            },
        };
        write_reply(peer, exchange.id, reply)
    }

    /// The result of a command that has replied. A client that is gone does not
    /// make it fail.
    fn delivered(&self, result: Result<()>) -> Result<()> {
        let delivery = match result {
            Err(error) if error.is::<ReplyWriteFailed>() => latency::ReplyDelivery::Lost,
            Err(error) => return Err(error),
            Ok(()) => latency::ReplyDelivery::Sent,
        };
        self.record_reply(delivery);
        Ok(())
    }

    fn record_reply(&self, delivery: latency::ReplyDelivery) {
        if let Some(marks) = self.latency_marks {
            marks.reply(delivery);
        }
    }

    /// Best-effort error reply. Returns the same code for the latency record.
    pub(super) fn fail(&mut self, error: &anyhow::Error, uncertain: bool) -> ErrorCode {
        self.fail_within(error, uncertain, WRITE_WAIT)
    }

    fn fail_within(&mut self, error: &anyhow::Error, uncertain: bool, wait: Duration) -> ErrorCode {
        // Coalesced previews also use this path. A result may already be
        // partially written, so there is no second reply on delivery failure.
        let body = error_body(error, uncertain);
        let code = body.code;
        if let Some((peer, exchange)) = self.exchange
            && !error.is::<ReplyWriteFailed>()
        {
            let frame = ServerFrame::Error {
                id: Some(exchange.id),
                error: body,
            };
            let delivery = if write_until(peer, &frame, Instant::now() + wait).is_ok() {
                latency::ReplyDelivery::Sent
            } else {
                latency::ReplyDelivery::Lost
            };
            self.record_reply(delivery);
        }
        code
    }
}

/// Final reply on a retained quiesce connection, after the manager stopped.
pub(super) fn quiesce_reply(
    stream: &UnixStream,
    id: u64,
    result: Result<Reply, ErrorBody>,
) -> Result<()> {
    let frame = match result {
        Ok(reply) => ServerFrame::Result { id, reply },
        Err(error) => ServerFrame::Error {
            id: Some(id),
            error,
        },
    };
    write_until(
        Peer::release(stream),
        &frame,
        Instant::now() + QUIESCE_REPLY_WAIT,
    )
}

/// Writes one control frame, with the newline last and a deadline for the entire frame.
fn write(peer: Peer<'_>, frame: &ServerFrame) -> Result<()> {
    write_until(peer, frame, Instant::now() + WRITE_WAIT)
}

fn write_until(peer: Peer<'_>, frame: &ServerFrame, deadline: Instant) -> Result<()> {
    crate::manager::write_bounded(peer.stream, &peer.encode(frame)?, deadline)
}

/// Marks the delivery failure of a result produced by an executed command.
#[derive(Debug)]
pub(super) struct ReplyWriteFailed;

impl fmt::Display for ReplyWriteFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("sending the command result")
    }
}

fn write_reply(peer: Peer<'_>, id: u64, reply: Reply) -> Result<()> {
    anyhow::Context::context(
        write(peer, &ServerFrame::Result { id, reply }),
        ReplyWriteFailed,
    )
}

fn write_error(peer: Peer<'_>, id: Option<u64>, error: ErrorBody) {
    let _ = write(peer, &ServerFrame::Error { id, error });
}

/// Non-blocking `busy` for a request that was not executed.
pub(super) fn refuse_busy(peer: Peer<'_>, id: u64, reason: &str) {
    refuse_now(peer, id, ErrorCode::Busy, reason);
}

fn refuse_now(peer: Peer<'_>, id: u64, code: ErrorCode, reason: &str) {
    let frame = ServerFrame::Error {
        id: Some(id),
        error: ErrorBody::new(code, reason),
    };
    if let Ok(bytes) = peer.encode(&frame) {
        let _ = rustix::net::send(peer.stream, &bytes, crate::control_transport::SEND_NOW);
    }
}

/// `terminating` for a queued request dequeued during shutdown.
pub(super) fn refuse_terminating(peer: Peer<'_>, id: u64) {
    // A queued client with a full receive buffer cannot delay worker reaping.
    refuse_now(
        peer,
        id,
        ErrorCode::Terminating,
        "manager is terminating; owned work is being retired; mutations refused",
    );
}

/// A reader that bounds the whole read to a deadline and observes a stop token.
struct Deadline<'a> {
    stream: &'a UnixStream,
    deadline: Instant,
    stop: Option<&'a wlr_platform::StopToken>,
}

impl<'a> Deadline<'a> {
    fn new(
        stream: &'a UnixStream,
        deadline: Instant,
        stop: Option<&'a wlr_platform::StopToken>,
    ) -> Self {
        Self {
            stream,
            deadline,
            stop,
        }
    }
}

impl Read for Deadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.stop.is_some_and(wlr_platform::StopToken::is_stopped) {
                return Err(io::Error::other("manager request cancelled"));
            }
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            self.stream
                .set_read_timeout(Some(remaining.min(Duration::from_millis(100))))?;
            match (&*self.stream).read(buf) {
                Ok(count) => return Ok(count),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(error),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Queued requests.

/// What the intake already read from a queued connection.
pub(super) enum Incoming {
    /// A validated mutating request.
    Request {
        id: u64,
        request: Request,
        /// What the connection speaks.
        contract: Contract,
        real_since: Instant,
    },
    /// Coalesced `set-property` previews of one output; the queued stream is
    /// a clone, the reply goes to the latest waiter in `previews`.
    Preview {
        previews: Arc<property_control::Previews>,
        ticket: u64,
    },
    /// A change of the settings, read and prepared by its connection.
    Change {
        id: u64,
        prepared: Box<super::settings::Prepared>,
        contract: Contract,
        real_since: Instant,
    },
}

impl Incoming {
    /// Refuses a request that waited too long in the queue.
    pub(super) fn refuse_busy(&self, stream: &UnixStream, reason: &str) {
        match self {
            Self::Request { id, contract, .. } | Self::Change { id, contract, .. } => {
                refuse_busy(Peer::new(stream, *contract), *id, reason);
            }
            Self::Preview { previews, ticket } => {
                if let Some(pending) = previews.take(*ticket) {
                    refuse_busy(Peer::release(&pending.stream), pending.id, reason);
                }
            }
        }
    }
}

/// A dequeued connection with what was read from it.
pub(super) struct Dispatch {
    pub(super) stream: UnixStream,
    pub(super) incoming: Incoming,
    pub(super) since: Instant,
    pub(super) dequeued: Instant,
}

impl Server {
    /// Executes one dequeued command or coalesced property preview.
    pub(super) fn dispatch(&mut self, dispatch: Dispatch, stop: &wlr_platform::StopToken) {
        self.clear_pointer_analyses();
        // A reply can observe on-disk content changes since the last snapshot.
        *self.status_reasons.get_mut() = StatusReasons::default();
        let Dispatch {
            stream,
            incoming,
            since,
            dequeued,
        } = dispatch;
        let configured = stream.set_read_timeout(Some(WRITE_WAIT)).is_ok()
            && stream.set_write_timeout(Some(WRITE_WAIT)).is_ok();
        match incoming {
            Incoming::Request {
                id,
                request,
                contract,
                ..
            } => {
                let refusal_wait = if matches!(request, Request::Quiesce {}) {
                    QUIESCE_REPLY_WAIT
                } else {
                    WRITE_WAIT
                };
                let trace = latency::Trace::new(id, request.kind(), since, dequeued);
                let conn = ControlConn::with_kind(
                    Peer::new(&stream, contract),
                    id,
                    ReplyKind::of(&request),
                );
                self.answer(configured, trace, conn, refusal_wait, |server, conn| {
                    server.handle_request(conn, request, stop)
                });
            }
            Incoming::Change {
                id,
                prepared,
                contract,
                ..
            } => {
                let trace = latency::Trace::new(id, "change", since, dequeued);
                let peer = Peer::new(&stream, contract);
                let conn = ControlConn::with_kind(peer, id, ReplyKind::Changed);
                self.answer(configured, trace, conn, WRITE_WAIT, |server, conn| {
                    let result = server.adopt(conn, *prepared, stop);
                    conn.delivered(result)
                });
            }
            Incoming::Preview { previews, ticket } if configured => {
                if let Some(pending) = previews.take(ticket) {
                    self.run_preview(pending, stop);
                }
            }
            Incoming::Preview { .. } => {}
        }
    }

    /// Runs one command of a client; its refusal is the reply.
    fn answer(
        &mut self,
        configured: bool,
        mut trace: latency::Trace,
        conn: ControlConn<'_>,
        refusal_wait: Duration,
        run: impl FnOnce(&mut Self, &mut ControlConn<'_>) -> Result<()>,
    ) {
        if !configured {
            trace.request_failed(ErrorCode::Internal);
            self.latency.finish(trace);
            return;
        }
        // A quiesce is traced up to its dispatch; its final reply after
        // shutdown is not part of the request latency.
        self.latency.executing = Some(trace);
        let marks = latency::ExchangeMarks::new(self.latency.clock.clone());
        let mut conn = ControlConn {
            latency_marks: Some(&marks),
            ..conn
        };
        let code = run(self, &mut conn)
            .err()
            .map(|error| conn.fail_within(&error, self.uncertain, refusal_wait));
        self.refresh_latency();
        let mut trace = self
            .latency
            .executing
            .take()
            .expect("dispatch owns one mutation trace through execution");
        trace.exchange(marks);
        if let Some(code) = code {
            trace.request_failed(code);
        }
        if self.accepted_work.is_some() {
            // Spawn timing still belongs to the command that saved the intent,
            // even when its reply is already sent.
            self.latency.executing = Some(trace);
        } else {
            self.latency.finish(trace);
        }
    }

    /// Executes a mutating request. A failed result write leaves the
    /// command's outcome intact.
    pub(super) fn handle_request(
        &mut self,
        conn: &mut ControlConn<'_>,
        request: Request,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        // Quiesce retains the connection for its reply after shutdown.
        let replies_now = conn.exchange.is_some() && !matches!(request, Request::Quiesce {});
        match self.execute(conn, request, stop) {
            Ok(()) if !replies_now => Ok(()),
            result => conn.delivered(result),
        }
    }

    /// Translates a mutating request into the shared command core.
    fn execute(
        &mut self,
        conn: &mut ControlConn<'_>,
        request: Request,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        // Checked first: a stale base explains any later refusal too. The
        // queue runs one command at a time, so nothing commits between this
        // check and the `accept` (decision `protocol/assignment-precondition`).
        self.check_expected_assignments(&request)?;
        let command = match request {
            Request::Apply {
                mut config,
                outputs,
            } => {
                // A set restricts `config` to its outputs: one revision for
                // all of them.
                let restricted = outputs.is_some();
                if let Some(set) = outputs {
                    if let Some(name) = set.as_slice().iter().find(|name| {
                        !config
                            .assignments
                            .iter()
                            .any(|assignment| &assignment.output == *name)
                    }) {
                        return Err(Refusal::new(
                            ErrorCode::UnknownOutput,
                            format!("no apply assignment for output {name}"),
                        )
                        .into());
                    }
                    config
                        .assignments
                        .retain(|assignment| set.contains(&assignment.output));
                }
                ManagerCommand::Apply {
                    config: serde_json::to_value(config)?,
                    outputs: None,
                    origin: ApplyOrigin::Configuration { restricted },
                    removed: BTreeSet::new(),
                    chosen: BTreeSet::new(),
                }
            }
            Request::SetAssignment {
                assignments,
                wallpapers,
                ..
            } => {
                // The listed outputs change together, in one accepted
                // revision; the others stay.
                let values = assignments
                    .iter()
                    .map(serde_json::to_value)
                    .collect::<Result<Vec<_>, _>>()?;
                let mut config = json!({"version":WIRE_VERSION,"assignments":values});
                if !wallpapers.is_empty() {
                    config["wallpapers"] = serde_json::to_value(&wallpapers)?;
                }
                ManagerCommand::Apply {
                    config,
                    outputs: None,
                    origin: ApplyOrigin::Chosen,
                    removed: BTreeSet::new(),
                    chosen: BTreeSet::new(),
                }
            }
            Request::SetWallpaperAudio {
                wallpaper,
                audio,
                expected_audio,
            } => {
                return self.set_wallpaper_audio(conn, wallpaper, &audio, expected_audio, stop);
            }
            Request::RemoveAssignment { outputs } => ManagerCommand::RemoveAssignment {
                outputs: output_set(outputs),
            },
            Request::Start { outputs } => ManagerCommand::Start {
                outputs: outputs.map(output_set),
            },
            Request::Stop { outputs } => ManagerCommand::Stop {
                outputs: outputs.map(output_set),
            },
            Request::Recover { outputs } => ManagerCommand::Recover {
                outputs: outputs.map(output_set),
            },
            Request::Pause { outputs } => ManagerCommand::Pause {
                outputs: outputs.map(output_set),
            },
            Request::Resume { outputs } => ManagerCommand::Resume {
                outputs: outputs.map(output_set),
            },
            Request::DesktopPolicy { mode } => ManagerCommand::DesktopPolicy {
                mode: match mode {
                    protocol::DesktopMode::Off => desktop_policy::Mode::Off,
                    protocol::DesktopMode::Auto => desktop_policy::Mode::Auto,
                },
            },
            Request::Quiesce {} => ManagerCommand::Quiesce,
            Request::SetSettings { manager } => return self.set_settings(conn, manager, stop),
            Request::ForgetOutput { outputs } => return self.forget_outputs(conn, &outputs, stop),
            request @ (Request::SetProperty { .. }
            | Request::SelectPreset { .. }
            | Request::ResetProperties { .. }
            | Request::RevertPreview { .. }) => return self.property_command(conn, request, stop),
            other => {
                return Err(Refusal::new(
                    ErrorCode::Internal,
                    format!("{} is not a queued command", other.kind()),
                )
                .into());
            }
        };
        self.request_with(conn, command, stop)
    }

    /// `conflict` when the client based its whole-assignment replacement on
    /// another assignment of any output of `expected_assignment` than the
    /// current desired one, compared as validated assignments (decision
    /// `protocol/assignment-precondition`). Atomic: one stale output refuses
    /// the whole request.
    fn check_expected_assignments(&self, request: &Request) -> Result<()> {
        let Some(expected) = request.expected_assignment() else {
            return Ok(());
        };
        let Request::SetAssignment { assignments, .. } = request else {
            return Ok(());
        };
        if let Some(output) = expected
            .keys()
            .find(|output| assignments.get(output).is_none())
        {
            return Err(Refusal::new(
                ErrorCode::InvalidRequest,
                format!("expected_assignment names output {output}, which assignments does not"),
            )
            .into());
        }
        for output in expected.keys() {
            let current = self.desired.get(output);
            // The expected assignment goes through the same validator as a
            // request, so defaults written out or omitted and dependencies in
            // any order compare equal; one the manager cannot store never
            // equals what it stored.
            let same = match (&expected[output], current) {
                (None, None) => true,
                (Some(expected), Some(current)) => {
                    Assignment::from_wire(expected).is_ok_and(|expected| expected == *current)
                }
                _ => false,
            };
            if !same {
                let mut refusal = Refusal::new(
                    ErrorCode::Conflict,
                    format!(
                        "the assignment of output {output} changed since the client read it; reapply the change to the current assignment in this error and send it again"
                    ),
                );
                refusal.assignment = current.map(|current| Box::new(current.to_wire()));
                return Err(refusal.into());
            }
        }
        Ok(())
    }

    /// Offers the next revision and waits for its `accept`; refuses
    /// `not-accepted` or, when shutdown began meanwhile, `terminating`.
    pub(super) fn offer_next_revision(
        &self,
        conn: &mut ControlConn<'_>,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        let offer = self
            .revision
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("manager revision exhausted"))?;
        anyhow::ensure!(
            conn.offer(
                offer,
                "accept pending intent; not a readiness or active acknowledgement",
                stop
            )?,
            Refusal::new(ErrorCode::NotAccepted, "manager intent not accepted")
        );
        anyhow::ensure!(
            !stop.is_stopped(),
            Refusal::new(
                ErrorCode::Terminating,
                "manager shutdown cancelled the request"
            )
        );
        Ok(())
    }

    /// `set-settings`: offer/accept, then the same commit as the `manager`
    /// section of an accepted `apply` (durable write, global sources
    /// re-synced). Topology and pointer changes can replace affected workers. Works with an
    /// empty desired state and next to a pending activation.
    fn set_settings(
        &mut self,
        conn: &mut ControlConn<'_>,
        manager: protocol::ManagerSettings,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        let document = json!({ "manager": manager });
        self.offer_next_revision(conn, stop)?;
        // The spare goes first when settings change; the parked processes stay
        // as far as the new settings keep them (`Server::keep_parked`).
        self.recovery.close_spare_window("manager settings changed");
        // Topology settings can replace workers; power policies apply live.
        self.commit_settings(conn, &document)
    }

    /// `forget-output` (decision `protocol/v2-without-groups`): forgets
    /// disconnected monitors and their assignments in the offered revision.
    /// One connected output refuses the whole set with
    /// `output-connected`, and one that needs recovery with
    /// `recovery-required` (as `remove-assignment`), changing nothing.
    /// A forgotten output's pending change ends with `failed` and code
    /// `superseded`, naming the offered revision in its message. A worker
    /// waiting for the monitor is stopped. Only a failed stop emits a
    /// transaction at the accepted revision. Polling drops the hidden state
    /// record once independent workers are reaped and Shared members release it.
    fn forget_outputs(
        &mut self,
        conn: &mut ControlConn<'_>,
        outputs: &protocol::OutputSet,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        for name in outputs.as_slice() {
            if self.forgetting.contains(name)
                || (!self.desired.contains_key(name)
                    && !self.state.outputs.contains_key(name)
                    && !self.seen_outputs.contains(name))
            {
                return Err(Refusal::new(
                    ErrorCode::UnknownOutput,
                    format!("no output {name} to forget"),
                )
                .into());
            }
            // The same judgement status shows as `connected`.
            if self.output_connected(name) {
                return Err(Refusal::new(
                    ErrorCode::OutputConnected,
                    format!(
                        "output {name} is connected; only a disconnected monitor can be forgotten"
                    ),
                )
                .into());
            }
            if self.output_requires_recovery(name)
                || self.quarantine.iter().any(|worker| worker.output == *name)
            {
                return Err(Refusal::new(
                    ErrorCode::RecoveryRequired,
                    format!("output {name} requires recovery before it can be forgotten"),
                )
                .into());
            }
        }
        self.offer_next_revision(conn, stop)?;
        let names: BTreeSet<String> = outputs.as_slice().iter().cloned().collect();
        let current = self.desired_edit();
        let before = (self.shared_desired.clone(), self.enabled.clone());
        self.enabled.retain(|name| !names.contains(name));
        let removed: Vec<_> = names
            .iter()
            .filter_map(|name| self.desired.remove_entry(name))
            .collect();
        // Persist also removes the forgotten members from the Shared plan.
        if let Err(error) = self.persist(None, self.runtime_active()) {
            if !self.uncertain {
                self.desired.extend(removed);
                (self.shared_desired, self.enabled) = before;
            }
            return Err(error);
        }
        let forget_revision = self.revision;
        // The intent is saved first: a registry entry left behind by a
        // failed write below only shows a monitor without an assignment.
        let mut registry_changed = false;
        for name in &names {
            registry_changed |= self.seen_outputs.forget(name);
            self.supersede_transaction(name);
            self.forget_attempts(name);
            self.rejections.forget(name);
            self.forgetting.insert(name.clone());
            for worker in self
                .candidates
                .get(name)
                .into_iter()
                .chain(self.active.get(name))
            {
                self.state.cancel_ticket(name, worker.ticket);
            }
        }
        // Independent sound can transfer to a monitor outside the forgotten set.
        let mut failures = OutputFailures::default();
        for name in &names {
            let Some(leave) = self.output_may_go_dark(name, None) else {
                continue;
            };
            self.hand_over_or_stop_output_sound(name);
            for worker in self
                .candidates
                .get_mut(name)
                .into_iter()
                .chain(self.active.get_mut(name))
            {
                stop_output_worker(worker, leave, &mut failures);
            }
        }
        failures.merge(self.stop_group_selection(&current, &names, forget_revision));
        self.track_removal(forget_revision, failures);

        if registry_changed {
            self.save_registry_after_forget();
        }
        conn.finish_reply(self, forget_revision, BTreeMap::new())
    }

    /// Saves the registry without the forgotten monitors, after their intent
    /// was handed over or saved. The command is already committed, so a
    /// failure is reported, never returned.
    pub(super) fn save_registry_after_forget(&mut self) {
        match self.seen_outputs.encode() {
            Err(error) => {
                self.report_forget_error(&error.context("saving the output registry"));
            }
            // The intent writer saves it after the intent handed over
            // before and journals a failure.
            Ok(bytes) if let Some(intent) = &self.intent => intent.save_outputs(bytes),
            // In the boot Store, keep the durability outcome for the
            // manager diagnostic.
            Ok(bytes) => match self.store.replace_outputs(&bytes) {
                Ok(Durability::Durable) => {}
                Ok(Durability::VisibleNotSynced(reason)) => {
                    self.uncertain = true;
                    self.report_forget_error(&anyhow::anyhow!(
                        "the output registry is saved but its durability is unknown: {reason}"
                    ));
                }
                Err(error) => {
                    self.report_forget_error(&error.context("saving the output registry"))
                }
            },
        }
    }

    /// Reports a failure after the intent was saved and the command was accepted.
    pub(super) fn report_forget_error(&mut self, error: &anyhow::Error) {
        eprintln!(
            "manager: forget-output at revision {}: {error:#}",
            self.revision
        );
        if !self.uncertain {
            self.last_error = Some(crate::manager::problem(
                ProblemCode::InternalError,
                &bounded(error),
            ));
        }
    }

    /// On poll after `forget-output` replies, drops the hidden state record
    /// once the output has no independent workers or Shared members holding
    /// it. Worker cleanup records its outcome there (review K0-4 of
    /// decision `protocol/v2-without-groups`). An unconfirmed cleanup keeps
    /// the record and the output reappears with `recovery_required`.
    /// The cleanup is saved separately from the accepted command.
    pub(super) fn settle_forgotten(&mut self) -> Result<()> {
        let done: Vec<String> = self
            .forgetting
            .iter()
            .filter(|name| {
                !self.active.contains_key(*name)
                    && !self.candidates.contains_key(*name)
                    && !self.output_held_by_group(name)
            })
            .cloned()
            .collect();
        let mut removed = false;
        for name in done {
            self.forgetting.remove(&name);
            let unconfirmed = self.output_requires_recovery(&name)
                || self.quarantine.iter().any(|worker| worker.output == name);
            if !unconfirmed {
                removed |= self.state.outputs.remove(&name).is_some();
            }
        }
        if removed && !self.uncertain {
            self.persist(None, self.runtime_active())?;
        }
        Ok(())
    }

    /// `remove-assignment` of a set of outputs: every output is checked
    /// before the offer (the whole set or nothing), then, after `accept`, in
    /// one revision each is stopped like `stop` and its desired and
    /// confirmed assignment is forgotten. An output of a Shared process
    /// leaves it (`Release`, review K1-2): the process keeps running for the
    /// others, which are not restarted (decision `shared/auto-topology`).
    /// Pending changes end with `failed` and code `superseded` before removal starts.
    /// Whether the assignments of `names` can go now.
    pub(super) fn check_removal(&self, names: &BTreeSet<String>) -> Result<()> {
        for name in names {
            if !self.desired.contains_key(name) {
                return Err(Refusal::new(
                    ErrorCode::UnknownOutput,
                    format!("no assignment for output {name}"),
                )
                .into());
            }
            // A wallpaper that only failed can go; a process whose end is not proven
            // still holds the output.
            if self.standing_doubt(name).is_some()
                || self.quarantine.iter().any(|worker| worker.output == *name)
            {
                return Err(Refusal::new(
                    ErrorCode::RecoveryRequired,
                    format!("output {name} requires recovery before its assignment can be removed"),
                )
                .into());
            }
        }
        Ok(())
    }

    /// Takes the confirmed assignment of each output that goes; the save that
    /// fails gives them back ([`Self::restore_confirmed`]).
    pub(super) fn take_confirmed(
        &mut self,
        names: &BTreeSet<String>,
    ) -> BTreeMap<String, Assignment> {
        let outputs = &mut self.state.outputs;
        let taken = names.iter().filter_map(|name| {
            let confirmed = outputs.get_mut(name)?.confirmed.take()?;
            Some((name.clone(), confirmed))
        });
        taken.collect()
    }

    pub(super) fn restore_confirmed(&mut self, confirmed: BTreeMap<String, Assignment>) {
        for (name, assignment) in confirmed {
            if let Some(output) = self.state.outputs.get_mut(&name) {
                output.confirmed = Some(assignment);
            }
        }
    }

    /// Stops what shows the outputs whose assignment is gone from the saved
    /// state. The processes that keep other outputs follow by the topology.
    pub(super) fn retire_removed(&mut self, names: &BTreeSet<String>) -> OutputFailures {
        let mut failures = OutputFailures::default();
        for name in names {
            self.supersede_transaction(name);
            self.forget_attempts(name);
            self.state.cancel(name);
            if let Some(worker) = self.candidates.get(name) {
                self.state.cancel_candidate(name, worker.ticket);
            }
            let Some(leave) = self.output_may_go_dark(name, None) else {
                continue;
            };
            self.hand_over_or_stop_output_sound(name);
            for worker in self
                .candidates
                .get_mut(name)
                .into_iter()
                .chain(self.active.get_mut(name))
            {
                stop_output_worker(worker, leave, &mut failures);
            }
        }
        // A candidate may already be showing while the topology still
        // addresses the running generation (decision `shared/output-owners`).
        let candidates: Vec<_> = self.group_candidates.keys().cloned().collect();
        for id in candidates {
            self.stop_group_candidate_members(&id, names, self.revision, &mut failures);
        }
        failures
    }

    pub(super) fn remove_assignments(
        &mut self,
        conn: &mut ControlConn<'_>,
        names: &BTreeSet<String>,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        self.check_removal(names)?;
        self.offer_next_revision(conn, stop)?;
        // The topology in effect before the outputs go.
        let topology = self.desired_topology();
        let previous_edit = self.desired_edit();
        let previous_shared = self.shared_desired.clone();
        let previous_enabled = self.enabled.clone();
        let mut previous = BTreeMap::new();
        for name in names {
            self.enabled.remove(name);
            if let Some(desired) = self.desired.remove(name) {
                previous.insert(name.clone(), desired);
            }
        }
        let confirmed = self.take_confirmed(names);
        // Save the reduced intent before dispatching any retirement.
        let planned = self.planned(&self.desired, &self.enabled);
        let saved = self
            .set_desired(&planned)
            .and_then(|()| self.persist(None, self.runtime_active()));
        if let Err(error) = saved {
            if !self.uncertain {
                self.shared_desired = previous_shared;
                self.enabled = previous_enabled;
                self.desired.extend(previous);
                self.restore_confirmed(confirmed);
            }
            return Err(error);
        }
        let removal_revision = self.revision;
        let mut failures = self.retire_removed(names);
        // Members of Shared processes leave them; the processes that keep
        // their outputs follow the next state.
        // Reconcile also detaches separating members outside the old plan.
        // Only a removed output whose owner failed to stop gets a new
        // transaction (decision `protocol/v2-without-groups`).
        let target = self.desired_topology();
        let actions = super::topology::diff_topology(&topology, &target);
        failures.merge(self.apply_topology_with_failures(actions));
        failures.merge(self.reconcile_removal(
            &previous_edit,
            &super::group_runtime::Intent {
                touched: names.clone(),
                again: BTreeSet::new(),
                start: false,
                asked: super::attempt::Asked::Edit,
                chosen: BTreeSet::new(),
            },
        ));
        failures.failures.retain(|name, _| names.contains(name));
        self.track_shared_removal(removal_revision, names, failures);
        conn.finish(self)
    }
}

// ---------------------------------------------------------------------------
// Typed status.

/// Caches wire conversions across status snapshots.
#[derive(Default)]
pub(super) struct WireCache {
    entries: Vec<(Assignment, protocol::Assignment)>,
}

/// The plan's reasons and inputs, shared by replies and the loop publisher.
#[derive(Default)]
pub(super) struct StatusReasons(
    Option<(
        crate::manager_runtime::topology_apply::merge::TopologyInputs,
        BTreeMap<String, protocol::SeparateReason>,
    )>,
);

impl StatusReasons {
    fn reasons(&mut self, server: &Server) -> BTreeMap<String, protocol::SeparateReason> {
        let inputs = server.topology_inputs();
        if let Some((planned, reasons)) = &self.0
            && *planned == inputs
        {
            return reasons.clone();
        }
        let reasons = server.separate_reasons();
        self.0 = Some((inputs, reasons.clone()));
        reasons
    }
}

impl WireCache {
    const LIMIT: usize = 128;

    fn wire(&mut self, assignment: &Assignment) -> protocol::Assignment {
        if let Some((_, wire)) = self.entries.iter().find(|(key, _)| key == assignment) {
            return wire.clone();
        }
        let wire = assignment.to_wire();
        if self.entries.len() >= Self::LIMIT {
            self.entries.clear();
        }
        self.entries.push((assignment.clone(), wire.clone()));
        wire
    }
}

/// Power state reported for an output in `stage`.
///
/// The policy applies only to a display process that presents or is about to:
/// a stopped, waiting, preparing or failed output has no effect to report (GUI
/// and tray would read `run` as a running wallpaper).
fn output_power(
    stage: protocol::Stage,
    decision: &super::desktop_policy::Decision,
) -> Option<protocol::PowerState> {
    matches!(
        stage,
        protocol::Stage::Prepared | protocol::Stage::Activating | protocol::Stage::Active
    )
    .then(|| power_state(decision))
}

/// Wire form of the power decision for one output.
fn power_state(decision: &super::desktop_policy::Decision) -> protocol::PowerState {
    use super::desktop_policy::Effect;
    protocol::PowerState {
        effect: match decision.effect {
            Effect::Run => protocol::PowerEffect::Run,
            Effect::Cap(_) => protocol::PowerEffect::Cap,
            Effect::Pause => protocol::PowerEffect::Pause,
        },
        cap: decision.cap(),
        reasons: decision
            .reasons
            .iter()
            .map(|reason| reason.name().to_owned())
            .collect(),
        summary: decision.summary(),
    }
}

/// Typed stage of an independent output's worker.
pub(super) fn worker_stage(stage: Option<Stage>) -> protocol::Stage {
    match stage {
        None => protocol::Stage::Stopped,
        Some(Stage::Launched | Stage::Waiting) => protocol::Stage::WaitingForOutput,
        Some(Stage::Content) => protocol::Stage::PreparingContent,
        Some(Stage::Preparing) => protocol::Stage::Preparing,
        Some(Stage::Prepared) => protocol::Stage::Prepared,
        Some(Stage::Submitted | Stage::RetiringOld | Stage::Confirming | Stage::AudioHandoff) => {
            protocol::Stage::Activating
        }
        Some(Stage::Active) => protocol::Stage::Active,
        Some(Stage::Retiring) => protocol::Stage::Retiring,
        Some(Stage::Failed) => protocol::Stage::Failed,
        Some(Stage::CleanupUnconfirmed) => protocol::Stage::RecoveryRequired,
    }
}

impl Server {
    /// Sound analysis of the independent output `name` (decision `audio/analysis-enabled-by-default`): off
    /// by its wallpaper's sound, else what its display process reported;
    /// `None` until it reports or while no process runs.
    pub(super) fn output_analysis(&self, name: &str) -> Option<protocol::AnalysisState> {
        if self.desired.contains_key(name) && !self.wallpaper_audio_of(name).analysis {
            return Some(protocol::AnalysisState::Off);
        }
        self.active
            .get(name)
            .or_else(|| self.candidates.get(name))
            .and_then(|worker| worker.analysis.clone())
    }

    /// The display process of output `name` (decision `shared/auto-topology`),
    /// from the runtime topology: its Shared process (internal group
    /// `group`, the key `Subject::Group` of the process) and the outputs
    /// that process shows now, or a process of its own. While the group's
    /// process does not run yet, its planned members stand in. A Shared
    /// process left with one output (transition 2) reads as separate.
    fn process_status(
        &self,
        name: &str,
        group: Option<&str>,
        memberships: &BTreeMap<String, String>,
        reasons: &BTreeMap<String, protocol::SeparateReason>,
    ) -> protocol::ProcessStatus {
        let separate_reason = || self.separate_reason(name, reasons);
        let Some(id) = group else {
            return protocol::ProcessStatus {
                kind: protocol::ProcessKind::Separate,
                id: protocol::ProcessId(format!("output:{name}")),
                peers: Vec::new(),
                reason: Some(separate_reason()),
                restart: self.restart_status(name),
            };
        };
        let members: BTreeSet<String> = match self.status_group_outputs(id) {
            Some(outputs) => outputs.into_iter().collect(),
            None => memberships
                .iter()
                .filter(|(_, group)| group.as_str() == id)
                .map(|(output, _)| output.clone())
                .collect(),
        };
        let peers: Vec<String> = members
            .into_iter()
            .filter(|output| output != name)
            .collect();
        let shared = !peers.is_empty();
        protocol::ProcessStatus {
            kind: if shared {
                protocol::ProcessKind::Shared
            } else {
                protocol::ProcessKind::Separate
            },
            id: protocol::ProcessId(format!("shared:{id}")),
            peers,
            reason: (!shared).then(separate_reason),
            // A process running without sound reports its silenced
            // sound as a restart record, as before.
            restart: self.restart_status(name).or_else(|| {
                self.group_audio_warning(id)
                    .and_then(|(_, restart)| restart)
            }),
        }
    }

    /// Why output `name` runs separately: `PlannedProcess::Separate::reason`
    /// of the plan in effect (`reasons`, [`Server::separate_reasons`]). A
    /// process the plan does not name separate (a Shared process left with
    /// this one output until the plan runs again) reads from the setting.
    fn separate_reason(
        &self,
        name: &str,
        reasons: &BTreeMap<String, protocol::SeparateReason>,
    ) -> protocol::SeparateReason {
        match reasons.get(name) {
            Some(reason) => reason.clone(),
            None if self.desktop.manager().shared_processes => protocol::SeparateReason::Alone,
            None => protocol::SeparateReason::Disabled,
        }
    }

    /// Whether output `name` is connected: as the live output watch
    /// reports (decision `manager/output-registry`), else as far as the
    /// manager's own processes tell — not while its assignment, its worker
    /// or its Shared member waits for it.
    pub(super) fn output_connected(&self, name: &str) -> bool {
        if let Some(connected) = self.seen_outputs.connected(name) {
            return connected;
        }
        // A Shared member's own stage tells: its member ticket may still
        // be parked for the output while the process presents.
        if let Some(waits) = self.group_member_waits(name) {
            return !waits;
        }
        // A running wallpaper whose monitor went away waits for it in
        // its active worker (review K0-4).
        !self
            .active
            .get(name)
            .or_else(|| self.candidates.get(name))
            .is_some_and(|worker| worker.stage.before_preparation())
            && !self
                .state
                .outputs
                .get(name)
                .and_then(|state| state.pending.as_ref())
                .is_some_and(crate::manager::Pending::awaits_output)
    }

    /// Typed status without diagnostics.
    pub(super) fn wire_status(&self, cache: &mut WireCache) -> Status {
        #[cfg(test)]
        {
            let count = &self.test_counts.status_builds;
            count.set(count.get() + 1);
        }
        let mut names: BTreeSet<&String> = self.desired.keys().collect();
        names.extend(self.state.outputs.keys());
        names.extend(self.seen_outputs.names());
        // A process still retiring on a forgotten output (no assignment, no
        // state) is not an output the manager knows any more.
        names.extend(
            self.active
                .keys()
                .chain(self.candidates.keys())
                .filter(|name| self.state.outputs.contains_key(*name)),
        );
        // Hide forgotten outputs while their state records await cleanup.
        names.retain(|name| !self.forgetting.contains(*name));
        // The process each output runs in: the running Shared processes
        // first (the runtime topology), then the planned ones not running
        // yet.
        let mut memberships: BTreeMap<String, String> = self
            .shared_desired
            .iter()
            .flat_map(|shared| shared.specifications())
            .flat_map(|group| {
                group.members.into_iter().filter_map(move |member| {
                    let output = member.output;
                    (!self.forgetting.contains(&output)
                        && !self.running_group_member_detached(&group.id, &output))
                    .then(|| (output, group.id.clone()))
                })
            })
            .collect();
        for id in self.groups.keys() {
            for output in self.status_group_outputs(id).unwrap_or_default() {
                memberships.insert(output, id.clone());
            }
        }
        // Why the separate outputs are separate: the plan in effect.
        let reasons = self.status_reasons.borrow_mut().reasons(self);
        let outputs = names
            .into_iter()
            .map(|name| {
                let state = self.state.outputs.get(name);
                let worker = self.candidates.get(name).or_else(|| self.active.get(name));
                let stage = if self.previous.is_some() {
                    protocol::Stage::RecoveryRequired
                } else if self.waits_for_restart(name) {
                    // The manager starts it again by itself: the output has
                    // failed and does not need `recover` (decision
                    // `groups/auto-restart-outputs-failed`).
                    protocol::Stage::Failed
                } else if self.output_requires_recovery(name) {
                    protocol::Stage::RecoveryRequired
                } else if let Some(stage) = self.group_output_wire_stage(name) {
                    stage
                } else {
                    worker_stage(worker.map(|worker| worker.stage))
                };
                let group = memberships.get(name).cloned();
                let power = self
                    .desired
                    .get(name)
                    .map(|assignment| assignment.power)
                    .unwrap_or_default();
                let decision = self.desktop.decide(name, &power);
                // The spacing on screen now: the active worker's, else the
                // candidate's while it is the only one, else its group root's
                // report for this member.
                let applied = self
                    .active
                    .get(name)
                    .or_else(|| self.candidates.get(name))
                    .and_then(|worker| worker.applied_interval)
                    .or_else(|| self.group_member_interval(name))
                    .filter(|interval| !interval.is_zero());
                // Rejections are kept per output, whatever process it runs
                // in (decision `protocol/v2-without-groups`).
                let connected = self.output_connected(name);
                let seen = self.seen_outputs.get(name);
                let process = (connected && self.desired.contains_key(name))
                    .then(|| self.process_status(name, group.as_deref(), &memberships, &reasons));
                // A process that may still be there is the current barrier;
                // once it is gone, the restart status describes recovery.
                let recovery = self
                    .standing_doubt(name)
                    .filter(|_| self.previous.is_none())
                    .map(|doubt| doubt.problem.clone())
                    .filter(|problem| problem.code == ProblemCode::CleanupUnconfirmed)
                    .or_else(|| self.recovery_requirement(name).cloned());
                protocol::OutputStatus {
                    last_rejected: self.rejections.wire(name),
                    name: name.clone(),
                    connected,
                    // The last facts the compositor reported, kept while
                    // the monitor is away.
                    make: seen.and_then(|seen| seen.make.clone()),
                    model: seen.and_then(|seen| seen.model.clone()),
                    description: seen.and_then(|seen| seen.description.clone()),
                    physical: seen.and_then(|seen| seen.physical),
                    refresh_mhz: seen.and_then(|seen| seen.refresh_mhz),
                    stage,
                    enabled: self.enabled.contains(name),
                    paused: protocol::PauseState {
                        manual: self.desktop.manual_paused(name),
                        automatic: self.desktop.automatic_paused(name, &power),
                    },
                    wallpaper: None,
                    absent: None,
                    confirmed: state
                        .and_then(|state| state.confirmed.as_ref())
                        .map(|assignment| cache.wire(assignment)),
                    desired: self
                        .desired
                        .get(name)
                        .map(|assignment| cache.wire(assignment)),
                    // A Shared process's failure or silenced sound shows on
                    // each of its outputs (the former `groups[].error`); an
                    // independent output's silenced sound shows the same way.
                    last_failure: match group.as_deref() {
                        Some(id) => self.group_warning(id),
                        None => self.output_audio_warning(name),
                    }
                    .or_else(|| state.and_then(|state| state.last_failure.clone())),
                    recovery,
                    generation: worker
                        .map(|worker| worker.ticket.request)
                        .or_else(|| group.as_deref().and_then(|id| self.group_generation(id))),
                    // A group candidate preparing on this output overlays the
                    // running generation's stage (decision `shared/group-make-before-break`).
                    transition: self
                        .output_transition(name)
                        .or_else(|| self.output_candidate_transition(name))
                        .or_else(|| {
                            group.as_deref().and_then(|id| {
                                self.group_transition(id)
                                    .or_else(|| self.group_candidate_transition(id))
                            })
                        }),
                    audio: self.output_audio_status(name),
                    page: self.output_page_status(name),
                    process,
                    power: output_power(stage, &decision),
                    applied_interval_ms: applied.map(|interval| interval.as_secs_f64() * 1000.0),
                    applied_hz: applied.map(|interval| 1.0 / interval.as_secs_f64()),
                    // The desktop profile of the process on screen (on X11 it
                    // reports its own, under KWin the manager holds it); none
                    // once the process failed or is absent.
                    desktop: (!matches!(
                        stage,
                        protocol::Stage::Stopped
                            | protocol::Stage::Failed
                            | protocol::Stage::RecoveryRequired
                    ))
                    .then(|| {
                        self.active
                            .get(name)
                            .or_else(|| self.candidates.get(name))
                            .and_then(|worker| worker.desktop_stacking.clone())
                            .or_else(|| self.signals.stacking(name))
                    })
                    .flatten(),
                    applied_playback_rate: self.output_playback_rate(name),
                    // Measured on this output, also in a Shared process.
                    frames: self
                        .active
                        .get(name)
                        .or_else(|| self.candidates.get(name))
                        .and_then(|worker| worker.frame_stats)
                        .or_else(|| self.group_member_frame_stats(name))
                        .map(crate::manager::frame_stats_wire),
                    parked: self.recovery.parked_wire(name),
                }
            })
            .collect();
        let mut status = Status {
            revision: self.revision,
            durability_unknown: self.uncertain,
            previous_owner_unconfirmed: self.previous.is_some(),
            last_error: self.last_error.clone(),
            desktop_policy: protocol::DesktopPolicyStatus {
                mode: match self.desktop.mode {
                    super::desktop_policy::Mode::Off => protocol::DesktopMode::Off,
                    super::desktop_policy::Mode::Auto => protocol::DesktopMode::Auto,
                },
            },
            outputs,
            wallpapers: self.wallpaper_statuses(),
            settings: serde_json::from_value(self.desktop.manager().value()).unwrap_or_default(),
            config: self.settings.as_ref().map(|desk| desk.status()),
            installation: self.installation.status(),
            diagnostics: None,
        };
        if let Some(desk) = &self.settings {
            desk.name_wallpapers(&mut status);
        }
        status
    }

    /// Unstable internal diagnostic details.
    pub(super) fn diagnostics(&self) -> Option<Value> {
        self.status().ok()
    }
}

/// Publishes a snapshot after every dispatch-loop iteration.
pub(super) struct Publisher {
    hub: Arc<Hub>,
    cache: WireCache,
    last_core: Option<Status>,
    diagnostics_at: Option<Instant>,
}

impl Publisher {
    pub(super) fn new(hub: Arc<Hub>) -> Self {
        Self {
            hub,
            cache: WireCache::default(),
            last_core: None,
            diagnostics_at: None,
        }
    }

    /// Builds the typed status and publishes it if it changed, then the
    /// server's pending events. Diagnostics are refreshed with every typed
    /// change and at most once per second otherwise.
    pub(super) fn publish(&mut self, server: &mut Server) {
        // Owed changes the loop has meanwhile shown live end before the
        // snapshot (decision `protocol/transaction-terminal-event`).
        server.settle_transactions();
        self.publish_status(server);
        for event in server.events.pending.drain(..) {
            self.hub.emit(event);
        }
        self.hub.show(server.pictures.shown());
    }

    pub(super) fn close(&mut self, server: &mut Server) {
        self.publish(server);
        self.hub
            .close_all(std::mem::take(&mut server.events.shutdown_transactions));
    }

    fn publish_status(&mut self, server: &Server) {
        let core = server.wire_status(&mut self.cache);
        let stale = self
            .diagnostics_at
            .is_none_or(|at| at.elapsed() >= DIAGNOSTICS_REFRESH);
        if self.last_core.as_ref() == Some(&core) && !stale {
            return;
        }
        let status = with_diagnostics(core.clone(), server);
        self.last_core = Some(core);
        self.diagnostics_at = Some(Instant::now());
        self.hub.publish(status);
    }
}

/// The complete snapshot as the Hub serves it: `core` plus diagnostics when
/// they fit in [`SNAPSHOT_BYTES`].
fn with_diagnostics(mut status: Status, server: &Server) -> Status {
    status.diagnostics = server.diagnostics();
    cap_diagnostics(status)
}

fn cap_diagnostics(mut status: Status) -> Status {
    if status.diagnostics.is_some()
        && serde_json::to_vec(&status).map_or(true, |bytes| bytes.len() > SNAPSHOT_BYTES)
    {
        status.diagnostics = None;
    }
    status
}

/// The Hub's first snapshot, built like every published one so that the first
/// `status` equals the next one when nothing changed in between.
pub(super) fn initial_snapshot(server: &Server) -> Status {
    with_diagnostics(server.wire_status(&mut WireCache::default()), server)
}

/// Subscription events waiting to be published.
#[derive(Debug, Default)]
pub(super) struct Outbox {
    /// Ordinary events since the last publication. A full queue drops the oldest.
    pending: VecDeque<Event>,
    /// At most one interrupted presentation per output, held until the hub closes.
    pub(super) shutdown_transactions: Vec<Event>,
}

impl Outbox {
    const LIMIT: usize = 64;

    /// The queued events, oldest first (tests).
    #[cfg(test)]
    pub(super) fn iter(&self) -> impl Iterator<Item = &Event> {
        self.pending.iter().chain(&self.shutdown_transactions)
    }
}

impl Server {
    /// Queues `event` for subscribers; published after this loop iteration.
    pub(super) fn emit(&mut self, event: Event) {
        let outbox = &mut self.events.pending;
        if outbox.len() >= Outbox::LIMIT {
            outbox.pop_front();
        }
        outbox.push_back(event);
    }
}

// ---------------------------------------------------------------------------
// Snapshot hub and subscribers.

/// The published snapshot and the subscribers that follow it.
pub(super) struct Hub {
    state: Mutex<HubState>,
    drained: Condvar,
}

struct HubState {
    seq: u64,
    latest: Arc<Status>,
    /// The `wallpaper-shown` event in force for each output.
    shown: BTreeMap<String, Arc<Event>>,
    /// Subscriptions that ever asked for pictures.
    pictures_asked: u64,
    subscribers: Vec<Arc<Subscriber>>,
    closed: bool,
}

struct Subscriber {
    queue: Mutex<Pending>,
    /// Raised with every queued event and at the close.
    ready: crate::wake::Waker,
    /// It asked for `wallpaper-shown`.
    pictures: bool,
}

#[derive(Default)]
struct Pending {
    events: VecDeque<HubItem>,
    lagged: bool,
    closed: bool,
}

/// One undelivered subscription event.
enum HubItem {
    Changed(u64, Arc<Status>),
    Other(Arc<Event>),
}

/// What a subscriber writes next.
enum Next {
    Event(HubItem),
    Lagged,
    Idle,
    Closed,
}

impl Hub {
    pub(super) fn new(initial: Status) -> Self {
        Self {
            state: Mutex::new(HubState {
                seq: 1,
                latest: Arc::new(initial),
                shown: BTreeMap::new(),
                pictures_asked: 0,
                subscribers: Vec::new(),
                closed: false,
            }),
            drained: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HubState> {
        self.state
            .lock()
            .expect("snapshot hub holders never panic while holding the lock")
    }

    /// The latest snapshot and its sequence number.
    pub(super) fn latest(&self) -> (u64, Arc<Status>) {
        let state = self.lock();
        (state.seq, Arc::clone(&state.latest))
    }

    /// Publishes `status` if it differs from the latest. Never blocks on a
    /// subscriber: a full subscriber buffer is dropped and marked lagged.
    pub(super) fn publish(&self, status: Status) -> bool {
        let mut state = self.lock();
        if *state.latest == status {
            return false;
        }
        state.seq += 1;
        state.latest = Arc::new(status);
        let (seq, latest) = (state.seq, Arc::clone(&state.latest));
        Self::deliver(&state, |_| Some(HubItem::Changed(seq, Arc::clone(&latest))));
        true
    }

    /// Sends a non-status event to every subscriber, with the same buffer
    /// bound and `lagged` rule as status changes.
    pub(super) fn emit(&self, event: Event) {
        let state = self.lock();
        let event = Arc::new(event);
        Self::deliver(&state, |_| Some(HubItem::Other(Arc::clone(&event))));
    }

    /// While anybody wants pictures of the wallpapers: how many subscriptions
    /// have asked for them so far, so that a new one is noticed.
    pub(super) fn pictures_asked(&self) -> Option<u64> {
        let state = self.lock();
        let wanted = state.subscribers.iter().any(|known| known.pictures);
        wanted.then_some(state.pictures_asked)
    }

    /// Takes the pictures in force; those that are new go to the subscribers
    /// that asked for them.
    pub(super) fn show(&self, shown: BTreeMap<String, Event>) {
        let mut state = self.lock();
        state.shown.retain(|output, _| shown.contains_key(output));
        for (output, event) in shown {
            if state.shown.get(&output).is_some_and(|old| **old == event) {
                continue;
            }
            let event = Arc::new(event);
            state.shown.insert(output, Arc::clone(&event));
            Self::deliver(&state, |subscriber| {
                subscriber
                    .pictures
                    .then(|| HubItem::Other(Arc::clone(&event)))
            });
        }
    }

    fn deliver(state: &HubState, event: impl Fn(&Subscriber) -> Option<HubItem>) {
        if state.closed {
            return;
        }
        for subscriber in &state.subscribers {
            let Some(event) = event(subscriber) else {
                continue;
            };
            let mut pending = subscriber.lock();
            if pending.lagged {
                // The writer sends a fresh snapshot after `lagged` anyway.
            } else if pending.events.len() >= SUBSCRIBER_BUFFER {
                pending.events.clear();
                pending.lagged = true;
            } else {
                pending.events.push_back(event);
            }
            subscriber.ready.wake();
        }
    }

    /// Registers a subscriber while the hub is open and has room.
    pub(super) fn subscribe(self: &Arc<Self>, pictures: bool) -> Result<Subscription, ErrorBody> {
        let mut state = self.lock();
        if state.closed {
            return Err(ErrorBody::new(
                ErrorCode::Terminating,
                "manager is terminating",
            ));
        }
        if state.subscribers.len() >= MAX_SUBSCRIBERS {
            return Err(ErrorBody::new(
                ErrorCode::Busy,
                "manager busy: subscriber limit reached",
            ));
        }
        let ready = crate::wake::Waker::new()
            .map_err(|error| ErrorBody::new(ErrorCode::Internal, error.to_string()))?;
        let subscriber = Arc::new(Subscriber {
            queue: Mutex::new(Pending::default()),
            ready,
            pictures,
        });
        state.subscribers.push(Arc::clone(&subscriber));
        state.pictures_asked += u64::from(pictures);
        Ok(Subscription {
            hub: Arc::clone(self),
            subscriber,
            initial: state.current(pictures),
            last_status_seq: state.seq,
        })
    }

    /// Queues the interrupted transactions after ordinary events, then seals
    /// the queues for draining. A shutdown batch can exceed the normal lag
    /// threshold even for a subscriber that had caught up before shutdown.
    fn close_all(&self, transactions: Vec<Event>) {
        let transactions: Vec<_> = transactions.into_iter().map(Arc::new).collect();
        let mut state = self.lock();
        state.closed = true;
        for subscriber in &state.subscribers {
            let mut pending = subscriber.lock();
            pending.events.extend(
                transactions
                    .iter()
                    .map(|event| HubItem::Other(Arc::clone(event))),
            );
            pending.closed = true;
            subscriber.ready.wake();
        }
    }

    /// Waits for writers to leave within the remaining graceful shutdown window.
    /// The hub and subscriber mutexes protect only in-memory queues. Writers
    /// release them before socket I/O, so reacquiring the hub cannot wait on a peer.
    pub(super) fn wait_for_subscribers(
        &self,
        deadline: Instant,
        urgent: &wlr_platform::StopToken,
    ) -> Result<()> {
        let (state, _) = crate::termination::wait_until_urgent(
            &self.drained,
            self.lock(),
            deadline,
            urgent,
            |state| state.subscribers.is_empty(),
        );
        // Intake threads own the writers and are already detached. Any still
        // draining here can finish on their own or be ended by process exit.
        // Subscribers own no wallpaper resources, so a slow reader (a tray
        // that does not read) is reported but does not make the stop unclean.
        if !state.subscribers.is_empty() {
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr(),
                "manager shutdown: {} subscriber writers still draining at the deadline",
                state.subscribers.len()
            );
        }
        Ok(())
    }
}

/// The whole current state for one subscriber.
struct Current {
    seq: u64,
    status: Arc<Status>,
    /// Its `wallpaper-shown` events; empty unless it asked for them.
    shown: Vec<Arc<Event>>,
}

impl HubState {
    fn current(&self, pictures: bool) -> Current {
        Current {
            seq: self.seq,
            status: Arc::clone(&self.latest),
            shown: if pictures {
                self.shown.values().cloned().collect()
            } else {
                Vec::new()
            },
        }
    }
}

impl Current {
    fn events(&self) -> impl Iterator<Item = Event> {
        std::iter::once(Event::Snapshot {
            seq: self.seq,
            status: Status::clone(&self.status),
        })
        .chain(self.shown.iter().map(|event| Event::clone(event)))
    }
}

impl Subscriber {
    fn lock(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.queue
            .lock()
            .expect("subscriber queue holders never panic while holding the lock")
    }
}

pub(super) struct Subscription {
    hub: Arc<Hub>,
    subscriber: Arc<Subscriber>,
    initial: Current,
    last_status_seq: u64,
}

impl Subscription {
    fn resync(&mut self) -> Current {
        let current = self.hub.lock().current(self.subscriber.pictures);
        self.last_status_seq = current.seq;
        current
    }

    /// The next thing to write, without waiting.
    fn next(&mut self) -> Next {
        let mut pending = self.subscriber.lock();
        // The lagged snapshot is taken after clearing the queue, so changes
        // queued in the meantime can already be in the snapshot.
        while !pending.lagged
            && matches!(
                pending.events.front(),
                Some(HubItem::Changed(seq, _)) if *seq <= self.last_status_seq
            )
        {
            let _ = pending.events.pop_front();
        }
        if pending.lagged {
            pending.lagged = false;
            // A closed queue holds the final shutdown batch after the lag.
            if !pending.closed {
                pending.events.clear();
            }
            Next::Lagged
        } else if let Some(event) = pending.events.pop_front() {
            if let HubItem::Changed(seq, _) = &event {
                self.last_status_seq = *seq;
            }
            Next::Event(event)
        } else if pending.closed {
            Next::Closed
        } else {
            Next::Idle
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.hub
            .lock()
            .subscribers
            .retain(|subscriber| !Arc::ptr_eq(subscriber, &self.subscriber));
        self.hub.drained.notify_one();
    }
}

// ---------------------------------------------------------------------------
// Intake and out-of-queue service.

/// Lists desktop outputs within a deadline.
pub(super) type Lister = Box<dyn Fn(Duration) -> Result<Vec<OutputInfo>, ErrorBody> + Send + Sync>;

/// A counted permit released on drop.
struct Permit(Arc<AtomicUsize>);

impl Permit {
    fn acquire(counter: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        counter
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < limit).then_some(count + 1)
            })
            .ok()
            .map(|_| Self(Arc::clone(counter)))
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Shared state of the intake threads.
pub(super) struct Front {
    hub: Arc<Hub>,
    lister: Lister,
    admission: Launcher,
    intake: Arc<AtomicUsize>,
    pool: Arc<AtomicUsize>,
    inspect_threads: Arc<AtomicUsize>,
    terminating: AtomicBool,
    stop: wlr_platform::StopToken,
    previews: Arc<property_control::Previews>,
    pub(super) clock: latency::Clock,
    settings: Option<Arc<super::settings::Desk>>,
}

impl Front {
    pub(super) fn new(
        hub: Arc<Hub>,
        lister: Lister,
        admission: Launcher,
        stop: wlr_platform::StopToken,
        clock: latency::Clock,
        settings: Option<Arc<super::settings::Desk>>,
    ) -> Self {
        Self {
            settings,
            hub,
            lister,
            admission,
            intake: Arc::new(AtomicUsize::new(0)),
            pool: Arc::new(AtomicUsize::new(0)),
            inspect_threads: Arc::new(AtomicUsize::new(0)),
            terminating: AtomicBool::new(false),
            stop,
            previews: Arc::new(property_control::Previews::default()),
            clock,
        }
    }

    /// From now on mutating requests are refused with `terminating`.
    pub(super) fn set_terminating(&self) {
        self.terminating.store(true, Ordering::Release);
    }

    /// Hands an accepted connection to an intake thread, or closes it unread
    /// when [`MAX_INTAKE`] connections are already being read.
    pub(super) fn admit(self: &Arc<Self>, stream: UnixStream, queue: &ControlSender) {
        let Some(permit) = Permit::acquire(&self.intake, MAX_INTAKE) else {
            return;
        };
        let front = Arc::clone(self);
        let queue = queue.clone();
        // A failed spawn drops the connection unread, which clients retry.
        let _ = thread::Builder::new()
            .name("manager-intake".into())
            .spawn(move || front.intake(stream, &queue, permit));
    }

    fn intake(&self, mut stream: UnixStream, queue: &ControlSender, permit: Permit) {
        if stream.set_write_timeout(Some(WRITE_WAIT)).is_err() {
            return;
        }
        let bytes = match receive_bytes_until(
            &mut stream,
            MAX_BYTES,
            Instant::now() + CONTROL_REQUEST_WAIT,
            Some(&self.stop),
        ) {
            Ok(bytes) => bytes,
            Err(error) => {
                write_error(
                    Peer::release(&stream),
                    None,
                    ErrorBody::new(ErrorCode::InvalidRequest, bounded(&error)),
                );
                return;
            }
        };
        match serde_json::from_slice::<ClientFrame>(&bytes) {
            Ok(ClientFrame::Hello(hello)) => self.serve(stream, &hello, queue, permit),
            Ok(_) => refuse_protocol(Peer::release(&stream), "expected hello as the first frame"),
            Err(error) => {
                // A JSON object without hello is a protocol refusal. Hello validation
                // uses the original bytes above so duplicate fields are still visible.
                let missing_hello = serde_json::from_slice::<Value>(&bytes).is_ok_and(|value| {
                    value
                        .as_object()
                        .is_some_and(|object| !object.contains_key("hello"))
                });
                if missing_hello {
                    refuse_protocol(Peer::release(&stream), "expected hello as the first frame");
                } else {
                    write_error(
                        Peer::release(&stream),
                        None,
                        ErrorBody::new(
                            ErrorCode::InvalidRequest,
                            format!("invalid hello: {error}"),
                        ),
                    );
                }
            }
        }
    }

    fn serve(
        &self,
        stream: UnixStream,
        hello: &ClientHello,
        queue: &ControlSender,
        permit: Permit,
    ) {
        let peer = Peer::new(&stream, hello.contract);
        let capabilities: &[Capability] = match hello.contract {
            Contract::PROTOCOL => &CAPABILITIES,
            Contract::CORE => &CORE_CAPABILITIES,
            other => {
                let spoken = match other {
                    Contract::Protocol(_) => PROTOCOL_VERSION,
                    Contract::Core(_) => CORE_VERSION,
                };
                refuse_version(peer, format!("{other} is not supported"), spoken);
                return;
            }
        };
        let server_hello = ServerHello {
            contract: hello.contract,
            server: SERVER_NAME.to_owned(),
            capabilities: capabilities.to_vec(),
        };
        if write(peer, &ServerFrame::Hello(server_hello)).is_err() {
            return;
        }
        let read = FrameReader::new(Deadline::new(
            &stream,
            Instant::now() + CONTROL_REQUEST_WAIT,
            Some(&self.stop),
        ))
        .read_raw();
        let bytes = match read {
            // Closing after the hello is allowed and changes nothing.
            Ok(None) => return,
            Ok(Some(bytes)) => bytes,
            Err(FrameError::TooLarge { limit }) => {
                let message = format!("request frame exceeds {limit} bytes");
                write_error(
                    peer,
                    None,
                    ErrorBody::new(ErrorCode::InvalidRequest, message),
                );
                return;
            }
            Err(error) => {
                let message = format!("no complete request after hello: {error}");
                write_error(
                    peer,
                    None,
                    ErrorBody::new(ErrorCode::InvalidRequest, message),
                );
                return;
            }
        };
        let request = if hello.contract == Contract::CORE {
            CoreClientFrame::parse(&bytes).map(|frame| {
                let (_, status) = self.hub.latest();
                (frame.id, frame.request.into_request(&status))
            })
        } else {
            release_request(&bytes)
        };
        match request {
            Ok((id, request)) => {
                let contract = hello.contract;
                self.route(stream, contract, id, request, queue, permit);
            }
            Err(error) => write_error(peer, frame_id(&bytes), error),
        }
    }

    fn route(
        &self,
        stream: UnixStream,
        contract: Contract,
        id: u64,
        request: Request,
        queue: &ControlSender,
        permit: Permit,
    ) {
        let peer = Peer::new(&stream, contract);
        match request {
            Request::Status {} | Request::ListOutputs {} | Request::Inspect { .. } => {
                let Some(_slot) = Permit::acquire(&self.pool, OUT_OF_QUEUE) else {
                    write_error(
                        peer,
                        Some(id),
                        ErrorBody::new(
                            ErrorCode::Busy,
                            "manager busy: out-of-queue requests are exhausted",
                        ),
                    );
                    return;
                };
                let frame = match self.read_only(request) {
                    Ok(reply) => ServerFrame::Result { id, reply },
                    Err(error) => ServerFrame::Error {
                        id: Some(id),
                        error,
                    },
                };
                let _ = write(peer, &frame);
            }
            Request::Subscribe { pictures } => {
                drop(permit);
                self.subscribe(peer, id, pictures, queue);
            }
            Request::Change(change) => self.change(stream, contract, id, &change, queue),
            request => {
                if let Err(error) = validate(&request) {
                    write_error(peer, Some(id), error);
                    return;
                }
                if self.terminating.load(Ordering::Acquire) || self.stop.is_stopped() {
                    write_error(
                        peer,
                        Some(id),
                        ErrorBody::new(
                            ErrorCode::Terminating,
                            "manager is terminating; mutations refused",
                        ),
                    );
                    return;
                }
                let request = match request {
                    Request::SetProperty {
                        outputs,
                        values,
                        mode: protocol::ApplyMode::Preview,
                    } => {
                        self.previews.coalesce(stream, id, outputs, values, queue);
                        return;
                    }
                    request => request,
                };
                let (since, real_since) = self.clock.queue_stamps();
                let queued = Queued {
                    stream,
                    since,
                    incoming: Incoming::Request {
                        id,
                        request,
                        contract,
                        real_since,
                    },
                };
                if let Some(queued) = self.previews.enqueue(queue, queued) {
                    refuse_busy(
                        Peer::new(&queued.stream, contract),
                        id,
                        "manager busy: control queue is full",
                    );
                }
            }
        }
    }

    /// Reads and prepares a change here, not in the queue: it may wait for a
    /// disk.
    fn change(
        &self,
        stream: UnixStream,
        contract: Contract,
        id: u64,
        change: &protocol::SettingsChange,
        queue: &ControlSender,
    ) {
        let peer = Peer::new(&stream, contract);
        let prepared = if self.terminating.load(Ordering::Acquire) || self.stop.is_stopped() {
            let message = "manager is terminating; mutations refused";
            Err(ErrorBody::new(ErrorCode::Terminating, message))
        } else if let Some(settings) = &self.settings {
            settings.prepare(change)
        } else {
            let message = "this service runs without a settings file";
            Err(ErrorBody::new(ErrorCode::NotSupported, message))
        };
        let prepared = match prepared {
            Ok(prepared) => Box::new(prepared),
            Err(error) => {
                write_error(peer, Some(id), error);
                return;
            }
        };
        let (since, real_since) = self.clock.queue_stamps();
        let incoming = Incoming::Change {
            id,
            prepared,
            contract,
            real_since,
        };
        let queued = Queued {
            stream,
            since,
            incoming,
        };
        if let Some(queued) = self.previews.enqueue(queue, queued) {
            let peer = Peer::new(&queued.stream, contract);
            refuse_busy(peer, id, "manager busy: control queue is full");
        }
    }

    fn read_only(&self, request: Request) -> Result<Reply, ErrorBody> {
        match request {
            Request::Status {} => Ok(Reply::Status(Status::clone(&self.hub.latest().1))),
            Request::ListOutputs {} => {
                (self.lister)(LIST_OUTPUTS_WAIT).map(|outputs| Reply::Outputs { outputs })
            }
            Request::Inspect {
                project,
                output,
                dependencies,
                assets,
            } => {
                let subject = match (project, output) {
                    (Some(project), None) => Subject::Project {
                        project,
                        dependencies,
                        assets,
                    },
                    (None, Some(output)) if dependencies.is_empty() && assets.is_none() => {
                        Subject::Assignment(Box::new(self.saved_assignment(&output)?))
                    }
                    _ => {
                        return Err(ErrorBody::new(
                            ErrorCode::InvalidRequest,
                            "inspect takes exactly one of project (with optional dependencies and assets) or output",
                        ));
                    }
                };
                inspect_within(
                    subject,
                    &self.inspect_threads,
                    &self.admission,
                    INSPECT_WAIT,
                )
                .map(Reply::Inspect)
            }
            other => Err(ErrorBody::new(
                ErrorCode::Internal,
                format!("{} is not served out of the queue", other.kind()),
            )),
        }
    }

    /// The desired assignment of `output` from the published snapshot.
    fn saved_assignment(&self, output: &str) -> Result<Assignment, ErrorBody> {
        let (_, status) = self.hub.latest();
        let wire = status
            .outputs
            .iter()
            .find(|status| status.name == output)
            .and_then(|status| status.desired.as_ref())
            .ok_or_else(|| {
                ErrorBody::new(
                    ErrorCode::UnknownOutput,
                    format!("no assignment for output {output}"),
                )
            })?;
        Assignment::from_wire(wire)
            .map_err(|error| ErrorBody::new(ErrorCode::Internal, format!("{error:#}")))
    }

    fn subscribe(&self, peer: Peer<'_>, id: u64, pictures: bool, queue: &ControlSender) {
        let mut subscription = match self.hub.subscribe(pictures) {
            Ok(subscription) => subscription,
            Err(error) => {
                write_error(peer, Some(id), error);
                return;
            }
        };
        if pictures {
            // The dispatch loop sleeps; it takes the pictures nobody wanted so far.
            queue.waker.wake();
        }
        let mut told = Told::default();
        for event in subscription.initial.events() {
            if told.tell(peer, event).is_err() {
                return;
            }
        }
        loop {
            subscription.subscriber.ready.drain();
            let events = match subscription.next() {
                Next::Closed => return,
                Next::Idle => {
                    if !wait_for_event(&subscription.subscriber.ready, peer.stream) {
                        return;
                    }
                    continue;
                }
                Next::Event(HubItem::Changed(seq, status)) => vec![Event::StatusChanged {
                    seq,
                    status: Status::clone(&status),
                }],
                Next::Event(HubItem::Other(event)) => vec![Event::clone(&event)],
                Next::Lagged => std::iter::once(Event::Lagged {})
                    .chain(subscription.resync().events())
                    .collect(),
            };
            for event in events {
                if told.tell(peer, event).is_err() {
                    return;
                }
            }
        }
    }
}

/// What a subscriber has been told: over the core a change of the status that
/// changes nothing promised is no event, or a program would be woken every
/// second by measurements it does not see.
#[derive(Default)]
struct Told(Option<CoreState>);

impl Told {
    fn tell(&mut self, peer: Peer<'_>, event: Event) -> Result<()> {
        if peer.contract == Contract::CORE {
            match CoreEvent::of(&event) {
                None => return Ok(()),
                Some(CoreEvent::StatusChanged { status }) if self.0.as_ref() == Some(&status) => {
                    return Ok(());
                }
                Some(CoreEvent::Snapshot { status } | CoreEvent::StatusChanged { status }) => {
                    self.0 = Some(status);
                }
                Some(CoreEvent::WallpaperShown { .. } | CoreEvent::Lagged {}) => {}
            }
        }
        write(peer, &ServerFrame::Event(event))
    }
}

/// A request of a program of this release, or why it is refused.
fn release_request(bytes: &[u8]) -> Result<(u64, Request), ErrorBody> {
    let (id, request) = match serde_json::from_slice::<ClientFrame>(bytes) {
        Ok(ClientFrame::Request { id, request }) => (id, request),
        Ok(ClientFrame::Hello(_) | ClientFrame::Accept { .. }) => {
            return Err(ErrorBody::new(
                ErrorCode::InvalidRequest,
                "expected a request after hello",
            ));
        }
        Err(error) => {
            return Err(ErrorBody::new(
                ErrorCode::InvalidRequest,
                format!("invalid request: {error}"),
            ));
        }
    };
    match request.required_capability() {
        Some(capability) if !CAPABILITIES.contains(&capability) => Err(ErrorBody::new(
            ErrorCode::NotSupported,
            format!("this manager does not support {capability}"),
        )),
        _ => Ok((id, one_preview(request))),
    }
}

/// A preview under either of its names, until `set-property` goes.
fn one_preview(request: Request) -> Request {
    match request {
        Request::PreviewProperties { outputs, values } => Request::SetProperty {
            outputs,
            values,
            mode: protocol::ApplyMode::Preview,
        },
        request => request,
    }
}

/// Sleeps until `ready` is raised. `false`: the peer closed the connection or
/// sent data it must not send. Nothing wakes a subscriber's thread in between.
fn wait_for_event(ready: &crate::wake::Waker, stream: &UnixStream) -> bool {
    use rustix::event::{PollFd, PollFlags, poll};
    let mut fds = [
        PollFd::new(ready, PollFlags::IN),
        PollFd::new(stream, PollFlags::IN),
    ];
    match poll(&mut fds, None) {
        Ok(_) => fds[1].revents().is_empty() || !peer_closed(stream),
        Err(rustix::io::Errno::INTR) => true,
        Err(_) => false,
    }
}

fn peer_closed(stream: &UnixStream) -> bool {
    let mut byte = [0_u8; 1];
    match rustix::net::recv(
        stream,
        &mut byte,
        rustix::net::RecvFlags::PEEK | rustix::net::RecvFlags::DONTWAIT,
    ) {
        Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => false,
        Ok(_) | Err(_) => true,
    }
}

fn refuse_protocol(peer: Peer<'_>, message: impl Into<String>) {
    refuse_version(peer, message, PROTOCOL_VERSION);
}

/// Refuses a hello, naming the one version of its contract spoken here.
fn refuse_version(peer: Peer<'_>, message: impl Into<String>, spoken: u32) {
    let mut error = ErrorBody::new(ErrorCode::UnsupportedProtocol, message);
    error.supported = Some(ProtocolRange {
        min: spoken,
        max: spoken,
    });
    write_error(peer, None, error);
}

/// The `id` of a malformed frame, when it has a usable one.
fn frame_id(bytes: &[u8]) -> Option<u64> {
    serde_json::from_slice::<Value>(bytes)
        .ok()?
        .get("id")?
        .as_u64()
}

/// Desired-config version of documents built for `ManagerCommand::Apply`.
const WIRE_VERSION: u32 = protocol::DESIRED_VERSION;

/// Checks a mutating request before it is queued; failures are `invalid-request`.
/// Assignments pass the manager's typed validator (decision `protocol/one-assignment-validator-over-wire-type`).
fn validate(request: &Request) -> Result<(), ErrorBody> {
    let invalid = |message: String| ErrorBody::new(ErrorCode::InvalidRequest, message);
    // Output names and sets are checked by `OutputSet` while parsing.
    match request {
        Request::Apply { config, .. } => {
            let bytes = serde_json::to_vec(config).map_err(|error| invalid(error.to_string()))?;
            RuntimeConfig::parse(&bytes)
                .map_err(|error| invalid(format!("invalid config: {error:#}")))?;
        }
        Request::SetAssignment {
            assignments,
            wallpapers,
            ..
        } => {
            for (key, settings) in wallpapers {
                crate::config::WallpaperAudio::from_wire(&settings.audio).map_err(|error| {
                    invalid(format!(
                        "invalid sound of wallpaper {}: {error:#}",
                        key.display()
                    ))
                })?;
            }
            for assignment in assignments.iter() {
                Assignment::from_wire(assignment).map_err(|error| {
                    invalid(format!(
                        "invalid assignment of output {}: {error:#}",
                        assignment.output
                    ))
                })?;
            }
        }
        Request::SetWallpaperAudio {
            audio,
            expected_audio,
            ..
        } => {
            for audio in std::iter::once(audio).chain(expected_audio) {
                crate::config::WallpaperAudio::from_wire(audio)
                    .map_err(|error| invalid(format!("invalid wallpaper audio: {error:#}")))?;
            }
        }
        Request::SetSettings { manager } => {
            crate::config::power::ManagerPower::from_document(&json!({ "manager": manager }))
                .map_err(|error| invalid(format!("invalid manager settings: {error:#}")))?;
        }
        Request::SetProperty { values, .. } if values.is_empty() => {
            return Err(invalid("set-property needs at least one value".to_owned()));
        }
        Request::ResetProperties {
            names: Some(names), ..
        } if names.is_empty() => {
            return Err(invalid(
                "reset-properties needs at least one name; omit names to reset every value"
                    .to_owned(),
            ));
        }
        _ => {}
    }
    Ok(())
}

fn output_set(outputs: protocol::OutputSet) -> BTreeSet<String> {
    Vec::from(outputs).into_iter().collect()
}

/// What `inspect` analyses.
enum Subject {
    /// A project directory with explicit preset dependencies.
    Project {
        project: PathBuf,
        dependencies: Vec<protocol::Dependency>,
        assets: Option<PathBuf>,
    },
    /// The saved assignment of an output, with effective values.
    Assignment(Box<Assignment>),
}

/// Waits for project analysis on a helper thread for up to `wait`.
fn inspect_within(
    subject: Subject,
    counter: &Arc<AtomicUsize>,
    admission: &Launcher,
    wait: Duration,
) -> Result<protocol::Inspect, ErrorBody> {
    let deadline = Instant::now() + wait;
    let admission = admission.clone();
    let inspect = move |prepared: Result<Prepared>,
                        project: &Path,
                        dependencies: &BTreeMap<String, PathBuf>,
                        assets: Option<&Path>| {
        let preflight_failed =
            |error| ErrorBody::new(ErrorCode::PreflightFailed, format!("{error:#}"));
        match prepared.map_err(preflight_failed)? {
            Prepared::Unsupported(inspect) => Ok(inspect),
            Prepared::Resolved(analysis) => {
                let verdict = admission
                    .verdict(analysis.kind(), project, dependencies, assets, deadline)
                    .map_err(|error| match error {
                        ChildError::DeadlineExceeded => inspect_timeout(wait),
                        ChildError::Failed(text) => {
                            ErrorBody::new(ErrorCode::PreflightFailed, text)
                        }
                    })?;
                analysis.finish(verdict).map_err(preflight_failed)
            }
        }
    };
    let job: Box<dyn FnOnce() -> Result<protocol::Inspect, ErrorBody> + Send> = match subject {
        Subject::Project {
            project,
            dependencies,
            assets,
        } => {
            let mut allowed = BTreeMap::new();
            for dependency in dependencies {
                let root = dependency.root.to_str().ok_or_else(|| {
                    ErrorBody::new(ErrorCode::InvalidRequest, "dependency root is not UTF-8")
                })?;
                crate::project_selection::insert(&mut allowed, &dependency.id, root).map_err(
                    |error| ErrorBody::new(ErrorCode::InvalidRequest, format!("{error:#}")),
                )?;
            }
            Box::new(move || {
                let assets = assets.as_deref();
                inspect(
                    inspect_json::prepare(&project, &allowed, assets),
                    &project,
                    &allowed,
                    assets,
                )
            })
        }
        Subject::Assignment(assignment) => Box::new(move || {
            inspect(
                inspect_json::prepare_assignment(&assignment),
                &assignment.project,
                &assignment.dependencies,
                assignment.assets.as_deref(),
            )
        }),
    };
    run_inspect(counter, wait, job)
}

fn run_inspect(
    counter: &Arc<AtomicUsize>,
    wait: Duration,
    job: impl FnOnce() -> Result<protocol::Inspect, ErrorBody> + Send + 'static,
) -> Result<protocol::Inspect, ErrorBody> {
    let Some(permit) = Permit::acquire(counter, MAX_INSPECT_THREADS) else {
        return Err(ErrorBody::new(
            ErrorCode::Busy,
            "manager busy: too many inspect threads are running",
        ));
    };
    let (sender, receiver) = mpsc::sync_channel(1);
    // The worker kills and reaps its child at the deadline. The reply wait also
    // bounds how long the requester waits for static analysis.
    thread::Builder::new()
        .name("manager-inspect".into())
        .spawn(move || {
            let result = job();
            drop(permit);
            let _ = sender.send(result);
        })
        .map_err(|error| ErrorBody::new(ErrorCode::Internal, error.to_string()))?;
    match receiver.recv_timeout(wait) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(inspect_timeout(wait)),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(ErrorBody::new(
            ErrorCode::Internal,
            "inspect worker ended without a result",
        )),
    }
}

fn inspect_timeout(wait: Duration) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::DeadlineExceeded,
        format!("inspect did not finish within {} s", wait.as_secs()),
    )
}

/// Production output lister: a short-lived Wayland connection without GPU.
/// Socket path of the runtime link target check: is it another live manager?
pub(super) fn foreign_live_link(link: &Path, own: &Path) -> bool {
    match std::fs::read_link(link) {
        Ok(target) if target != own => UnixStream::connect(&target).is_ok(),
        _ => false,
    }
}

#[cfg(test)]
#[path = "../tests/manager/control_unit.rs"]
mod tests;
