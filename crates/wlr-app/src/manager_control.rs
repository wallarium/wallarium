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
//!   [`StatusV1`] ([`Publisher`]); subscribers get it as `status-changed`,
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
        self as v1, Capability, ClientFrame, ClientHello, ErrorBody, ErrorCode, Event, OutputInfo,
        PROTOCOL_VERSION, ProblemCode, ProtocolRange, Reply, Request, ServerFrame, ServerHello,
        StatusV1,
    },
};

use super::{
    ApplyOrigin, Assignment, CONTROL_REQUEST_WAIT, Config, ControlSender, MAX_BYTES,
    ManagerCommand, OutputFailures, Queued, RuntimeConfig, Server, Stage, bounded, desktop_policy,
    latency, receive_bytes_until, stop_output_worker,
};
use crate::config::Durability;

/// Server name announced in the hello.
const SERVER_NAME: &str = concat!("wallarium/", env!("CARGO_PKG_VERSION"));

/// Capabilities this manager executes. Only implemented features are listed
/// (decision `protocol/handshake-capabilities`); output events are not.
/// `fit`: Scene and Video render every mode; which kinds take it is per
/// wallpaper, in inspect `capabilities.fit` (decision `protocol/fit-capability-announced`).
const CAPABILITIES: [Capability; 15] = [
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

/// Concurrent connections whose hello or request is being read.
/// Beyond it a connection is closed unread so the client can retry.
const MAX_INTAKE: usize = 32;
/// Concurrent out-of-queue requests (`status`, `list-outputs`, `inspect`).
pub(super) const OUT_OF_QUEUE: usize = 4;
/// Bounds live inspect workers even after their reply deadlines pass.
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
/// How often an idle subscriber checks for a closed peer and shutdown.
const SUBSCRIBER_IDLE: Duration = Duration::from_millis(250);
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
    rejection: Option<v1::RejectionCode>,
    /// Current assignment of the target carried by `conflict` (decision `protocol/assignment-precondition`).
    assignment: Option<Box<v1::Assignment>>,
    /// Current sound of the wallpaper carried by the `conflict` of
    /// `set-wallpaper-audio` (decision `audio/sound-belongs-to-wallpaper`).
    pub(super) audio: Option<v1::WallpaperAudio>,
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
    body.audio = refusal(error).and_then(|refusal| refusal.audio.clone());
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

#[derive(Debug, Clone, Copy)]
struct V1Exchange {
    id: u64,
    kind: ReplyKind,
}

/// A queued command's exchange over the control protocol, or an in-process command with no peer.
pub(super) struct ControlConn<'a> {
    exchange: Option<(&'a UnixStream, V1Exchange)>,
    accepted_offer: Option<u64>,
    /// Enabled outputs a `set-wallpaper-audio` change applies to.
    wallpaper_outputs: Vec<String>,
    deferred_property_revisions: Option<BTreeMap<String, u64>>,
    latency_marks: Option<&'a latency::ExchangeMarks>,
}

impl<'a> ControlConn<'a> {
    fn v1(stream: &'a UnixStream, id: u64, kind: ReplyKind) -> Self {
        Self {
            exchange: Some((stream, V1Exchange { id, kind })),
            accepted_offer: None,
            wallpaper_outputs: Vec::new(),
            deferred_property_revisions: None,
            latency_marks: None,
        }
    }

    /// A connection answering `request` with id `id`.
    #[cfg(test)]
    pub(super) fn v1_for(stream: &'a UnixStream, id: u64, request: &Request) -> Self {
        Self::v1(stream, id, ReplyKind::of(request))
    }

    /// Startup restore runs the regular command path and accepts its own offers.
    pub(super) fn internal() -> Self {
        Self {
            exchange: None,
            accepted_offer: None,
            wallpaper_outputs: Vec::new(),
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
            deferred_property_revisions: Some(BTreeMap::new()),
            latency_marks: self.latency_marks,
        }
    }

    /// The enabled outputs a `set-wallpaper-audio` reply lists: none means
    /// the change was only stored.
    pub(super) fn set_wallpaper_outputs(&mut self, outputs: Vec<String>) {
        self.wallpaper_outputs = outputs;
    }

    /// The socket and request id, including for peer checks before quiesce.
    pub(super) fn peer(&self) -> Result<(&UnixStream, u64)> {
        self.exchange
            .map(|(stream, exchange)| (stream, exchange.id))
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
        let Some((stream, exchange)) = self.exchange else {
            if let Some(marks) = self.latency_marks {
                marks.accept(revision);
            }
            return Ok(true);
        };
        write_until(
            stream,
            &ServerFrame::Offer {
                id: exchange.id,
                offer: v1::Offer {
                    token: revision,
                    meaning: meaning.to_owned(),
                },
            },
            exchange_deadline.unwrap_or_else(|| Instant::now() + WRITE_WAIT),
        )
        .inspect_err(|_| self.record_reply(latency::ReplyDelivery::Lost))?;
        let mut reader = FrameReader::with_limit(
            Deadline::new(
                stream,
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
        let Some((stream, exchange)) = self.exchange else {
            return Ok(());
        };
        let mut status = server.status_v1(&mut WireCache::default());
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
                outcome: v1::PropertyOutcome::Reprepared,
                revisions,
            },
            ReplyKind::WallpaperAudio => Reply::WallpaperAudio {
                revision: accepted_revision,
                applied: if self.wallpaper_outputs.is_empty() {
                    v1::WallpaperAudioApplied::Stored
                } else {
                    v1::WallpaperAudioApplied::Transaction
                },
                outputs: self.wallpaper_outputs.clone(),
                status,
            },
        };
        write_reply(stream, exchange.id, reply)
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
        if let Some((stream, exchange)) = self.exchange
            && !error.is::<ReplyWriteFailed>()
        {
            let frame = ServerFrame::Error {
                id: Some(exchange.id),
                error: body,
            };
            let delivery = if write_until(stream, &frame, Instant::now() + wait).is_ok() {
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
    write_until(stream, &frame, Instant::now() + QUIESCE_REPLY_WAIT)
}

/// Writes one control frame, with the newline last and a deadline for the entire frame.
fn write(stream: &UnixStream, frame: &ServerFrame) -> Result<()> {
    write_until(stream, frame, Instant::now() + WRITE_WAIT)
}

fn write_until(stream: &UnixStream, frame: &ServerFrame, deadline: Instant) -> Result<()> {
    let bytes = framing::encode_frame(frame)?;
    crate::manager::write_bounded(stream, &bytes, deadline)
}

/// Marks the delivery failure of a result produced by an executed command.
#[derive(Debug)]
struct ReplyWriteFailed;

impl fmt::Display for ReplyWriteFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("sending the command result")
    }
}

fn write_reply(stream: &UnixStream, id: u64, reply: Reply) -> Result<()> {
    anyhow::Context::context(
        write(stream, &ServerFrame::Result { id, reply }),
        ReplyWriteFailed,
    )
}

fn write_error(stream: &UnixStream, id: Option<u64>, error: ErrorBody) {
    let _ = write(stream, &ServerFrame::Error { id, error });
}

/// Non-blocking `busy` for a request that was not executed.
pub(super) fn refuse_busy_v1(stream: &UnixStream, id: u64, reason: &str) {
    refuse_now(stream, id, ErrorCode::Busy, reason);
}

fn refuse_now(stream: &UnixStream, id: u64, code: ErrorCode, reason: &str) {
    let frame = ServerFrame::Error {
        id: Some(id),
        error: ErrorBody::new(code, reason),
    };
    if let Ok(bytes) = framing::encode_frame(&frame) {
        let _ = rustix::net::send(stream, &bytes, crate::control_transport::SEND_NOW);
    }
}

/// `terminating` for a queued request dequeued during shutdown.
pub(super) fn refuse_terminating_v1(stream: &UnixStream, id: u64) {
    // A queued client with a full receive buffer cannot delay worker reaping.
    refuse_now(
        stream,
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
    V1 {
        id: u64,
        request: Request,
        real_since: Instant,
    },
    /// Coalesced `set-property` previews of one output; the queued stream is
    /// a clone, the reply goes to the latest waiter in `previews`.
    Preview {
        previews: Arc<property_control::Previews>,
        ticket: u64,
    },
}

impl Incoming {
    /// Refuses a request that waited too long in the queue.
    pub(super) fn refuse_busy(&self, stream: &UnixStream, reason: &str) {
        match self {
            Self::V1 { id, .. } => refuse_busy_v1(stream, *id, reason),
            Self::Preview { previews, ticket } => {
                if let Some(pending) = previews.take(*ticket) {
                    refuse_busy_v1(&pending.stream, pending.id, reason);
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
            Incoming::V1 { id, request, .. } => {
                let mut trace = latency::Trace::new(id, request.kind(), since, dequeued);
                if !configured {
                    trace.request_failed(ErrorCode::Internal);
                    self.latency.finish(trace);
                    return;
                }
                // A quiesce is traced up to its dispatch; its final reply
                // after shutdown is not part of the request latency.
                self.latency.executing = Some(trace);
                let marks = latency::ExchangeMarks::new(self.latency.clock.clone());
                let mut conn = ControlConn::v1(&stream, id, ReplyKind::of(&request));
                conn.latency_marks = Some(&marks);
                let refusal_wait = if matches!(request, Request::Quiesce {}) {
                    QUIESCE_REPLY_WAIT
                } else {
                    WRITE_WAIT
                };
                let code = self
                    .request_v1(&mut conn, request, stop)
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
                    // Spawn timing still belongs to the command that saved
                    // the intent, even when its reply is already sent.
                    self.latency.executing = Some(trace);
                } else {
                    self.latency.finish(trace);
                }
            }
            Incoming::Preview { previews, ticket } if configured => {
                if let Some(pending) = previews.take(ticket) {
                    self.preview_v1(pending, stop);
                }
            }
            Incoming::Preview { .. } => {}
        }
    }

    /// Executes a mutating request. A failed result write leaves the
    /// command's outcome intact.
    pub(super) fn request_v1(
        &mut self,
        conn: &mut ControlConn<'_>,
        request: Request,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        // Quiesce retains the connection for its reply after shutdown.
        let replies_now = conn.exchange.is_some() && !matches!(request, Request::Quiesce {});
        match self.execute_v1(conn, request, stop) {
            Err(error) if error.is::<ReplyWriteFailed>() => {
                conn.record_reply(latency::ReplyDelivery::Lost);
                Ok(())
            }
            Ok(()) if replies_now => {
                conn.record_reply(latency::ReplyDelivery::Sent);
                Ok(())
            }
            result => result,
        }
    }

    /// Translates a mutating request into the shared command core.
    fn execute_v1(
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
                    origin: ApplyOrigin::Requested,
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
                    v1::DesktopMode::Off => desktop_policy::Mode::Off,
                    v1::DesktopMode::Auto => desktop_policy::Mode::Auto,
                },
            },
            Request::Quiesce {} => ManagerCommand::Quiesce,
            Request::SetSettings { manager } => return self.set_settings(conn, manager, stop),
            Request::ForgetOutput { outputs } => return self.forget_outputs(conn, &outputs, stop),
            request @ (Request::SetProperty { .. }
            | Request::SelectPreset { .. }
            | Request::ResetProperties { .. }
            | Request::RevertPreview { .. }) => return self.property_v1(conn, request, stop),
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
    /// current desired one, compared in the canonical wire form (decision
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
            let current = self
                .desired
                .get(output)
                .map(|assignment| {
                    wire_assignment(assignment)
                        .ok_or_else(|| anyhow::anyhow!("desired assignment has no wire form"))
                })
                .transpose()?;
            // Both sides in the protocol's canonical form, so defaults
            // written out or omitted compare equal; one the manager cannot
            // store (the same check as a request) never equals what it stored.
            let same = match (&expected[output], &current) {
                (None, None) => true,
                (Some(expected), Some(current)) => {
                    store_assignment(expected).is_ok()
                        && expected.clone().canonical() == current.clone().canonical()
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
                refusal.assignment = current.map(Box::new);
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
        manager: v1::ManagerSettings,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        let document = json!({ "manager": manager });
        self.offer_next_revision(conn, stop)?;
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
        outputs: &v1::OutputSet,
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
            if self
                .state
                .outputs
                .get(name)
                .is_some_and(|state| state.recovery_required.is_some())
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
        // Intent invalidation can still refuse the whole request before saving.
        let previous_recovery = self.recovery.snapshot_intent();
        for name in &names {
            if let Err(error) = self.recovery.change_intent(name) {
                self.recovery.restore_intent(previous_recovery);
                return Err(error);
            }
        }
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
                self.recovery.restore_intent(previous_recovery);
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
            self.launches
                .remove(&super::group_runtime::Launch::Output(name.clone()));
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
            self.hand_over_or_stop_output_sound(name);
            for worker in self
                .candidates
                .get_mut(name)
                .into_iter()
                .chain(self.active.get_mut(name))
            {
                stop_output_worker(worker, &mut failures);
            }
        }
        failures.merge(self.stop_group_selection(&current, &names, forget_revision));
        self.track_removal(forget_revision, failures);

        if registry_changed {
            // Keep Store's durability outcome for the manager diagnostic.
            let store = self
                .intent
                .as_ref()
                .map_or(&self.store, super::intent::IntentStore::store);
            let registry_write = self
                .seen_outputs
                .encode()
                .and_then(|bytes| store.replace_outputs(&bytes));
            match registry_write {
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
            }
        }
        conn.finish_reply(self, forget_revision, BTreeMap::new())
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
            let unconfirmed = self
                .state
                .outputs
                .get(&name)
                .is_some_and(|state| state.recovery_required.is_some())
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
    pub(super) fn remove_assignments(
        &mut self,
        conn: &mut ControlConn<'_>,
        names: &BTreeSet<String>,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        for name in names {
            if !self.desired.contains_key(name) {
                return Err(Refusal::new(
                    ErrorCode::UnknownOutput,
                    format!("no assignment for output {name}"),
                )
                .into());
            }
            let state = self.state.outputs.get(name);
            if state.is_some_and(|state| state.recovery_required.is_some())
                || self.quarantine.iter().any(|worker| worker.output == *name)
            {
                return Err(Refusal::new(
                    ErrorCode::RecoveryRequired,
                    format!("output {name} requires recovery before its assignment can be removed"),
                )
                .into());
            }
        }
        self.offer_next_revision(conn, stop)?;
        // The topology in effect before the outputs go.
        let topology = self.desired_topology();
        let previous_edit = self.desired_edit();
        let previous_shared = self.shared_desired.clone();
        let previous_enabled = self.enabled.clone();
        let previous_recovery = self.recovery.snapshot_intent();
        for name in names {
            if let Err(error) = self.recovery.change_intent(name) {
                self.recovery.restore_intent(previous_recovery);
                return Err(error);
            }
        }
        let mut previous = BTreeMap::new();
        for name in names {
            self.enabled.remove(name);
            let desired = self.desired.remove(name);
            let confirmed = self
                .state
                .outputs
                .get_mut(name)
                .and_then(|output| output.confirmed.take());
            previous.insert(name.clone(), (desired, confirmed));
        }
        // Save the reduced intent before dispatching any retirement.
        let planned = self.planned(&self.desired, &self.enabled);
        let saved = self
            .set_desired(&planned)
            .and_then(|()| self.persist(None, self.runtime_active()));
        if let Err(error) = saved {
            if !self.uncertain {
                self.shared_desired = previous_shared;
                self.enabled = previous_enabled;
                self.recovery.restore_intent(previous_recovery);
                for (name, (desired, confirmed)) in previous {
                    if let Some(desired) = desired {
                        self.desired.insert(name.clone(), desired);
                    }
                    if let (Some(output), Some(confirmed)) =
                        (self.state.outputs.get_mut(&name), confirmed)
                    {
                        output.confirmed = Some(confirmed);
                    }
                }
            }
            return Err(error);
        }
        let removal_revision = self.revision;
        let mut failures = OutputFailures::default();
        for name in names {
            self.supersede_transaction(name);
            self.launches
                .remove(&super::group_runtime::Launch::Output(name.clone()));
            self.state.cancel(name);
            if let Some(worker) = self.candidates.get(name) {
                self.state.cancel_candidate(name, worker.ticket);
            }
            self.hand_over_or_stop_output_sound(name);
            for worker in self
                .candidates
                .get_mut(name)
                .into_iter()
                .chain(self.active.get_mut(name))
            {
                stop_output_worker(worker, &mut failures);
            }
        }
        // A candidate may already be showing while the topology still
        // addresses the running generation (decision `shared/output-owners`).
        let candidates: Vec<_> = self.group_candidates.keys().cloned().collect();
        for id in candidates {
            self.stop_group_candidate_members(&id, names, self.revision, &mut failures);
        }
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
                start: false,
            },
        ));
        failures.failures.retain(|name, _| names.contains(name));
        self.track_shared_removal(removal_revision, names, failures);
        conn.finish(self)
    }
}

// ---------------------------------------------------------------------------
// Typed status.

/// Memo of wire conversions of assignments, so the per-iteration snapshot does
/// not re-encode unchanged assignments.
#[derive(Default)]
pub(super) struct WireCache {
    entries: Vec<(Assignment, Option<v1::Assignment>)>,
}

/// The plan's reasons and inputs, shared by replies and the loop publisher.
#[derive(Default)]
pub(super) struct StatusReasons(
    Option<(
        crate::manager_runtime::topology_apply::merge::TopologyInputs,
        BTreeMap<String, v1::SeparateReason>,
    )>,
);

impl StatusReasons {
    fn reasons(&mut self, server: &Server) -> BTreeMap<String, v1::SeparateReason> {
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

    fn wire(&mut self, assignment: &Assignment) -> Option<v1::Assignment> {
        if let Some((_, wire)) = self.entries.iter().find(|(key, _)| key == assignment) {
            return wire.clone();
        }
        let wire = wire_assignment(assignment);
        if self.entries.len() >= Self::LIMIT {
            self.entries.clear();
        }
        self.entries.push((assignment.clone(), wire.clone()));
        wire
    }
}

/// The wire form of a stored assignment: the same JSON as `desired.json`.
///
/// `None` only if the two schemas diverge (a field the wire type does not
/// know); the unit test `stored_assignment_converts_to_wire` guards that.
pub(super) fn wire_assignment(assignment: &Assignment) -> Option<v1::Assignment> {
    let value = assignment.value().ok()?;
    serde_json::from_value(value).ok()
}

/// Power state reported for an output in `stage`.
///
/// The policy applies only to a display process that presents or is about to:
/// a stopped, waiting, preparing or failed output has no effect to report (GUI
/// and tray would read `run` as a running wallpaper).
fn output_power(
    stage: v1::Stage,
    decision: &super::desktop_policy::Decision,
) -> Option<v1::PowerState> {
    matches!(
        stage,
        v1::Stage::Prepared | v1::Stage::Activating | v1::Stage::Active
    )
    .then(|| power_state(decision))
}

/// Wire form of the power decision for one output.
fn power_state(decision: &super::desktop_policy::Decision) -> v1::PowerState {
    use super::desktop_policy::Effect;
    v1::PowerState {
        effect: match decision.effect {
            Effect::Run => v1::PowerEffect::Run,
            Effect::Cap(_) => v1::PowerEffect::Cap,
            Effect::Pause => v1::PowerEffect::Pause,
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
pub(super) fn worker_stage(stage: Option<Stage>) -> v1::Stage {
    match stage {
        None => v1::Stage::Stopped,
        Some(Stage::Waiting) => v1::Stage::WaitingForOutput,
        Some(Stage::Content) => v1::Stage::PreparingContent,
        Some(Stage::Preparing) => v1::Stage::Preparing,
        Some(Stage::Prepared) => v1::Stage::Prepared,
        Some(Stage::Submitted | Stage::RetiringOld | Stage::Confirming | Stage::AudioHandoff) => {
            v1::Stage::Activating
        }
        Some(Stage::Active) => v1::Stage::Active,
        Some(Stage::Retiring) => v1::Stage::Retiring,
        Some(Stage::Failed) => v1::Stage::Failed,
        Some(Stage::CleanupUnconfirmed) => v1::Stage::RecoveryRequired,
    }
}

impl Server {
    /// Sound analysis of the independent output `name` (decision `audio/analysis-enabled-by-default`): off
    /// by its wallpaper's sound, else what its display process reported;
    /// `None` until it reports or while no process runs.
    pub(super) fn output_analysis(&self, name: &str) -> Option<v1::AnalysisState> {
        if self.desired.contains_key(name) && !self.wallpaper_audio_of(name).analysis {
            return Some(v1::AnalysisState::Off);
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
        reasons: &BTreeMap<String, v1::SeparateReason>,
    ) -> v1::ProcessStatus {
        let separate_reason = || self.separate_reason(name, reasons);
        let Some(id) = group else {
            return v1::ProcessStatus {
                kind: v1::ProcessKind::Separate,
                id: v1::ProcessId(format!("output:{name}")),
                peers: Vec::new(),
                reason: Some(separate_reason()),
                restart: None,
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
        v1::ProcessStatus {
            kind: if shared {
                v1::ProcessKind::Shared
            } else {
                v1::ProcessKind::Separate
            },
            id: v1::ProcessId(format!("shared:{id}")),
            peers,
            reason: (!shared).then(separate_reason),
            // A process running without sound reports its silenced
            // sound as a restart record, as before.
            restart: self.group_restart(id).or_else(|| {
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
        reasons: &BTreeMap<String, v1::SeparateReason>,
    ) -> v1::SeparateReason {
        match reasons.get(name) {
            Some(reason) => reason.clone(),
            None if self.desktop.manager().shared_processes => v1::SeparateReason::Alone,
            None => v1::SeparateReason::Disabled,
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
            .is_some_and(|worker| worker.stage == Stage::Waiting)
            && !self
                .state
                .outputs
                .get(name)
                .and_then(|state| state.pending.as_ref())
                .is_some_and(crate::manager::Pending::awaits_output)
    }

    /// Typed status without diagnostics.
    pub(super) fn status_v1(&self, cache: &mut WireCache) -> StatusV1 {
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
                let stage = if self.unclean_owner {
                    v1::Stage::RecoveryRequired
                } else if state.is_some_and(|state| state.recovery_required.is_some()) {
                    // While the group's own restart is under way the member
                    // has failed, it does not need `recover` (decision `groups/auto-restart-outputs-failed`).
                    // So does a separate output waiting for its one retry after
                    // a destructive failure (decision
                    // `manager/retry-once-after-destructive-retirement`).
                    if self.group_restart_pending(name)
                        || self.recovery.retry_after_retirement_pending(name)
                    {
                        v1::Stage::Failed
                    } else {
                        v1::Stage::RecoveryRequired
                    }
                } else if let Some(stage) = self.group_output_stage_v1(name) {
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
                let recovery = state.and_then(|state| state.recovery_required.as_ref());
                let pending_cleanup = state.is_some_and(|state| {
                    state.group_cleanup_ticket.is_some() || !state.presentation_cleanup.is_empty()
                });
                v1::OutputStatus {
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
                    paused: v1::PauseState {
                        manual: self.desktop.manual_paused(name),
                        automatic: self.desktop.automatic_paused(name, &power),
                    },
                    confirmed: state
                        .and_then(|state| state.confirmed.as_ref())
                        .and_then(|assignment| cache.wire(assignment)),
                    desired: self
                        .desired
                        .get(name)
                        .and_then(|assignment| cache.wire(assignment)),
                    // A Shared process's failure or silenced sound shows on
                    // each of its outputs (the former `groups[].error`); an
                    // independent output's silenced sound shows the same way.
                    last_failure: match group.as_deref() {
                        Some(id) => self.group_warning(id),
                        None => self.output_audio_warning(name),
                    }
                    .or_else(|| state.and_then(|state| state.last_failure.clone())),
                    // Pending cleanup names the current barrier. Once it
                    // clears, the process's restart status describes recovery.
                    recovery: recovery
                        .filter(|problem| {
                            pending_cleanup && problem.code == ProblemCode::CleanupUnconfirmed
                        })
                        .cloned()
                        .or_else(|| self.group_member_fault(name))
                        .or_else(|| recovery.cloned()),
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
                    process,
                    power: output_power(stage, &decision),
                    applied_interval_ms: applied.map(|interval| interval.as_secs_f64() * 1000.0),
                    applied_hz: applied.map(|interval| 1.0 / interval.as_secs_f64()),
                    // The X11 desktop profile of the process on screen; none
                    // once the process failed or is absent.
                    desktop: self
                        .active
                        .get(name)
                        .or_else(|| self.candidates.get(name))
                        .filter(|_| {
                            !matches!(
                                stage,
                                v1::Stage::Stopped
                                    | v1::Stage::Failed
                                    | v1::Stage::RecoveryRequired
                            )
                        })
                        .and_then(|worker| worker.desktop_stacking.clone()),
                    applied_playback_rate: self.output_playback_rate(name),
                    // Measured on this output, also in a Shared process.
                    frames: self
                        .active
                        .get(name)
                        .or_else(|| self.candidates.get(name))
                        .and_then(|worker| worker.frame_stats)
                        .or_else(|| self.group_member_frame_stats(name))
                        .map(crate::manager::frame_stats_wire),
                }
            })
            .collect();
        StatusV1 {
            revision: self.revision,
            durability_unknown: self.uncertain,
            previous_owner_unconfirmed: self.unclean_owner,
            last_error: self.last_error.clone(),
            desktop_policy: v1::DesktopPolicyStatus {
                mode: match self.desktop.mode {
                    super::desktop_policy::Mode::Off => v1::DesktopMode::Off,
                    super::desktop_policy::Mode::Auto => v1::DesktopMode::Auto,
                },
            },
            outputs,
            wallpapers: self.wallpaper_statuses(),
            settings: serde_json::from_value(self.desktop.manager().value()).unwrap_or_default(),
            installation: self.installation.status(),
            diagnostics: None,
        }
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
    last_core: Option<StatusV1>,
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
    }

    pub(super) fn close(&mut self, server: &mut Server) {
        self.publish(server);
        self.hub
            .close_all(std::mem::take(&mut server.events.shutdown_transactions));
    }

    fn publish_status(&mut self, server: &Server) {
        let core = server.status_v1(&mut self.cache);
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
fn with_diagnostics(mut status: StatusV1, server: &Server) -> StatusV1 {
    status.diagnostics = server.diagnostics();
    cap_diagnostics(status)
}

fn cap_diagnostics(mut status: StatusV1) -> StatusV1 {
    if status.diagnostics.is_some()
        && serde_json::to_vec(&status).map_or(true, |bytes| bytes.len() > SNAPSHOT_BYTES)
    {
        status.diagnostics = None;
    }
    status
}

/// The Hub's first snapshot, built like every published one so that the first
/// `status` equals the next one when nothing changed in between.
pub(super) fn initial_snapshot(server: &Server) -> StatusV1 {
    with_diagnostics(server.status_v1(&mut WireCache::default()), server)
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
    latest: Arc<StatusV1>,
    subscribers: Vec<Arc<Subscriber>>,
    closed: bool,
}

struct Subscriber {
    queue: Mutex<Pending>,
    ready: Condvar,
}

#[derive(Default)]
struct Pending {
    events: VecDeque<HubItem>,
    lagged: bool,
    closed: bool,
}

/// One undelivered subscription event.
enum HubItem {
    Changed(u64, Arc<StatusV1>),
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
    pub(super) fn new(initial: StatusV1) -> Self {
        Self {
            state: Mutex::new(HubState {
                seq: 1,
                latest: Arc::new(initial),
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
    pub(super) fn latest(&self) -> (u64, Arc<StatusV1>) {
        let state = self.lock();
        (state.seq, Arc::clone(&state.latest))
    }

    /// Publishes `status` if it differs from the latest. Never blocks on a
    /// subscriber: a full subscriber buffer is dropped and marked lagged.
    pub(super) fn publish(&self, status: StatusV1) -> bool {
        let mut state = self.lock();
        if *state.latest == status {
            return false;
        }
        state.seq += 1;
        state.latest = Arc::new(status);
        let (seq, latest) = (state.seq, Arc::clone(&state.latest));
        Self::deliver(&state, || HubItem::Changed(seq, Arc::clone(&latest)));
        true
    }

    /// Sends a non-status event to every subscriber, with the same buffer
    /// bound and `lagged` rule as status changes.
    pub(super) fn emit(&self, event: Event) {
        let state = self.lock();
        let event = Arc::new(event);
        Self::deliver(&state, || HubItem::Other(Arc::clone(&event)));
    }

    fn deliver(state: &HubState, event: impl Fn() -> HubItem) {
        if state.closed {
            return;
        }
        for subscriber in &state.subscribers {
            let mut pending = subscriber.lock();
            if pending.lagged {
                // The writer sends a fresh snapshot after `lagged` anyway.
            } else if pending.events.len() >= SUBSCRIBER_BUFFER {
                pending.events.clear();
                pending.lagged = true;
            } else {
                pending.events.push_back(event());
            }
            subscriber.ready.notify_one();
        }
    }

    /// Registers a subscriber while the hub is open and has room.
    fn subscribe(self: &Arc<Self>) -> Result<Subscription, ErrorBody> {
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
        let subscriber = Arc::new(Subscriber {
            queue: Mutex::new(Pending::default()),
            ready: Condvar::new(),
        });
        state.subscribers.push(Arc::clone(&subscriber));
        Ok(Subscription {
            hub: Arc::clone(self),
            subscriber,
            initial: (state.seq, Arc::clone(&state.latest)),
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
            subscriber.ready.notify_one();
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
        let mut state = self.lock();
        while !state.subscribers.is_empty() && !urgent.is_stopped() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            // Repeated signals set a flag, so check it even if no writer leaves.
            (state, _) = self
                .drained
                .wait_timeout(state, remaining.min(Duration::from_millis(25)))
                .expect("snapshot hub holders never panic while holding the lock");
        }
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

impl Subscriber {
    fn lock(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.queue
            .lock()
            .expect("subscriber queue holders never panic while holding the lock")
    }
}

struct Subscription {
    hub: Arc<Hub>,
    subscriber: Arc<Subscriber>,
    initial: (u64, Arc<StatusV1>),
    last_status_seq: u64,
}

impl Subscription {
    fn resync(&mut self) -> (u64, Arc<StatusV1>) {
        let snapshot = self.hub.latest();
        self.last_status_seq = snapshot.0;
        snapshot
    }

    fn next(&mut self, wait: Duration) -> Next {
        let pending = self.subscriber.lock();
        let (mut pending, _) = self
            .subscriber
            .ready
            .wait_timeout_while(pending, wait, |pending| {
                if pending.lagged {
                    return false;
                }
                // The lagged snapshot is taken after clearing the queue, so
                // changes queued in the meantime can already be in the snapshot.
                while matches!(
                    pending.events.front(),
                    Some(HubItem::Changed(seq, _)) if *seq <= self.last_status_seq
                ) {
                    let _ = pending.events.pop_front();
                }
                !pending.closed && pending.events.is_empty()
            })
            .expect("subscriber queue holders never panic while holding the lock");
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
    intake: Arc<AtomicUsize>,
    pool: Arc<AtomicUsize>,
    inspect_threads: Arc<AtomicUsize>,
    terminating: AtomicBool,
    stop: wlr_platform::StopToken,
    previews: Arc<property_control::Previews>,
    pub(super) clock: latency::Clock,
}

impl Front {
    pub(super) fn new(
        hub: Arc<Hub>,
        lister: Lister,
        stop: wlr_platform::StopToken,
        clock: latency::Clock,
    ) -> Self {
        Self {
            hub,
            lister,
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
                    &stream,
                    None,
                    ErrorBody::new(ErrorCode::InvalidRequest, bounded(&error)),
                );
                return;
            }
        };
        match serde_json::from_slice::<ClientFrame>(&bytes) {
            Ok(ClientFrame::Hello(hello)) => self.serve_v1(stream, &hello, queue, permit),
            Ok(_) => refuse_protocol(&stream, "expected hello as the first frame"),
            Err(error) => {
                // A JSON object without hello is a protocol refusal. Hello validation
                // uses the original bytes above so duplicate fields are still visible.
                let missing_hello = serde_json::from_slice::<Value>(&bytes).is_ok_and(|value| {
                    value
                        .as_object()
                        .is_some_and(|object| !object.contains_key("hello"))
                });
                if missing_hello {
                    refuse_protocol(&stream, "expected hello as the first frame");
                } else {
                    write_error(
                        &stream,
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

    fn serve_v1(
        &self,
        stream: UnixStream,
        hello: &ClientHello,
        queue: &ControlSender,
        permit: Permit,
    ) {
        if hello.protocol != PROTOCOL_VERSION {
            refuse_protocol(
                &stream,
                format!("protocol {} is not supported", hello.protocol),
            );
            return;
        }
        let server_hello = ServerHello {
            protocol: PROTOCOL_VERSION,
            server: SERVER_NAME.to_owned(),
            capabilities: CAPABILITIES.to_vec(),
        };
        if write(&stream, &ServerFrame::Hello(server_hello)).is_err() {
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
                    &stream,
                    None,
                    ErrorBody::new(ErrorCode::InvalidRequest, message),
                );
                return;
            }
            Err(error) => {
                let message = format!("no complete request after hello: {error}");
                write_error(
                    &stream,
                    None,
                    ErrorBody::new(ErrorCode::InvalidRequest, message),
                );
                return;
            }
        };
        match serde_json::from_slice::<ClientFrame>(&bytes) {
            Ok(ClientFrame::Request { id, request }) => {
                self.route(stream, id, request, queue, permit);
            }
            Ok(ClientFrame::Hello(_) | ClientFrame::Accept { .. }) => write_error(
                &stream,
                frame_id(&bytes),
                ErrorBody::new(ErrorCode::InvalidRequest, "expected a request after hello"),
            ),
            Err(error) => write_error(
                &stream,
                frame_id(&bytes),
                ErrorBody::new(
                    ErrorCode::InvalidRequest,
                    format!("invalid request: {error}"),
                ),
            ),
        }
    }

    fn route(
        &self,
        stream: UnixStream,
        id: u64,
        request: Request,
        queue: &ControlSender,
        permit: Permit,
    ) {
        if let Some(capability) = request.required_capability()
            && !CAPABILITIES.contains(&capability)
        {
            write_error(
                &stream,
                Some(id),
                ErrorBody::new(
                    ErrorCode::NotSupported,
                    format!("this manager does not support {capability}"),
                ),
            );
            return;
        }
        match request {
            Request::Status {} | Request::ListOutputs {} | Request::Inspect { .. } => {
                let Some(_slot) = Permit::acquire(&self.pool, OUT_OF_QUEUE) else {
                    write_error(
                        &stream,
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
                let _ = write(&stream, &frame);
            }
            Request::Subscribe {} => {
                drop(permit);
                self.subscribe(&stream, id);
            }
            request => {
                if let Err(error) = validate(&request) {
                    write_error(&stream, Some(id), error);
                    return;
                }
                if self.terminating.load(Ordering::Acquire) || self.stop.is_stopped() {
                    write_error(
                        &stream,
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
                        mode: v1::ApplyMode::Preview,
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
                    incoming: Incoming::V1 {
                        id,
                        request,
                        real_since,
                    },
                };
                if let Some(queued) = self.previews.enqueue(queue, queued) {
                    refuse_busy_v1(&queued.stream, id, "manager busy: control queue is full");
                }
            }
        }
    }

    fn read_only(&self, request: Request) -> Result<Reply, ErrorBody> {
        match request {
            Request::Status {} => Ok(Reply::Status(StatusV1::clone(&self.hub.latest().1))),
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
                inspect_within(subject, &self.inspect_threads, INSPECT_WAIT).map(Reply::Inspect)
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
        store_assignment(wire)
            .map_err(|error| ErrorBody::new(ErrorCode::Internal, format!("{error:#}")))
    }

    fn subscribe(&self, stream: &UnixStream, id: u64) {
        let mut subscription = match self.hub.subscribe() {
            Ok(subscription) => subscription,
            Err(error) => {
                write_error(stream, Some(id), error);
                return;
            }
        };
        let (seq, status) = &subscription.initial;
        let snapshot = Event::Snapshot {
            seq: *seq,
            status: StatusV1::clone(status),
        };
        if write(stream, &ServerFrame::Event(snapshot)).is_err() {
            return;
        }
        loop {
            let events = match subscription.next(SUBSCRIBER_IDLE) {
                Next::Closed => return,
                Next::Idle => {
                    if peer_closed(stream) {
                        return;
                    }
                    continue;
                }
                Next::Event(HubItem::Changed(seq, status)) => vec![Event::StatusChanged {
                    seq,
                    status: StatusV1::clone(&status),
                }],
                Next::Event(HubItem::Other(event)) => vec![Event::clone(&event)],
                Next::Lagged => {
                    let (seq, status) = subscription.resync();
                    vec![
                        Event::Lagged {},
                        Event::Snapshot {
                            seq,
                            status: StatusV1::clone(&status),
                        },
                    ]
                }
            };
            for event in events {
                if write(stream, &ServerFrame::Event(event)).is_err() {
                    return;
                }
            }
        }
    }
}

/// A subscriber's peer closed the connection or sent data it must not send.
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

fn refuse_protocol(stream: &UnixStream, message: impl Into<String>) {
    let mut error = ErrorBody::new(ErrorCode::UnsupportedProtocol, message);
    error.supported = Some(ProtocolRange {
        min: PROTOCOL_VERSION,
        max: PROTOCOL_VERSION,
    });
    write_error(stream, None, error);
}

/// The `id` of a malformed frame, when it has a usable one.
fn frame_id(bytes: &[u8]) -> Option<u64> {
    serde_json::from_slice::<Value>(bytes)
        .ok()?
        .get("id")?
        .as_u64()
}

/// Desired-config version of a wire assignment: the protocol carries only
/// the current one (`DESIRED_VERSION`).
const WIRE_VERSION: u32 = v1::DESIRED_VERSION;

/// Checks a mutating request before it is queued; failures are `invalid-request`.
/// Assignments pass the manager's strict config validator (decision `protocol/wire-assignment-mirrors-desired`).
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
                let config = json!({"version":WIRE_VERSION,"assignments":[assignment]});
                let bytes =
                    serde_json::to_vec(&config).map_err(|error| invalid(error.to_string()))?;
                Config::parse(&bytes).map_err(|error| {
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

fn output_set(outputs: v1::OutputSet) -> BTreeSet<String> {
    Vec::from(outputs).into_iter().collect()
}

/// What `inspect` analyses.
enum Subject {
    /// A project directory with explicit preset dependencies.
    Project {
        project: PathBuf,
        dependencies: Vec<v1::Dependency>,
        assets: Option<PathBuf>,
    },
    /// The saved assignment of an output, with effective values.
    Assignment(Box<Assignment>),
}

/// The store form of a wire assignment (the same JSON, strictly validated).
pub(super) fn store_assignment(wire: &v1::Assignment) -> Result<Assignment> {
    let config = json!({"version":WIRE_VERSION,"assignments":[wire]});
    let mut config = Config::parse(&serde_json::to_vec(&config)?)?;
    anyhow::ensure!(
        config.assignments.len() == 1,
        "one assignment expected in the wire conversion"
    );
    Ok(config.assignments.remove(0))
}

/// Waits for project analysis on a helper thread for up to `wait`.
fn inspect_within(
    subject: Subject,
    counter: &Arc<AtomicUsize>,
    wait: Duration,
) -> Result<v1::InspectV1, ErrorBody> {
    let job: Box<dyn FnOnce() -> Result<v1::InspectV1> + Send> = match subject {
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
            Box::new(move || crate::inspect_json::inspect(&project, &allowed, assets.as_deref()))
        }
        Subject::Assignment(assignment) => {
            Box::new(move || crate::inspect_json::inspect_assignment(&assignment))
        }
    };
    run_inspect(counter, wait, job)
}

fn run_inspect(
    counter: &Arc<AtomicUsize>,
    wait: Duration,
    job: impl FnOnce() -> Result<v1::InspectV1> + Send + 'static,
) -> Result<v1::InspectV1, ErrorBody> {
    let Some(permit) = Permit::acquire(counter, MAX_INSPECT_THREADS) else {
        return Err(ErrorBody::new(
            ErrorCode::Busy,
            "manager busy: too many inspect threads are running",
        ));
    };
    let (sender, receiver) = mpsc::sync_channel(1);
    // The worker can outlive the wait. A failed spawn drops its closure and permit.
    thread::Builder::new()
        .name("manager-inspect".into())
        .spawn(move || {
            let _permit = permit;
            let _ = sender.send(job());
        })
        .map_err(|error| ErrorBody::new(ErrorCode::Internal, error.to_string()))?;
    match receiver.recv_timeout(wait) {
        Ok(Ok(inspect)) => Ok(inspect),
        Ok(Err(error)) => Err(ErrorBody::new(
            ErrorCode::PreflightFailed,
            format!("{error:#}"),
        )),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(ErrorBody::new(
            ErrorCode::DeadlineExceeded,
            format!("inspect did not finish within {} s", wait.as_secs()),
        )),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(ErrorBody::new(
            ErrorCode::Internal,
            "inspect worker ended without a result",
        )),
    }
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
#[path = "../tests/manager/control_v1_unit.rs"]
mod tests;
