//! Synchronous control client with one connection per command and retries only before commit.
//!
//! Every call opens a connection, checks that the peer runs as this user,
//! performs the handshake and sends one request. Before the command is
//! committed the client retries in a new connection, pausing 10, 20, 40 … ms
//! within [`ClientOptions::retry_budget`], when:
//!
//! * connecting fails because the socket is missing, has no listener or a full
//!   backlog;
//! * sending the hello or the request fails (the newline goes last, so the
//!   manager never executes a partial frame);
//! * the manager answers `busy`;
//! * the connection closes before any reply byte, for requests that are
//!   [`Request::replayable_before_reply`].
//!
//! A reply timeout is not retried. `accept` is sent at most once: the only way
//! to send it is [`PendingOffer::accept`], which consumes the offer. A failed
//! send leaves the outcome unknown ([`ClientError::ResultLost`]). After a
//! complete send, a missing reply is [`ClientError::AcceptedPending`]; the
//! caller follows the revision in the terminal `transaction` events or
//! `status`. [`Client::quiesce`] uses its own deadline and stop certificate.
//!
//! # Examples
//!
//! ```no_run
//! use wlr_control::client::{Client, ClientOptions, Exchange};
//! use wlr_control::protocol::Request;
//!
//! # fn main() -> Result<(), wlr_control::client::ClientError> {
//! let client = Client::discover(None, ClientOptions::new("example/0.1"))?;
//! match client.begin(Request::Stop { outputs: None })? {
//!     Exchange::Done(reply) => println!("{reply:?}"),
//!     Exchange::Offered(offer) => {
//!         println!("manager offers: {}", offer.offer().meaning);
//!         let reply = offer.accept()?; // sent exactly once
//!         println!("{reply:?}");
//!     }
//! }
//! # Ok(())
//! # }
//! ```

use std::{
    io::{self, Read, Write},
    net::Shutdown,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

use serde::de::DeserializeOwned;
use serde_json::Value;

mod quiesce;
pub use quiesce::Quiescence;

use crate::{
    discovery::{self, DiscoveryError},
    framing::{FrameError, FrameReader, encode_frame},
    protocol::{
        Capability, ClientFrame, ClientHello, Contract, ErrorBody, ErrorCode, Event, Execution,
        Offer, PROTOCOL_VERSION, ProtocolRange, Reply, Request, ServerFrame, ServerHello,
    },
    transport::{self, Stream},
};

/// Timing and identity of a [`Client`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientOptions {
    /// Name and version sent in the hello (1..=128 bytes).
    pub client: String,
    /// Total time spent retrying before a command is committed (2 s).
    pub retry_budget: Duration,
    /// Whether a missing socket is retried, which covers a restart of the
    /// manager (yes). A caller that waits for the socket itself turns it off to
    /// learn of the absence from the first attempt. A socket nobody listens on
    /// is always retried: its manager may be just about to.
    pub retry_missing: bool,
    /// First pause between attempts; each later pause doubles (10 ms).
    pub first_retry_pause: Duration,
    /// Wait for the handshake reply and the first reply to a request (10 s).
    /// For [`Client::quiesce`] this caps only the handshake reply.
    pub reply_wait: Duration,
    /// Wait for the first reply to `inspect` (15 s).
    pub inspect_reply_wait: Duration,
    /// Wait for the result after `accept` (10 s).
    pub result_wait: Duration,
    /// Wait for the `quiesce` result after `accept` when `quiesce` is sent
    /// through [`Client::begin`] (12 s). [`Client::quiesce`] waits until its
    /// own deadline instead.
    pub quiesce_wait: Duration,
    /// Bound on writing one frame (5 s).
    pub write_timeout: Duration,
}

impl ClientOptions {
    /// Default timings with the given client name.
    pub fn new(client: impl Into<String>) -> Self {
        Self {
            client: client.into(),
            ..Self::default()
        }
    }
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            client: concat!("wlr-control/", env!("CARGO_PKG_VERSION")).to_owned(),
            retry_budget: Duration::from_secs(2),
            retry_missing: true,
            first_retry_pause: Duration::from_millis(10),
            reply_wait: Duration::from_secs(10),
            inspect_reply_wait: Duration::from_secs(15),
            result_wait: Duration::from_secs(10),
            quiesce_wait: Duration::from_secs(12),
            write_timeout: Duration::from_secs(5),
        }
    }
}

/// Why a client call returned without a successful reply.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The socket could not be located.
    #[error(transparent)]
    Discovery(#[from] DiscoveryError),
    /// No manager runs at this address: the socket is missing or nobody listens
    /// on it, also after the retries ([`ClientOptions::retry_missing`]). Nothing
    /// was sent.
    #[error("no wallpaper service answers at {path:?}")]
    NotRunning {
        /// Socket path.
        path: PathBuf,
        /// What connecting reported.
        #[source]
        source: io::Error,
    },
    /// Connecting failed for a reason that retrying does not fix.
    #[error("connecting to manager socket {path:?}")]
    Connect {
        /// Socket path.
        path: PathBuf,
        /// The cause.
        #[source]
        source: io::Error,
    },
    /// The peer is a process of another user.
    #[error("manager socket peer runs as UID {uid}, not this user")]
    ForeignPeer {
        /// The peer's UID.
        uid: u32,
    },
    /// Writing or reading a frame failed.
    #[error(transparent)]
    Frame(#[from] FrameError),
    /// No reply arrived in time; not retried.
    #[error("manager did not reply within {wait:?}")]
    Timeout {
        /// The elapsed wait.
        wait: Duration,
    },
    /// The manager sent a frame the protocol does not allow here.
    #[error("manager violated the control protocol: {0}")]
    Protocol(&'static str),
    /// The hello reply indicates a protocol mismatch. It may be an undecodable
    /// frame, a hello with another version, or an `unsupported-protocol` refusal.
    #[error(
        "manager does not support control protocol {PROTOCOL_VERSION} (supports {supported:?})"
    )]
    UnsupportedProtocol {
        /// The manager's supported range, if reported in the refusal.
        supported: Option<ProtocolRange>,
    },
    /// The manager did not announce the capability this request needs; nothing was sent.
    #[error("manager does not support {capability}")]
    MissingCapability {
        /// The missing capability.
        capability: Capability,
    },
    /// Refused before commit: the manager changed nothing.
    #[error("manager refused the request: {0}")]
    Refused(ErrorBody),
    /// Failed after `accept`: final; the manager reports the previous state was kept
    /// unless the message says otherwise.
    #[error("manager failed the accepted request: {0}")]
    FailedAfterAccept(ErrorBody),
    /// The result is unknown. If sending `accept` failed, it may not have reached
    /// the manager.
    #[error("the request's result was lost; check status")]
    ResultLost {
        /// What prevented the client from confirming the result.
        #[source]
        cause: Box<ClientError>,
    },
    /// The manager received `accept` and continues applying the change. For
    /// each output, follow its terminal `transaction` event at or above
    /// `revision`, or read `status`.
    #[error(
        "manager accepted the change as revision {revision}; it is still being applied, follow its transaction events or status"
    )]
    AcceptedPending {
        /// The accepted revision from the offer token.
        revision: u64,
        /// Why the client stopped waiting for the reply.
        #[source]
        cause: Box<ClientError>,
    },
    /// The connection closed before any reply to a request that must not be replayed.
    #[error(
        "manager closed the connection before replying; the request may have been applied, check status"
    )]
    ClosedBeforeReply,
    /// Retries before commit were exhausted and a manager is there: its
    /// absence is [`ClientError::NotRunning`].
    #[error("manager is busy or not responding ({attempts} attempts in {budget:?})")]
    Unavailable {
        /// Attempts made.
        attempts: u32,
        /// The retry budget.
        budget: Duration,
        /// Why the last attempt did not finish.
        #[source]
        last: Box<ClientError>,
    },
    /// `subscribe` was passed to [`Client::begin`] or [`Client::request`].
    #[error("subscribe is only available through Client::subscribe")]
    UseSubscribe,
    /// The control transport is not implemented on this platform; nothing was sent.
    #[error("the manager control socket is not supported on {os}")]
    Unsupported {
        /// The platform (`std::env::consts::OS`).
        os: &'static str,
    },
    /// [`Client::quiesce`] did not certify the stop: the pinned manager
    /// process exited before acceptance or not before the deadline, or its
    /// `quiesced` result names an impossible revision transition.
    #[error("quiesce not certified: {0}")]
    NotQuiesced(&'static str),
}

/// Outcome of [`Client::begin`].
#[derive(Debug)]
pub enum Exchange {
    /// Final reply; nothing to accept.
    Done(Reply),
    /// The manager offers a commit; nothing changes unless it is accepted.
    Offered(PendingOffer),
}

/// An offer waiting for the caller's decision.
///
/// Dropping it (or [`PendingOffer::decline`]) closes the connection without
/// accepting, so nothing is committed.
#[derive(Debug)]
#[must_use = "an offer commits nothing until it is accepted"]
pub struct PendingOffer {
    connection: Connection,
    id: u64,
    request: Request,
    offer: Offer,
    result_wait: ReplyWait,
}

#[derive(Debug)]
enum ReplyWait {
    For(Duration),
    Until(Instant),
}

impl PendingOffer {
    /// The manager's proposal.
    pub fn offer(&self) -> &Offer {
        &self.offer
    }

    /// The offered request.
    pub fn request(&self) -> &Request {
        &self.request
    }

    /// Sends `accept` once and waits for the final result.
    ///
    /// # Errors
    ///
    /// [`ClientError::FailedAfterAccept`] when the manager reports a failure,
    /// [`ClientError::ResultLost`] when sending `accept` fails or the manager
    /// sends an unexpected frame, and [`ClientError::AcceptedPending`] when
    /// a complete send is followed by a timeout, closure or read error.
    /// The client never retries after attempting to send `accept`.
    pub fn accept(self) -> Result<Reply, ClientError> {
        let Self {
            mut connection,
            id,
            request,
            offer,
            result_wait,
        } = self;
        let lost = |cause: ClientError| ClientError::ResultLost {
            cause: Box::new(cause),
        };
        let frame = encode_frame(&ClientFrame::Accept {
            id,
            token: offer.token,
        })
        .map_err(|error| lost(error.into()))?;
        connection.send(&frame).map_err(lost)?;
        connection.expect_reply(&result_wait);
        let cause = match connection.read() {
            Ok(Some(ServerFrame::Result {
                id: reply_id,
                reply,
            })) if reply_id == id && request.expects(&reply) => return Ok(reply),
            Ok(Some(ServerFrame::Error { error, .. })) => {
                return Err(ClientError::FailedAfterAccept(error));
            }
            Ok(Some(_)) => {
                return Err(lost(ClientError::Protocol("unexpected frame after accept")));
            }
            Ok(None) => ClientError::ClosedBeforeReply,
            Err(error) => error,
        };
        match result_wait {
            ReplyWait::For(_) => Err(ClientError::AcceptedPending {
                revision: offer.token,
                cause: Box::new(cause),
            }),
            // Pinned quiesce interprets a lost result against its own deadline.
            ReplyWait::Until(_) => Err(lost(cause)),
        }
    }

    /// Closes the connection without accepting; nothing is committed.
    pub fn decline(self) {}
}

/// A control protocol client bound to one socket path.
#[derive(Debug)]
pub struct Client {
    socket: PathBuf,
    /// Another path to the same socket to connect through.
    through: Option<PathBuf>,
    options: ClientOptions,
    next_id: AtomicU64,
}

impl Client {
    /// A client for an explicit socket path.
    pub fn new(socket: impl Into<PathBuf>, options: ClientOptions) -> Self {
        Self {
            socket: socket.into(),
            through: None,
            options,
            next_id: AtomicU64::new(1),
        }
    }

    /// Connects through `path`, which leads to the same socket, such as a
    /// descriptor that pins it. Errors still name the socket itself.
    #[must_use]
    pub fn through(mut self, path: impl Into<PathBuf>) -> Self {
        self.through = Some(path.into());
        self
    }

    /// A client for the socket found by [`discovery::discover`]
    /// (`state_dir` > `$WLR_CONTROL_SOCKET` > runtime link).
    ///
    /// # Errors
    ///
    /// [`ClientError::Discovery`] when no usable source is configured. A
    /// manager that is not running is not an error here.
    pub fn discover(state_dir: Option<&Path>, options: ClientOptions) -> Result<Self, ClientError> {
        let endpoint = discovery::discover(state_dir)?;
        Ok(Self::new(endpoint.into_path(), options))
    }

    /// The socket path.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// The options.
    pub fn options(&self) -> &ClientOptions {
        &self.options
    }

    /// Performs only the handshake and returns the manager's hello.
    ///
    /// # Errors
    ///
    /// Connection, peer, handshake and retry-exhaustion errors.
    pub fn hello(&self) -> Result<ServerHello, ClientError> {
        let (_connection, hello, ()) =
            self.with_retry(|| self.open(Contract::PROTOCOL, None, |_| Ok(())))?;
        Ok(hello)
    }

    /// Sends one request and returns the final reply, accepting an offer once.
    ///
    /// # Errors
    ///
    /// As [`Client::begin`] and [`PendingOffer::accept`].
    pub fn request(&self, request: Request) -> Result<Reply, ClientError> {
        match self.begin(request)? {
            Exchange::Done(reply) => Ok(reply),
            Exchange::Offered(offer) => offer.accept(),
        }
    }

    /// Sends one request and returns its reply or the manager's offer.
    ///
    /// # Errors
    ///
    /// [`ClientError::Refused`] when the manager refuses before commit,
    /// [`ClientError::UnsupportedProtocol`] when the handshake reveals an
    /// incompatible manager,
    /// [`ClientError::MissingCapability`] when the handshake lacks the request's
    /// capability, [`ClientError::NotRunning`] or [`ClientError::Unavailable`]
    /// when retries are exhausted,
    /// [`ClientError::Timeout`], [`ClientError::Protocol`],
    /// [`ClientError::UseSubscribe`] for `subscribe`, and connection errors.
    pub fn begin(&self, request: Request) -> Result<Exchange, ClientError> {
        if matches!(request, Request::Subscribe { .. }) {
            return Err(ClientError::UseSubscribe);
        }
        let wait = match request {
            Request::Inspect { .. } => self.options.inspect_reply_wait,
            _ => self.options.reply_wait,
        };
        let result_wait = match request {
            Request::Quiesce {} => self.options.quiesce_wait,
            _ => self.options.result_wait,
        };
        let (id, request, frame) = self.encode(request)?;
        let (connection, first) = self.with_retry(|| self.attempt(id, &request, &frame, wait))?;
        match first {
            ServerFrame::Result {
                id: reply_id,
                reply,
            } if reply_id == id => {
                if request.expects(&reply) {
                    Ok(Exchange::Done(reply))
                } else {
                    Err(ClientError::Protocol(
                        "result type does not match the request",
                    ))
                }
            }
            ServerFrame::Offer {
                id: reply_id,
                offer,
            } if reply_id == id => {
                if request.execution() == Execution::Offer {
                    Ok(Exchange::Offered(PendingOffer {
                        connection,
                        id,
                        request,
                        offer,
                        result_wait: ReplyWait::For(result_wait),
                    }))
                } else {
                    Err(ClientError::Protocol(
                        "offer for a request that commits without one",
                    ))
                }
            }
            ServerFrame::Result { .. } | ServerFrame::Offer { .. } => {
                Err(ClientError::Protocol("reply id does not match the request"))
            }
            _ => Err(ClientError::Protocol(
                "unexpected frame in reply to a request",
            )),
        }
    }

    /// Opens an event stream. The first event is always a [`Event::Snapshot`].
    ///
    /// # Errors
    ///
    /// As [`Client::begin`]; `busy` (subscriber limit) is retried within the budget.
    pub fn subscribe(&self) -> Result<Subscription, ClientError> {
        let (id, request, frame) = self.encode(Request::Subscribe { pictures: false })?;
        let (mut connection, first) =
            self.with_retry(|| self.attempt(id, &request, &frame, self.options.reply_wait))?;
        match first {
            ServerFrame::Event(event @ Event::Snapshot { .. }) => {
                connection.expect_by_never();
                Ok(Subscription {
                    connection,
                    pending: Some(event),
                    finished: false,
                })
            }
            _ => Err(ClientError::Protocol(
                "subscription must start with a snapshot event",
            )),
        }
    }

    /// Subscribes as a program outside this release does: over the core, with
    /// events left as the manager wrote them. Returns the manager's name too.
    ///
    /// # Errors
    ///
    /// As [`Client::subscribe`]. A manager from before the core refuses the
    /// hello with `invalid-request`, as any manager does a hello that came late.
    pub fn subscribe_core(&self, pictures: bool) -> Result<(String, CoreEvents), ClientError> {
        let (_, request, frame) = self.encode(Request::Subscribe { pictures })?;
        self.with_retry(|| {
            let (mut connection, hello, ()) = match self.open(Contract::CORE, None, |_| Ok(()))? {
                Attempt::Done(opened) => opened,
                Attempt::Retry(cause) => return Ok(Attempt::Retry(cause)),
            };
            if let Some(capability) = request.required_capability()
                && !hello.supports(&capability)
            {
                return Err(ClientError::MissingCapability { capability });
            }
            if let Err(error) = connection.send(&frame) {
                return Ok(Attempt::Retry(error));
            }
            connection.expect_reply(&ReplyWait::For(self.options.reply_wait));
            let mut events = CoreEvents {
                connection,
                pending: None,
            };
            match events.next() {
                Some(Ok(first)) => events.pending = Some(first),
                Some(Err(ClientError::Refused(error))) if error.code == ErrorCode::Busy => {
                    return Ok(Attempt::Retry(ClientError::Refused(error)));
                }
                Some(Err(error)) => return Err(error),
                None => return Ok(Attempt::Retry(ClientError::ClosedBeforeReply)),
            }
            events.connection.expect_by_never();
            Ok(Attempt::Done((hello.server, events)))
        })
    }

    fn encode(&self, request: Request) -> Result<(u64, Request, Vec<u8>), ClientError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = ClientFrame::Request { id, request };
        let bytes = encode_frame(&frame)?;
        let ClientFrame::Request { request, .. } = frame else {
            unreachable!("the frame was built as a request just above");
        };
        Ok((id, request, bytes))
    }

    /// Runs `attempt` until it finishes, fails fatally, or the retry budget is spent.
    fn with_retry<T>(
        &self,
        attempt: impl FnMut() -> Result<Attempt<T>, ClientError>,
    ) -> Result<T, ClientError> {
        self.with_retry_within(self.options.retry_budget, attempt)
    }

    /// [`Client::with_retry`] with an explicit budget.
    fn with_retry_within<T>(
        &self,
        budget: Duration,
        mut attempt: impl FnMut() -> Result<Attempt<T>, ClientError>,
    ) -> Result<T, ClientError> {
        let deadline = Instant::now() + budget;
        let mut pause = self.options.first_retry_pause;
        let mut attempts = 1_u32;
        loop {
            match attempt()? {
                Attempt::Done(value) => return Ok(value),
                Attempt::Retry(cause) => {
                    let spent = Instant::now() + pause > deadline;
                    match cause {
                        ClientError::NotRunning { ref source, .. }
                            if spent
                                || !self.options.retry_missing
                                    && source.kind() == io::ErrorKind::NotFound =>
                        {
                            return Err(cause);
                        }
                        cause if spent => {
                            return Err(ClientError::Unavailable {
                                attempts,
                                budget,
                                last: Box::new(cause),
                            });
                        }
                        _ => {}
                    }
                    thread::sleep(pause);
                    pause = pause.saturating_mul(2);
                    attempts += 1;
                }
            }
        }
    }

    /// Connects, checks the peer, runs `pin` and performs the handshake.
    /// If set, `deadline` caps both the send and the wait for the hello.
    fn open<P>(
        &self,
        contract: Contract,
        deadline: Option<Instant>,
        pin: impl FnOnce(&Stream) -> Result<P, ClientError>,
    ) -> Result<Attempt<(Connection, ServerHello, P)>, ClientError> {
        let stream = match transport::connect(
            self.through.as_ref().unwrap_or(&self.socket),
            &self.socket,
        )? {
            Attempt::Done(stream) => stream,
            Attempt::Retry(cause) => return Ok(Attempt::Retry(cause)),
        };
        transport::check_peer(&stream)?;
        let pinned = pin(&stream)?;
        let mut connection = Connection::new(stream);
        let hello = encode_frame(&ClientFrame::Hello(ClientHello::speaking(
            contract,
            self.options.client.clone(),
        )))?;
        self.set_write_timeout(connection.stream(), deadline)?;
        if let Err(error) = connection.send(&hello) {
            return Ok(Attempt::Retry(error));
        }
        let wait = self.options.reply_wait;
        let hello_wait = match deadline {
            Some(deadline) => {
                let hello_deadline = Instant::now().checked_add(wait).unwrap_or(deadline);
                ReplyWait::Until(hello_deadline.min(deadline))
            }
            None => ReplyWait::For(wait),
        };
        connection.expect_reply(&hello_wait);
        let reply = connection.read().map_err(|error| match error {
            ClientError::Frame(FrameError::Decode(_)) => {
                ClientError::UnsupportedProtocol { supported: None }
            }
            error => error,
        })?;
        match reply {
            // Nothing can have executed before the handshake completed.
            None => Ok(Attempt::Retry(ClientError::ClosedBeforeReply)),
            Some(ServerFrame::Hello(hello)) if hello.contract == contract => {
                Ok(Attempt::Done((connection, hello, pinned)))
            }
            Some(ServerFrame::Hello(_)) => {
                Err(ClientError::UnsupportedProtocol { supported: None })
            }
            Some(ServerFrame::Error { error, .. }) => match error.code {
                ErrorCode::Busy => Ok(Attempt::Retry(ClientError::Refused(error))),
                ErrorCode::UnsupportedProtocol => Err(ClientError::UnsupportedProtocol {
                    supported: error.supported,
                }),
                _ => Err(ClientError::Refused(error)),
            },
            Some(_) => Err(ClientError::Protocol("expected hello")),
        }
    }

    fn set_write_timeout(
        &self,
        stream: &Stream,
        deadline: Option<Instant>,
    ) -> Result<(), ClientError> {
        let mut wait = self.options.write_timeout;
        if let Some(deadline) = deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(ClientError::NotQuiesced(
                    "deadline elapsed before the manager offered quiesce",
                ));
            }
            wait = wait.min(left);
        }
        stream
            .set_write_timeout(Some(wait))
            .map_err(FrameError::Io)?;
        Ok(())
    }

    /// One attempt: handshake, capability check, request, first reply frame.
    fn attempt(
        &self,
        id: u64,
        request: &Request,
        frame: &[u8],
        wait: Duration,
    ) -> Result<Attempt<(Connection, ServerFrame)>, ClientError> {
        Ok(
            match self.attempt_pinned(id, request, frame, ReplyWait::For(wait), |_| Ok(()))? {
                Attempt::Done((connection, first, ())) => Attempt::Done((connection, first)),
                Attempt::Retry(cause) => Attempt::Retry(cause),
            },
        )
    }

    /// [`Client::attempt`] with `pin` run on the connected stream before the
    /// hello. An absolute deadline covers the handshake and first reply.
    fn attempt_pinned<P>(
        &self,
        id: u64,
        request: &Request,
        frame: &[u8],
        wait: ReplyWait,
        pin: impl FnOnce(&Stream) -> Result<P, ClientError>,
    ) -> Result<Attempt<(Connection, ServerFrame, P)>, ClientError> {
        let deadline = match wait {
            ReplyWait::For(_) => None,
            ReplyWait::Until(deadline) => Some(deadline),
        };
        let (mut connection, hello, pinned) = match self.open(Contract::PROTOCOL, deadline, pin)? {
            Attempt::Done(opened) => opened,
            Attempt::Retry(cause) => return Ok(Attempt::Retry(cause)),
        };
        if let Some(capability) = request.required_capability()
            && !hello.supports(&capability)
        {
            return Err(ClientError::MissingCapability { capability });
        }
        if deadline.is_some() {
            self.set_write_timeout(connection.stream(), deadline)?;
        }
        if let Err(error) = connection.send(frame) {
            // The newline is written last: a failed send delivered no complete frame.
            return Ok(Attempt::Retry(error));
        }
        connection.expect_reply(&wait);
        match connection.read()? {
            None if request.replayable_before_reply() => {
                Ok(Attempt::Retry(ClientError::ClosedBeforeReply))
            }
            None => Err(ClientError::ClosedBeforeReply),
            Some(ServerFrame::Error {
                id: reply_id,
                error,
            }) => {
                if reply_id.is_some_and(|reply_id| reply_id != id) {
                    Err(ClientError::Protocol("error id does not match the request"))
                } else if error.code == ErrorCode::Busy {
                    // `busy` is only sent before execution starts.
                    Ok(Attempt::Retry(ClientError::Refused(error)))
                } else {
                    Err(ClientError::Refused(error))
                }
            }
            Some(first) => Ok(Attempt::Done((connection, first, pinned))),
        }
    }
}

/// An event stream opened by [`Client::subscribe`].
///
/// Yields events until the manager closes the connection (`None`). A
/// [`Event::Lagged`] is followed by a fresh [`Event::Snapshot`]. Reads block;
/// use [`Subscription::closer`] to end it from another thread.
#[derive(Debug)]
pub struct Subscription {
    connection: Connection,
    pending: Option<Event>,
    finished: bool,
}

impl Subscription {
    /// A handle that ends this subscription from another thread.
    ///
    /// # Errors
    ///
    /// If the socket cannot be duplicated.
    pub fn closer(&self) -> io::Result<SubscriptionCloser> {
        Ok(SubscriptionCloser {
            stream: self.connection.stream().try_clone()?,
        })
    }
}

impl Iterator for Subscription {
    type Item = Result<Event, ClientError>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(event) = self.pending.take() {
            return Some(Ok(event));
        }
        if self.finished {
            return None;
        }
        let frame = loop {
            match self.connection.read() {
                Ok(Some(ServerFrame::Event(Event::Unknown))) => {}
                frame => break frame,
            }
        };
        let item = match frame {
            Ok(Some(ServerFrame::Event(event))) => return Some(Ok(event)),
            Ok(None) => None,
            Ok(Some(ServerFrame::Error { error, .. })) => Some(Err(ClientError::Refused(error))),
            Ok(Some(_)) => Some(Err(ClientError::Protocol(
                "unexpected frame in a subscription",
            ))),
            Err(error) => Some(Err(error)),
        };
        self.finished = true;
        item
    }
}

/// Events of [`Client::subscribe_core`]: JSON objects with a `type`, until the
/// manager closes the connection.
#[derive(Debug)]
pub struct CoreEvents {
    connection: Connection,
    /// The first event, read to know that the subscription stands.
    pending: Option<Value>,
}

impl Iterator for CoreEvents {
    type Item = Result<Value, ClientError>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(event) = self.pending.take() {
            return Some(Ok(event));
        }
        let mut frame = match self.connection.read::<Value>().transpose()? {
            Ok(frame) => frame,
            Err(error) => return Some(Err(error)),
        };
        if let Some(event) = frame.get_mut("event") {
            return Some(Ok(event.take()));
        }
        Some(Err(match serde_json::from_value(frame) {
            Ok(ServerFrame::Error { error, .. }) => ClientError::Refused(error),
            _ => ClientError::Protocol("unexpected frame in a subscription"),
        }))
    }
}

/// Ends a [`Subscription`] from another thread: its iterator then returns `None`.
#[derive(Debug)]
pub struct SubscriptionCloser {
    stream: Stream,
}

impl SubscriptionCloser {
    /// Shuts the connection down.
    ///
    /// # Errors
    ///
    /// If the shutdown call fails (an already closed socket is not an error).
    pub fn close(&self) -> io::Result<()> {
        match self.stream.shutdown(Shutdown::Both) {
            Err(error) if error.kind() != io::ErrorKind::NotConnected => Err(error),
            _ => Ok(()),
        }
    }
}

/// Outcome of one attempt that ended before the manager could commit anything.
pub(crate) enum Attempt<T> {
    Done(T),
    /// Safe to send again; the error says why this attempt did not finish.
    Retry(ClientError),
}

/// A connected, peer-checked stream with a frame reader and a reply deadline.
#[derive(Debug)]
struct Connection {
    reader: FrameReader<DeadlineStream>,
}

impl Connection {
    fn new(stream: Stream) -> Self {
        Self {
            reader: FrameReader::new(DeadlineStream {
                stream,
                deadline: None,
                wait: Duration::ZERO,
            }),
        }
    }

    fn stream(&self) -> &Stream {
        &self.reader.get_ref().stream
    }

    /// Reads must complete within the given duration or by the given deadline.
    fn expect_reply(&mut self, wait: &ReplyWait) {
        let now = Instant::now();
        let (deadline, wait) = match *wait {
            ReplyWait::For(wait) => (now + wait, wait),
            ReplyWait::Until(deadline) => (deadline, deadline.saturating_duration_since(now)),
        };
        let stream = self.reader.get_mut();
        stream.deadline = Some(deadline);
        stream.wait = wait;
    }

    /// Reads block without a deadline (subscriptions).
    fn expect_by_never(&mut self) {
        self.reader.get_mut().deadline = None;
    }

    fn send(&mut self, frame: &[u8]) -> Result<(), ClientError> {
        let stream = &mut self.reader.get_mut().stream;
        stream
            .write_all(frame)
            .and_then(|()| stream.flush())
            .map_err(|error| ClientError::Frame(FrameError::Io(error)))
    }

    /// The next frame, `None` when the peer closed (or reset) before any byte of it.
    fn read<T: DeserializeOwned>(&mut self) -> Result<Option<T>, ClientError> {
        match self.reader.read() {
            Ok(frame) => Ok(frame),
            Err(FrameError::Io(error))
                if error.kind() == io::ErrorKind::ConnectionReset
                    && !self.reader.has_buffered() =>
            {
                Ok(None)
            }
            Err(FrameError::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Err(ClientError::Timeout {
                    wait: self.reader.get_ref().wait,
                })
            }
            Err(error) => Err(error.into()),
        }
    }
}

/// A stream whose reads fail with `TimedOut` once the deadline has passed.
#[derive(Debug)]
struct DeadlineStream {
    stream: Stream,
    deadline: Option<Instant>,
    /// The wait the deadline was set from, for error messages.
    wait: Duration,
}

impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.deadline {
            None => self.stream.set_read_timeout(None)?,
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                self.stream.set_read_timeout(Some(remaining))?;
            }
        }
        self.stream.read(buf)
    }
}
