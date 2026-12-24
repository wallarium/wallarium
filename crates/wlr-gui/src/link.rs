//! The connection to the manager, run on background threads.
//!
//! The UI thread never touches a socket. [`ManagerLink`] owns three threads:
//!
//! * **watcher** — handshake, outputs and a verified event subscription; on loss it
//!   reports [`LinkEvent::Offline`] and reconnects: to a manager that is not
//!   running as soon as its socket appears, otherwise also with a growing pause
//!   (0.5 s … 5 s).
//! * **commands** — mutating requests, strictly one after another in the order
//!   the user made them; offers are accepted once (the user already confirmed
//!   the action in the UI).
//! * **reader** — `status`, `inspect` and `list-outputs`: foreground reads precede
//!   background verdict prefetch, which is dropped while the manager is offline.
//!
//! Results arrive through the sink closure given to [`ManagerLink::start`];
//! the GUI forwards them to its event loop.

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

use wlr_control::{
    client::{Client, ClientError, ClientOptions, Exchange, SubscriptionCloser},
    discovery::{DiscoveryError, RUNTIME_DIR_ENV, SOCKET_ENV},
    protocol::{
        Capability, Dependency, ErrorCode, Event, Inspect, OutputInfo, RejectionCode, Reply,
        Request, ServerHello, Status, WallpaperAudio,
    },
    socket_watch::{SocketWatch, Waker},
};

use crate::tr;

/// First pause before trying a failing manager again; doubles up to [`MAX_RECONNECT_PAUSE`].
const FIRST_RECONNECT_PAUSE: Duration = Duration::from_millis(500);
/// Longest pause between reconnection attempts.
const MAX_RECONNECT_PAUSE: Duration = Duration::from_secs(5);
/// Most queued background inspections.
const MAX_BACKGROUND_JOBS: usize = 4096;

/// Capabilities required by the GUI's protocol 3 contract.
pub const REQUIRED_CAPABILITIES: [Capability; 15] = [
    Capability::Status,
    Capability::Subscribe,
    Capability::ListOutputs,
    Capability::Inspect,
    Capability::SetAssignment,
    Capability::WallpaperAudio,
    Capability::RemoveAssignment,
    Capability::SetProperty,
    Capability::SelectPreset,
    Capability::ResetProperties,
    Capability::Settings,
    Capability::Fit,
    Capability::PlaybackRate,
    Capability::AssignmentPrecondition,
    Capability::TransactionTerminal,
];

/// Identifies a command or foreground read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Ticket(pub u64);

/// Identifies the subscription period on which a request depends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Generation(pub u64);

#[derive(Clone, Copy, PartialEq, Eq)]
struct SocketIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    // Without a pinned inode, also check for reuse after a manager exits.
    #[cfg(all(unix, not(target_os = "linux")))]
    changed: (i64, i64),
}

impl SocketIdentity {
    #[cfg(unix)]
    fn of(metadata: &std::fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};

        metadata.file_type().is_socket().then(|| Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            #[cfg(not(target_os = "linux"))]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    #[cfg(unix)]
    fn at(path: &Path) -> Option<Self> {
        Self::of(&std::fs::metadata(path).ok()?)
    }

    #[cfg(not(unix))]
    fn at(_path: &Path) -> Option<Self> {
        None
    }
}

struct Endpoint {
    identity: SocketIdentity,
    connect_to: PathBuf,
    #[cfg(target_os = "linux")]
    _pin: std::fs::File,
}

impl Endpoint {
    /// Pins the manager instance behind `path`. The error says why it cannot.
    #[cfg(target_os = "linux")]
    fn open(path: &Path) -> Result<Self, String> {
        use rustix::fs::{Mode, OFlags, open};
        use std::os::fd::AsRawFd;

        // Linux connects by inode after following the pathname. The procfs
        // path keeps every retry on this inode even if discovery changes.
        let pin = std::fs::File::from(
            open(path, OFlags::PATH | OFlags::CLOEXEC, Mode::empty())
                .map_err(|error| format!("open: {error}"))?,
        );
        let metadata = pin.metadata().map_err(|error| format!("stat: {error}"))?;
        let identity = SocketIdentity::of(&metadata).ok_or("not a socket")?;
        let connect_to = PathBuf::from(format!("/proc/self/fd/{}", pin.as_raw_fd()));
        if SocketIdentity::at(&connect_to) != Some(identity) {
            return Err(format!(
                "{} does not lead to the socket (is /proc mounted?)",
                connect_to.display()
            ));
        }
        Ok(Self {
            identity,
            connect_to,
            _pin: pin,
        })
    }

    /// Pins the manager instance behind `path`. The error says why it cannot.
    #[cfg(all(unix, not(target_os = "linux")))]
    fn open(path: &Path) -> Result<Self, String> {
        let connect_to =
            std::fs::canonicalize(path).map_err(|error| format!("canonicalize: {error}"))?;
        let identity = SocketIdentity::at(&connect_to).ok_or("not a socket")?;
        Ok(Self {
            identity,
            connect_to,
        })
    }

    #[cfg(not(unix))]
    fn open(_path: &Path) -> Result<Self, String> {
        Err("socket pinning needs Unix".to_owned())
    }

    fn is_at(&self, path: &Path) -> bool {
        SocketIdentity::at(path) == Some(self.identity)
            && SocketIdentity::at(&self.connect_to) == Some(self.identity)
    }
}

/// What the link reports to the UI.
#[derive(Debug, Clone)]
pub enum LinkEvent {
    /// Trying to reach the manager.
    Connecting,
    /// The event subscription is established.
    Online {
        /// The manager's handshake.
        hello: ServerHello,
        /// Generation of the new subscription.
        generation: Generation,
    },
    /// The manager cannot be reached; the link keeps retrying.
    Offline(Failure),
    /// A status snapshot from the subscription.
    Status(Status),
    /// The result of a one-off status read.
    StatusRead {
        /// The request this snapshot answers.
        ticket: Ticket,
        /// Generation at the time of the request.
        generation: Generation,
        /// Fresh status, if the manager answered.
        status: Option<Status>,
    },
    /// Desktop outputs.
    Outputs {
        /// Generation at the time of the request.
        generation: Generation,
        /// The desktop's outputs.
        outputs: Vec<OutputInfo>,
    },
    /// A transaction phase of an output.
    Transaction {
        /// Output name.
        output: String,
        /// Phase.
        phase: wlr_control::protocol::TransactionPhase,
        /// Failure detail.
        message: Option<String>,
        /// Revision of the saved change.
        revision: u64,
        /// `failed`: why, including when the output needs `recover`.
        code: Option<wlr_control::protocol::RejectedCode>,
        /// `committed`: first frame or live.
        applied: Option<wlr_control::protocol::Applied>,
    },
    /// The subscription lost events (`lagged`); a full snapshot follows as
    /// [`LinkEvent::Status`].
    Lagged,
    /// Result of a command.
    Done {
        /// The command.
        ticket: Ticket,
        /// The request kind (`set-assignment`, …).
        kind: &'static str,
        /// Reply, accepted change still in progress, or failure.
        result: Result<Reply, Failure>,
    },
    /// Result of an inspection.
    Inspected {
        /// Generation at the time of the request.
        generation: Generation,
        /// Foreground inspection identifier, for ignoring a superseded reply.
        ticket: Option<Ticket>,
        /// The project.
        project: PathBuf,
        /// The output whose saved assignment was inspected (its effective
        /// values and their sources), `None` for the project alone.
        output: Option<String>,
        /// Analysis or failure.
        result: Result<Box<Inspect>, Failure>,
    },
}

/// Why a request returned without a successful reply, in terms the UI can explain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// What happened.
    pub kind: FailureKind,
    /// Manager error code, when it refused or failed the request.
    pub code: Option<ErrorCode>,
    /// Which property check failed, with [`ErrorCode::PropertyRejected`].
    pub rejection: Option<RejectionCode>,
    /// Details: the manager's message or the client error text.
    pub message: String,
    /// With [`ErrorCode::Conflict`]: the target's current assignment
    /// (`None`: it has none). `None` with every other failure.
    pub current: Option<Box<wlr_control::protocol::Assignment>>,
    /// With [`ErrorCode::Conflict`] for `set-wallpaper-audio`: the wallpaper's
    /// current canonical audio (`{}` on the wire means default audio).
    /// `None` with every other failure.
    pub audio: Option<WallpaperAudio>,
}

/// Category of a [`Failure`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailureKind {
    /// No manager runs; nothing changed.
    NotRunning,
    /// Where the manager's socket is cannot be determined: a setting or a
    /// directory must be corrected; nothing changed.
    NoAddress,
    /// The manager is unreachable or busy; nothing changed.
    Unavailable,
    /// The client did not receive a reply in time; the outcome may be unknown.
    TimedOut,
    /// The manager refused before committing; nothing changed.
    Refused,
    /// The manager failed after `accept`; the previous state was kept.
    Failed,
    /// The accept was sent and the result is still pending.
    Pending {
        /// Follow this accepted revision in the subscription.
        revision: u64,
    },
    /// The result after `accept` was lost; the outcome is unknown.
    Lost,
    /// Protocol or other unexpected error.
    Other,
}

/// Why the window is offline, for the banner over it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Offline {
    /// No manager runs (no socket, nobody listening).
    NotRunning,
    /// The socket's address cannot be determined: whether a manager runs is
    /// unknown, and trying again alone does not help.
    NoAddress,
    /// The connection was lost or refused; reconnecting.
    Lost,
    /// The manager speaks another protocol version (decision
    /// `protocol/v2-without-groups`): «manager of another version».
    OtherVersion,
}

impl Offline {
    /// The banner of a connection failure.
    pub fn of(failure: &Failure) -> Self {
        if failure.code == Some(wlr_control::protocol::ErrorCode::UnsupportedProtocol) {
            return Self::OtherVersion;
        }
        match failure.kind {
            FailureKind::NotRunning => Self::NotRunning,
            FailureKind::NoAddress => Self::NoAddress,
            _ => Self::Lost,
        }
    }

    /// `Backend.offline-kind`: 0 not running, 1 and 2 lost, 3 another version,
    /// 4 no address.
    pub fn code(self) -> i32 {
        match self {
            Self::NotRunning => 0,
            Self::Lost => 2,
            Self::OtherVersion => 3,
            Self::NoAddress => 4,
        }
    }
}

impl From<ClientError> for Failure {
    fn from(error: ClientError) -> Self {
        let message = match &error {
            ClientError::Discovery(error) => no_address(error),
            error => error_chain(error),
        };
        let (kind, code) = match &error {
            ClientError::NotRunning { .. } => (FailureKind::NotRunning, None),
            ClientError::Discovery(_) => (FailureKind::NoAddress, None),
            ClientError::Connect { .. } | ClientError::Unavailable { .. } => {
                (FailureKind::Unavailable, None)
            }
            ClientError::Timeout { .. } => (FailureKind::TimedOut, None),
            ClientError::Refused(body) => {
                return Self {
                    kind: FailureKind::Refused,
                    code: Some(body.code),
                    rejection: body.rejection,
                    message: body.message.clone(),
                    current: body.assignment.clone(),
                    audio: body.audio.as_deref().cloned(),
                };
            }
            ClientError::FailedAfterAccept(body) => {
                return Self {
                    kind: FailureKind::Failed,
                    code: Some(body.code),
                    rejection: body.rejection,
                    message: body.message.clone(),
                    current: None,
                    audio: None,
                };
            }
            ClientError::AcceptedPending { revision, .. } => (
                FailureKind::Pending {
                    revision: *revision,
                },
                None,
            ),
            ClientError::ResultLost { .. } | ClientError::ClosedBeforeReply => {
                (FailureKind::Lost, None)
            }
            ClientError::UnsupportedProtocol { .. } => {
                (FailureKind::Other, Some(ErrorCode::UnsupportedProtocol))
            }
            ClientError::MissingCapability { .. } => {
                (FailureKind::Other, Some(ErrorCode::NotSupported))
            }
            _ => (FailureKind::Other, None),
        };
        Self {
            kind,
            code,
            rejection: None,
            message,
            current: None,
            audio: None,
        }
    }
}

/// Why the address is unknown and what to correct, in the interface language.
fn no_address(error: &DiscoveryError) -> String {
    match error {
        DiscoveryError::NotConfigured => tr!(
            "{} is not set in the environment. Open the app from your desktop session, or set {} to the path of the service socket.",
            RUNTIME_DIR_ENV,
            SOCKET_ENV
        ),
        DiscoveryError::NotAbsolute { what, path } => {
            tr!("{} must be an absolute path: {}", what, path.display())
        }
        DiscoveryError::NotPrivate { path } => tr!(
            "The folder {} must belong to you and be closed to other users (mode 0700).",
            path.display()
        ),
        DiscoveryError::Io { path, source, .. } => {
            tr!("Could not check the folder {}: {}", path.display(), source)
        }
        DiscoveryError::Unsupported { os } => {
            tr!("The wallpaper service is not supported on {} yet.", os)
        }
    }
}

fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

/// One `inspect` job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectJob {
    /// Absolute project directory.
    pub project: PathBuf,
    /// Dependency roots for presets.
    pub dependencies: Vec<Dependency>,
    /// Assets directory.
    pub assets: Option<PathBuf>,
    /// Inspect the saved assignment of this output instead: the reply
    /// carries the effective values and their sources (`value`, `source`).
    /// `project` then only labels the result.
    pub output: Option<String>,
}

impl InspectJob {
    /// The request for a saved assignment, labeled with the catalog project.
    pub fn for_output(project: PathBuf, output: String) -> Self {
        Self {
            project,
            dependencies: Vec::new(),
            assets: None,
            output: Some(output),
        }
    }

    /// The wire request needs either a project or an output.
    pub fn request(&self) -> Request {
        Request::Inspect {
            project: self.output.is_none().then(|| self.project.clone()),
            output: self.output.clone(),
            dependencies: self.dependencies.clone(),
            assets: self.assets.clone(),
        }
    }
}

#[derive(Debug)]
enum ReadJob {
    Status {
        ticket: Ticket,
        generation: Generation,
        in_subscription: bool,
    },
    Outputs(Generation),
    Inspect(InspectJob, Option<Ticket>, Generation),
    ApplyInspect(InspectJob, Ticket, Generation),
}

#[derive(Default)]
struct Queues {
    commands: VecDeque<Command>,
    foreground: VecDeque<ReadJob>,
    background: VecDeque<(InspectJob, Generation)>,
}

struct Command {
    ticket: Ticket,
    request: Request,
    generation: Option<Generation>,
}

type Sink = Box<dyn Fn(LinkEvent) + Send + Sync>;

struct Shared {
    socket: Option<PathBuf>,
    client_name: String,
    sink: Sink,
    stop: AtomicBool,
    online: AtomicBool,
    generation: AtomicU64,
    endpoint: Mutex<Option<(Generation, Arc<Endpoint>)>>,
    queues: Mutex<Queues>,
    commands_ready: Condvar,
    reads_ready: Condvar,
    /// Ends the watcher's wait: a stop, a reconnect request or a command that
    /// found nobody.
    waker: Waker,
    closer: Mutex<Option<SubscriptionCloser>>,
    next_ticket: AtomicU64,
}

/// Background connection to the manager. Dropping it stops the threads
/// (without waiting for a blocked request to time out).
pub struct ManagerLink {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for ManagerLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagerLink")
            .field("socket", &self.shared.socket)
            .finish_non_exhaustive()
    }
}

impl ManagerLink {
    /// Starts the threads. `socket` overrides discovery (`$WLR_CONTROL_SOCKET`,
    /// then the runtime link); `sink` receives every [`LinkEvent`] on a
    /// background thread.
    ///
    /// # Errors
    ///
    /// If a thread cannot be spawned or no descriptors are left.
    pub fn start(
        socket: Option<PathBuf>,
        client_name: &str,
        sink: impl Fn(LinkEvent) + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            socket,
            client_name: client_name.to_owned(),
            sink: Box::new(sink),
            stop: AtomicBool::new(false),
            online: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            endpoint: Mutex::new(None),
            queues: Mutex::new(Queues::default()),
            commands_ready: Condvar::new(),
            reads_ready: Condvar::new(),
            waker: Waker::new()?,
            closer: Mutex::new(None),
            next_ticket: AtomicU64::new(1),
        });
        for (name, body) in [
            ("wlr-link-watch", watcher as fn(&Shared)),
            ("wlr-link-cmd", command_worker),
            ("wlr-link-read", read_worker),
        ] {
            let shared = Arc::clone(&shared);
            thread::Builder::new()
                .name(name.into())
                .spawn(move || body(&shared))?;
        }
        Ok(Self { shared })
    }

    /// Queues a command; its result arrives as [`LinkEvent::Done`] with the returned ticket.
    pub fn send(&self, request: Request) -> Ticket {
        self.queue_command(request, None)
    }

    /// Queues a command that depends on a snapshot from this subscription.
    pub fn send_in_generation(&self, request: Request, generation: Generation) -> Ticket {
        self.queue_command(request, Some(generation))
    }

    /// Whether the watcher still has this subscription generation.
    pub fn is_current_generation(&self, generation: Generation) -> bool {
        self.shared.generation() == generation
    }

    fn queue_command(&self, request: Request, generation: Option<Generation>) -> Ticket {
        let ticket = Ticket(self.shared.next_ticket.fetch_add(1, Ordering::Relaxed));
        self.shared
            .queues
            .lock()
            .expect("link queue lock poisoned")
            .commands
            .push_back(Command {
                ticket,
                request,
                generation,
            });
        self.shared.commands_ready.notify_one();
        ticket
    }

    /// Inspects the selected project ahead of everything else, returning the reply's ticket.
    pub fn inspect_now(&self, job: InspectJob) -> Ticket {
        let ticket = Ticket(self.shared.next_ticket.fetch_add(1, Ordering::Relaxed));
        let generation = self.shared.generation();
        let mut queues = self.shared.queues.lock().expect("link queue lock poisoned");
        // Only the latest selection matters (a target re-read and a project
        // inspection do not replace each other).
        queues.foreground.retain(|queued| {
            !matches!(queued, ReadJob::Inspect(other, _, _) if other.output.is_some() == job.output.is_some())
        });
        if job.output.is_none() {
            queues
                .background
                .retain(|(queued, _)| queued.project != job.project);
        }
        queues
            .foreground
            .push_back(ReadJob::Inspect(job, Some(ticket), generation));
        drop(queues);
        self.shared.reads_ready.notify_one();
        ticket
    }

    /// Checks the wallpaper named by the latest apply request, independently of the selection.
    pub fn inspect_for_apply(&self, job: InspectJob) -> Ticket {
        let ticket = Ticket(self.shared.next_ticket.fetch_add(1, Ordering::Relaxed));
        let generation = self.shared.generation();
        let mut queues = self.shared.queues.lock().expect("link queue lock poisoned");
        queues
            .foreground
            .retain(|job| !matches!(job, ReadJob::ApplyInspect(..)));
        queues
            .foreground
            .push_back(ReadJob::ApplyInspect(job, ticket, generation));
        drop(queues);
        self.shared.reads_ready.notify_one();
        ticket
    }

    /// Queues inspections to run when nothing else is waiting.
    pub fn inspect_later(&self, jobs: impl IntoIterator<Item = InspectJob>) {
        let generation = self.shared.generation();
        let mut queues = self.shared.queues.lock().expect("link queue lock poisoned");
        for job in jobs {
            if queues.background.len() >= MAX_BACKGROUND_JOBS {
                break;
            }
            if !queues
                .background
                .iter()
                .any(|(queued, from)| *from == generation && queued.project == job.project)
            {
                queues.background.push_back((job, generation));
            }
        }
        drop(queues);
        self.shared.reads_ready.notify_one();
    }

    /// Queues inspections ahead of the other background ones (the first-run
    /// wizard's candidates go before the library prefetch).
    pub fn inspect_soon(&self, jobs: Vec<InspectJob>) {
        let generation = self.shared.generation();
        let mut queues = self.shared.queues.lock().expect("link queue lock poisoned");
        queues
            .background
            .retain(|(queued, _)| !jobs.iter().any(|job| job.project == queued.project));
        for job in jobs.into_iter().rev() {
            queues.background.push_front((job, generation));
        }
        queues.background.truncate(MAX_BACKGROUND_JOBS);
        drop(queues);
        self.shared.reads_ready.notify_one();
    }

    /// Drops queued background inspections.
    pub fn clear_background(&self) {
        self.shared
            .queues
            .lock()
            .expect("link queue lock poisoned")
            .background
            .clear();
    }

    /// Requests a fresh snapshot. [`LinkEvent::StatusRead`] carries the same ticket.
    pub fn refresh_status(&self) -> Ticket {
        self.queue_status(self.shared.generation(), false)
    }

    /// Reads status from the manager of the specified subscription.
    pub fn refresh_status_in_generation(&self, generation: Generation) -> Ticket {
        self.queue_status(generation, true)
    }

    fn queue_status(&self, generation: Generation, in_subscription: bool) -> Ticket {
        let ticket = Ticket(self.shared.next_ticket.fetch_add(1, Ordering::Relaxed));
        self.shared
            .queues
            .lock()
            .expect("link queue lock poisoned")
            .foreground
            .push_front(ReadJob::Status {
                ticket,
                generation,
                in_subscription,
            });
        self.shared.reads_ready.notify_one();
        ticket
    }

    /// Re-reads the desktop outputs.
    pub fn refresh_outputs(&self) {
        let generation = self.shared.generation();
        let mut queues = self.shared.queues.lock().expect("link queue lock poisoned");
        if !queues
            .foreground
            .iter()
            .any(|job| matches!(job, ReadJob::Outputs(from) if *from == generation))
        {
            queues.foreground.push_back(ReadJob::Outputs(generation));
        }
        drop(queues);
        self.shared.reads_ready.notify_one();
    }

    /// Asks the watcher to reconnect now instead of waiting out its pause.
    pub fn reconnect_now(&self) {
        self.shared.waker.wake();
    }
}

impl Drop for ManagerLink {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(closer) = self
            .shared
            .closer
            .lock()
            .expect("closer lock poisoned")
            .take()
        {
            let _ = closer.close();
        }
        self.shared.commands_ready.notify_all();
        self.shared.reads_ready.notify_all();
        self.shared.waker.wake();
    }
}

impl Shared {
    fn generation(&self) -> Generation {
        Generation(self.generation.load(Ordering::Acquire))
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn emit(&self, event: LinkEvent) {
        if !self.stopped() {
            (self.sink)(event);
        }
    }

    fn discover_socket(&self) -> Result<PathBuf, ClientError> {
        match &self.socket {
            Some(socket) => Ok(socket.clone()),
            None => Ok(wlr_control::discovery::discover(None)?.into_path()),
        }
    }

    fn client_at(&self, socket: PathBuf) -> Client {
        Client::new(socket, ClientOptions::new(self.client_name.as_str()))
    }

    /// The watcher's client. [`watcher`] itself waits for a missing socket, so
    /// the window hears of the absence at once.
    fn watching_client_at(&self, socket: PathBuf) -> Client {
        let mut options = ClientOptions::new(self.client_name.as_str());
        options.retry_missing = false;
        Client::new(socket, options)
    }

    fn client(&self) -> Result<Client, ClientError> {
        Ok(self.client_at(self.discover_socket()?))
    }
}

/// The manager answered, but its instance cannot be pinned for commands.
fn pin_failure(socket: &Path, reason: &str) -> Failure {
    eprintln!(
        "wallarium-picker: cannot pin the manager socket {}: {reason}",
        socket.display()
    );
    Failure {
        kind: FailureKind::Unavailable,
        code: None,
        rejection: None,
        message: tr!("could not pin the wallpaper service socket: {}", reason),
        current: None,
        audio: None,
    }
}

fn connection_closed() -> Failure {
    Failure {
        kind: FailureKind::Unavailable,
        code: None,
        rejection: None,
        message: tr!("the wallpaper service closed the connection").into(),
        current: None,
        audio: None,
    }
}

fn watcher(shared: &Shared) {
    let mut pause = FIRST_RECONNECT_PAUSE;
    while !shared.stopped() {
        shared.emit(LinkEvent::Connecting);
        let socket = shared.discover_socket();
        // Before the attempt: a socket that appears during it is not missed.
        let watch = socket.as_deref().ok().map(SocketWatch::new);
        let failure = socket
            .map_err(Failure::from)
            .and_then(|socket| watch_once(shared, &socket, &mut pause))
            .err()
            .unwrap_or_else(connection_closed);
        shared.generation.fetch_add(1, Ordering::AcqRel);
        shared.online.store(false, Ordering::Release);
        shared
            .endpoint
            .lock()
            .expect("endpoint lock poisoned")
            .take();
        shared.closer.lock().expect("closer lock poisoned").take();
        shared
            .queues
            .lock()
            .expect("link queue lock poisoned")
            .background
            .clear();
        if shared.stopped() {
            break;
        }
        let absent = failure.kind == FailureKind::NotRunning;
        shared.emit(LinkEvent::Offline(failure));
        match watch {
            // Only a new socket ends the absence.
            Some(watch) if absent => {
                watch.wait(None, &shared.waker);
            }
            Some(watch) => {
                watch.wait(Some(pause), &shared.waker);
            }
            None => {
                shared.waker.wait(pause);
            }
        }
        pause = if absent {
            FIRST_RECONNECT_PAUSE
        } else {
            (pause * 2).min(MAX_RECONNECT_PAUSE)
        };
    }
}

/// One connected period: returns when the subscription ends.
fn watch_once(shared: &Shared, socket: &Path, pause: &mut Duration) -> Result<(), Failure> {
    let endpoint = Endpoint::open(socket);
    let mut client = shared.watching_client_at(socket.to_owned());
    if let Ok(endpoint) = &endpoint {
        client = client.through(&endpoint.connect_to);
    }
    let hello = client.hello()?;
    if !REQUIRED_CAPABILITIES
        .iter()
        .all(|capability| hello.capabilities.contains(capability))
    {
        return Err(ClientError::UnsupportedProtocol { supported: None }.into());
    }
    let endpoint = endpoint.map_err(|reason| pin_failure(socket, &reason))?;
    if !endpoint.is_at(socket) {
        return Err(connection_closed());
    }
    let outputs = client.request(Request::ListOutputs {});
    let subscription = client.subscribe()?;
    if !endpoint.is_at(socket) {
        return Err(connection_closed());
    }
    {
        let mut closer = shared.closer.lock().expect("closer lock poisoned");
        if shared.stopped() {
            return Ok(());
        }
        *closer = subscription.closer().ok();
    }
    let generation = Generation(shared.generation.fetch_add(1, Ordering::AcqRel) + 1);
    *shared.endpoint.lock().expect("endpoint lock poisoned") =
        Some((generation, Arc::new(endpoint)));
    shared.online.store(true, Ordering::Release);
    *pause = FIRST_RECONNECT_PAUSE;
    shared.emit(LinkEvent::Online { hello, generation });
    if let Ok(Reply::Outputs { outputs }) = outputs {
        shared.emit(LinkEvent::Outputs {
            generation,
            outputs,
        });
    }
    // Background inspections may have been queued while offline.
    shared.reads_ready.notify_one();

    for event in subscription {
        if shared.stopped() {
            break;
        }
        match event? {
            Event::Snapshot { status, .. } | Event::StatusChanged { status, .. } => {
                shared.emit(LinkEvent::Status(status));
            }
            Event::Transaction {
                output,
                phase,
                message,
                revision,
                code,
                applied,
                ..
            } => shared.emit(LinkEvent::Transaction {
                output,
                phase,
                message,
                revision,
                code,
                applied,
            }),
            Event::Lagged {} => shared.emit(LinkEvent::Lagged),
            // The window asks for no pictures.
            Event::OutputsChanged { .. }
            | Event::PropertyApplied { .. }
            | Event::WallpaperShown { .. }
            | Event::Unknown => {}
        }
    }
    Ok(())
}

fn command_worker(shared: &Shared) {
    loop {
        let job = {
            let mut queues = shared.queues.lock().expect("link queue lock poisoned");
            loop {
                if shared.stopped() {
                    return;
                }
                if let Some(job) = queues.commands.pop_front() {
                    break job;
                }
                queues = shared
                    .commands_ready
                    .wait(queues)
                    .expect("link queue lock poisoned");
            }
        };
        let Command {
            ticket,
            request,
            generation,
        } = job;
        let kind = request.kind();
        let result = execute_command(shared, request, generation);
        if let Err(failure) = &result
            && matches!(
                failure.kind,
                FailureKind::NotRunning
                    | FailureKind::NoAddress
                    | FailureKind::Unavailable
                    | FailureKind::TimedOut
            )
        {
            shared.waker.wake();
        }
        shared.emit(LinkEvent::Done {
            ticket,
            kind,
            result,
        });
    }
}

fn execute_command(
    shared: &Shared,
    request: Request,
    generation: Option<Generation>,
) -> Result<Reply, Failure> {
    let Some(generation) = generation else {
        return shared
            .client()
            .and_then(|client| client.request(request))
            .map_err(Failure::from);
    };
    let endpoint = shared
        .endpoint
        .lock()
        .expect("endpoint lock poisoned")
        .as_ref()
        .filter(|(current, _)| *current == generation)
        .map(|(_, endpoint)| Arc::clone(endpoint))
        .ok_or_else(connection_closed)?;
    let socket = shared.discover_socket().map_err(Failure::from)?;
    let check_endpoint = || {
        if endpoint.is_at(&socket) && shared.generation() == generation {
            Ok(())
        } else {
            Err(connection_closed())
        }
    };
    check_endpoint()?;
    let exchange = shared
        .client_at(socket.clone())
        .through(&endpoint.connect_to)
        .begin(request);
    match exchange.map_err(Failure::from)? {
        // A reply or refusal before any offer changed nothing; report it as is.
        Exchange::Done(reply) => Ok(reply),
        // The handshake can outlast the subscription or the pathname binding.
        // Accept only while both still stand; an unaccepted offer applies nothing.
        Exchange::Offered(offer) => {
            check_endpoint()?;
            offer.accept().map_err(Failure::from)
        }
    }
}

fn read_worker(shared: &Shared) {
    loop {
        let job = {
            let mut queues = shared.queues.lock().expect("link queue lock poisoned");
            loop {
                if shared.stopped() {
                    return;
                }
                if let Some(job) = queues.foreground.pop_front() {
                    break job;
                }
                if shared.online.load(Ordering::Acquire)
                    && let Some((job, generation)) = queues.background.pop_front()
                {
                    break ReadJob::Inspect(job, None, generation);
                }
                queues = shared
                    .reads_ready
                    .wait(queues)
                    .expect("link queue lock poisoned");
            }
        };
        match job {
            ReadJob::Status {
                ticket,
                generation,
                in_subscription,
            } => {
                let result = execute_command(
                    shared,
                    Request::Status {},
                    in_subscription.then_some(generation),
                );
                let status = match result {
                    Ok(Reply::Status(status)) => Some(status),
                    _ => None,
                };
                shared.emit(LinkEvent::StatusRead {
                    ticket,
                    generation,
                    status,
                });
            }
            ReadJob::Outputs(generation) => {
                if let Ok(Reply::Outputs { outputs }) = shared
                    .client()
                    .and_then(|client| client.request(Request::ListOutputs {}))
                {
                    shared.emit(LinkEvent::Outputs {
                        generation,
                        outputs,
                    });
                }
            }
            ReadJob::Inspect(job, ticket, generation) => {
                inspect(shared, job, ticket, generation);
            }
            ReadJob::ApplyInspect(job, ticket, generation) => {
                inspect(shared, job, Some(ticket), generation);
            }
        }
    }
}

fn inspect(shared: &Shared, job: InspectJob, ticket: Option<Ticket>, generation: Generation) {
    let result = shared
        .client()
        .and_then(|client| client.request(job.request()))
        .map_err(Failure::from)
        .and_then(|reply| match reply {
            Reply::Inspect(inspect) => Ok(Box::new(inspect)),
            _ => Err(Failure {
                kind: FailureKind::Other,
                code: None,
                rejection: None,
                message: "inspect returned another result".into(),
                current: None,
                audio: None,
            }),
        });
    shared.emit(LinkEvent::Inspected {
        generation,
        ticket,
        project: job.project,
        output: job.output,
        result,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;
    use std::{collections::BTreeSet, io, sync::mpsc, time::Instant};

    #[test]
    fn every_queued_command_gets_a_done_when_the_manager_is_unreachable() {
        let dir = TempDir::new();
        let socket = dir.path().join("missing-manager.sock");
        assert!(!socket.exists());
        let (tx, events) = mpsc::channel();
        let link = ManagerLink::start(Some(socket), "test/1", move |event| {
            if let LinkEvent::Done { ticket, result, .. } = event {
                let _ = tx.send((ticket, result));
            }
        })
        .expect("start link");

        let first = link.send(Request::Pause { outputs: None });
        let second = link.send(Request::Stop { outputs: None });
        assert_ne!(first, second);
        let mut remaining = BTreeSet::from([first, second]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !remaining.is_empty() {
            let (ticket, result) = events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| panic!("no Done for {remaining:?}: {error}"));
            assert!(remaining.remove(&ticket), "unexpected Done for {ticket:?}");
            assert!(result.is_err(), "expected failure for {ticket:?}");
        }
    }

    #[cfg(unix)]
    use std::os::unix::net::{UnixListener, UnixStream};
    #[cfg(unix)]
    use wlr_control::{
        framing::{FrameReader, write_frame},
        protocol::{ClientFrame, Offer, ServerFrame},
    };

    #[cfg(unix)]
    const WAIT: Duration = Duration::from_secs(10);

    #[cfg(unix)]
    fn handshake(listener: &UnixListener) -> (UnixStream, FrameReader<UnixStream>) {
        let deadline = Instant::now() + WAIT;
        let mut writer = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "expected a connection");
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept: {error}"),
            }
        };
        writer.set_nonblocking(false).unwrap();
        writer.set_read_timeout(Some(WAIT)).unwrap();
        writer.set_write_timeout(Some(WAIT)).unwrap();
        let mut reader = FrameReader::new(writer.try_clone().unwrap());
        assert!(matches!(
            reader.read::<ClientFrame>().unwrap(),
            Some(ClientFrame::Hello(_))
        ));
        write_frame(
            &mut writer,
            &ServerFrame::Hello(ServerHello {
                contract: wlr_control::protocol::Contract::PROTOCOL,
                server: "scripted/1".into(),
                capabilities: REQUIRED_CAPABILITIES.to_vec(),
            }),
        )
        .unwrap();
        (writer, reader)
    }

    #[cfg(unix)]
    fn subscribe(listener: &UnixListener) -> UnixStream {
        drop(handshake(listener));
        let (mut outputs, mut reader) = handshake(listener);
        let Some(ClientFrame::Request {
            id,
            request: Request::ListOutputs {},
        }) = reader.read().unwrap()
        else {
            panic!("expected list-outputs");
        };
        write_frame(
            &mut outputs,
            &ServerFrame::Result {
                id,
                reply: Reply::Outputs {
                    outputs: Vec::new(),
                },
            },
        )
        .unwrap();

        let (mut subscriber, mut reader) = handshake(listener);
        assert!(matches!(
            reader.read::<ClientFrame>().unwrap(),
            Some(ClientFrame::Request {
                request: Request::Subscribe { .. },
                ..
            })
        ));
        write_frame(
            &mut subscriber,
            &ServerFrame::Event(Event::Snapshot {
                seq: 1,
                status: crate::test_support::empty_status(),
            }),
        )
        .unwrap();
        subscriber
    }

    #[cfg(unix)]
    #[test]
    fn queued_command_gets_its_own_done_after_an_accepted_result_is_lost() {
        const REVISION: u64 = 7;

        let dir = TempDir::new();
        let socket = dir.path().join("manager.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (queued, may_close) = mpsc::channel();
        let (finished, keep_subscription) = mpsc::channel();
        let server = thread::spawn(move || {
            let subscriber = subscribe(&listener);

            let (mut first, mut reader) = handshake(&listener);
            let Some(ClientFrame::Request {
                id,
                request: Request::Stop { .. },
            }) = reader.read().unwrap()
            else {
                panic!("expected the first command");
            };
            write_frame(
                &mut first,
                &ServerFrame::Offer {
                    id,
                    offer: Offer {
                        token: REVISION,
                        meaning: "Stop wallpapers".into(),
                    },
                },
            )
            .unwrap();
            assert_eq!(
                reader.read::<ClientFrame>().unwrap(),
                Some(ClientFrame::Accept {
                    id,
                    token: REVISION,
                })
            );
            may_close.recv_timeout(WAIT).unwrap();
            drop((first, reader));

            // The final pause is a marker from the same serial command worker.
            for revision in [REVISION, REVISION + 1] {
                let (mut writer, mut reader) = handshake(&listener);
                let Some(ClientFrame::Request {
                    id,
                    request: Request::Pause { .. },
                }) = reader.read().unwrap()
                else {
                    panic!("expected a queued pause");
                };
                write_frame(
                    &mut writer,
                    &ServerFrame::Result {
                        id,
                        reply: Reply::Status(Status {
                            revision,
                            ..crate::test_support::empty_status()
                        }),
                    },
                )
                .unwrap();
            }
            keep_subscription.recv_timeout(WAIT).unwrap();
            drop(subscriber);
        });

        let (tx, events) = mpsc::channel();
        let link = ManagerLink::start(Some(socket), "test/1", move |event| {
            if matches!(event, LinkEvent::Status(_) | LinkEvent::Done { .. }) {
                let _ = tx.send(event);
            }
        })
        .unwrap();
        assert!(matches!(
            events.recv_timeout(WAIT).unwrap(),
            LinkEvent::Status(_)
        ));
        let first = link.send(Request::Stop { outputs: None });
        let second = link.send(Request::Pause { outputs: None });
        let marker = link.send(Request::Pause { outputs: None });
        queued.send(()).unwrap();

        let done = || {
            let LinkEvent::Done { ticket, result, .. } = events.recv_timeout(WAIT).unwrap() else {
                panic!("expected a command result");
            };
            (ticket, result)
        };
        let (ticket, result) = done();
        assert_eq!(ticket, first);
        assert_eq!(
            result.unwrap_err().kind,
            FailureKind::Pending { revision: REVISION }
        );
        for (expected, revision) in [(second, REVISION), (marker, REVISION + 1)] {
            let (ticket, result) = done();
            assert_eq!(ticket, expected);
            assert!(matches!(result, Ok(Reply::Status(s)) if s.revision == revision));
        }
        finished.send(()).unwrap();
        server.join().unwrap();
        drop(link);
        assert!(events.try_recv().is_err(), "unexpected extra completion");
    }

    #[cfg(unix)]
    fn scripted_link(socket: PathBuf) -> (ManagerLink, mpsc::Receiver<LinkEvent>) {
        let (tx, events) = mpsc::channel();
        let link = ManagerLink::start(Some(socket), "test/1", move |event| {
            if matches!(
                event,
                LinkEvent::Online { .. } | LinkEvent::Status(_) | LinkEvent::Done { .. }
            ) {
                let _ = tx.send(event);
            }
        })
        .unwrap();
        (link, events)
    }

    #[cfg(unix)]
    fn next_subscription(events: &mpsc::Receiver<LinkEvent>) -> Generation {
        let LinkEvent::Online { generation, .. } = events.recv_timeout(WAIT).unwrap() else {
            panic!("expected Online for the scripted subscription");
        };
        assert!(matches!(
            events.recv_timeout(WAIT).unwrap(),
            LinkEvent::Status(_)
        ));
        generation
    }

    #[cfg(unix)]
    fn command_result(
        events: &mpsc::Receiver<LinkEvent>,
        expected: Ticket,
        expected_kind: &str,
    ) -> Result<Reply, Failure> {
        let LinkEvent::Done {
            ticket,
            kind,
            result,
        } = events.recv_timeout(WAIT).unwrap()
        else {
            panic!("expected Done for {expected:?}");
        };
        assert_eq!(ticket, expected);
        assert_eq!(kind, expected_kind);
        result
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_command_stays_with_its_subscription_when_the_listener_is_replaced() {
        let dir = TempDir::new();
        let socket = dir.path().join("manager.sock");
        let discovery = dir.path().join("discovery.sock");
        std::os::unix::fs::symlink(&socket, &discovery).unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = thread::spawn(move || {
            let subscriber = subscribe(&listener);
            let (mut writer, mut reader) = handshake(&listener);
            let Some(ClientFrame::Request {
                id,
                request: Request::SetSettings { .. },
            }) = reader.read().unwrap()
            else {
                panic!("expected set-settings on the subscribed manager");
            };
            write_frame(
                &mut writer,
                &ServerFrame::Offer {
                    id,
                    offer: Offer {
                        token: 7,
                        meaning: "Replace machine settings".into(),
                    },
                },
            )
            .unwrap();
            assert_eq!(
                reader.read::<ClientFrame>().unwrap(),
                Some(ClientFrame::Accept { id, token: 7 })
            );
            write_frame(
                &mut writer,
                &ServerFrame::Result {
                    id,
                    reply: Reply::Status(crate::test_support::empty_status()),
                },
            )
            .unwrap();
            (listener, subscriber)
        });
        let (link, events) = scripted_link(discovery);
        let generation = next_subscription(&events);
        let request = || Request::SetSettings {
            manager: Default::default(),
        };
        let same = link.send_in_generation(request(), generation);
        assert!(matches!(
            command_result(&events, same, "set-settings"),
            Ok(Reply::Status(_))
        ));

        let original = server.join().unwrap();
        std::fs::remove_file(&socket).unwrap();
        let replacement = UnixListener::bind(&socket).unwrap();
        replacement.set_nonblocking(true).unwrap();
        let stale = link.send_in_generation(request(), generation);
        let failure = command_result(&events, stale, "set-settings").unwrap_err();
        assert_eq!(failure.kind, FailureKind::Unavailable);
        assert_eq!(failure.message, connection_closed().message);
        assert!(
            link.is_current_generation(generation),
            "A's subscription is still open"
        );
        assert_eq!(
            replacement.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(link);
        drop(original);
    }

    #[cfg(unix)]
    #[test]
    fn queued_assignment_is_refused_after_the_subscription_generation_changes() {
        let dir = TempDir::new();
        let socket = dir.path().join("manager.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (subscribed, subscription) = mpsc::channel();
        let (running, blocked) = mpsc::channel();
        let (unblock, finish) = mpsc::channel();
        let first_manager = thread::spawn(move || {
            subscribed.send(subscribe(&listener)).unwrap();
            let (mut writer, mut reader) = handshake(&listener);
            let Some(ClientFrame::Request {
                id,
                request: Request::Pause { .. },
            }) = reader.read().unwrap()
            else {
                panic!("expected a blocking pause");
            };
            running.send(()).unwrap();
            finish.recv_timeout(WAIT).unwrap();
            write_frame(
                &mut writer,
                &ServerFrame::Result {
                    id,
                    reply: Reply::Status(crate::test_support::empty_status()),
                },
            )
            .unwrap();
        });
        let (link, events) = scripted_link(socket.clone());
        let generation = next_subscription(&events);
        let pause = link.send(Request::Pause { outputs: None });
        blocked.recv_timeout(WAIT).unwrap();
        let apply = link.send_in_generation(
            Request::set_assignment(wlr_control::protocol::Assignment::new("DP-1", "/w/new"))
                .unwrap(),
            generation,
        );

        std::fs::remove_file(&socket).unwrap();
        let replacement = UnixListener::bind(&socket).unwrap();
        replacement.set_nonblocking(true).unwrap();
        let second_manager = thread::spawn(move || {
            let subscriber = subscribe(&replacement);
            (replacement, subscriber)
        });
        drop(subscription.recv_timeout(WAIT).unwrap());
        assert_ne!(next_subscription(&events), generation);
        unblock.send(()).unwrap();
        assert!(matches!(
            command_result(&events, pause, "pause"),
            Ok(Reply::Status(_))
        ));
        let failure = command_result(&events, apply, "set-assignment").unwrap_err();
        assert_eq!(failure.kind, FailureKind::Unavailable);
        assert_eq!(failure.message, connection_closed().message);
        let (replacement, subscriber) = second_manager.join().unwrap();
        assert_eq!(
            replacement.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(link);
        drop(subscriber);
        first_manager.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn status_read_for_an_ended_subscription_reports_no_status() {
        let dir = TempDir::new();
        let socket = dir.path().join("manager.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = thread::spawn(move || {
            let subscriber = subscribe(&listener);
            (listener, subscriber)
        });
        let (tx, events) = mpsc::channel();
        let link = ManagerLink::start(Some(socket), "test/1", move |event| {
            if matches!(
                event,
                LinkEvent::Online { .. } | LinkEvent::StatusRead { .. }
            ) {
                let _ = tx.send(event);
            }
        })
        .unwrap();
        let LinkEvent::Online { generation, .. } = events.recv_timeout(WAIT).unwrap() else {
            panic!("expected Online for the scripted subscription");
        };
        let (listener, subscriber) = server.join().unwrap();
        let ended = Generation(generation.0.wrapping_add(1));
        let ticket = link.refresh_status_in_generation(ended);
        let LinkEvent::StatusRead {
            ticket: read,
            status,
            ..
        } = events.recv_timeout(WAIT).unwrap()
        else {
            panic!("expected the status read result");
        };
        assert_eq!(read, ticket);
        assert!(status.is_none());
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock,
            "a read bound to another subscription must not reach a manager"
        );
        drop(link);
        drop(subscriber);
    }

    /// Sends set-settings in the current subscription. A new manager takes the
    /// pathname after the request arrives and before `answer` replies.
    #[cfg(unix)]
    fn command_while_the_listener_is_replaced(
        answer: impl FnOnce(&mut UnixStream, &mut FrameReader<UnixStream>, u64) + Send + 'static,
    ) -> Result<Reply, Failure> {
        let dir = TempDir::new();
        let socket = dir.path().join("manager.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let path = socket.clone();
        let server = thread::spawn(move || {
            let subscriber = subscribe(&listener);
            let (mut writer, mut reader) = handshake(&listener);
            let Some(ClientFrame::Request {
                id,
                request: Request::SetSettings { .. },
            }) = reader.read().unwrap()
            else {
                panic!("expected set-settings on the subscribed manager");
            };
            std::fs::remove_file(&path).unwrap();
            let replacement = UnixListener::bind(&path).unwrap();
            answer(&mut writer, &mut reader, id);
            (listener, replacement, subscriber)
        });
        let (link, events) = scripted_link(socket);
        let generation = next_subscription(&events);
        let ticket = link.send_in_generation(
            Request::SetSettings {
                manager: Default::default(),
            },
            generation,
        );
        let result = command_result(&events, ticket, "set-settings");
        drop(link);
        drop(server.join().unwrap());
        result
    }

    #[cfg(unix)]
    #[test]
    fn a_refusal_is_reported_even_if_the_listener_is_replaced_meanwhile() {
        let failure = command_while_the_listener_is_replaced(|writer, _, id| {
            let refusal = serde_json::from_value::<ServerFrame>(serde_json::json!({
                "id": id,
                "error": {"code": "invalid-request", "message": "settings rejected"},
            }))
            .unwrap();
            write_frame(writer, &refusal).unwrap();
        })
        .unwrap_err();
        assert_eq!(failure.kind, FailureKind::Refused);
        assert_eq!(failure.code, Some(ErrorCode::InvalidRequest));
        assert_ne!(failure.message, connection_closed().message);
    }

    #[cfg(unix)]
    #[test]
    fn an_offer_is_not_accepted_after_the_listener_is_replaced() {
        let failure = command_while_the_listener_is_replaced(|writer, reader, id| {
            write_frame(
                writer,
                &ServerFrame::Offer {
                    id,
                    offer: Offer {
                        token: 7,
                        meaning: "Replace machine settings".into(),
                    },
                },
            )
            .unwrap();
            assert!(
                !matches!(
                    reader.read::<ClientFrame>(),
                    Ok(Some(ClientFrame::Accept { .. }))
                ),
                "the offer belongs to a replaced pathname"
            );
        })
        .unwrap_err();
        assert_eq!(failure.kind, FailureKind::Unavailable);
        assert_eq!(failure.message, connection_closed().message);
    }

    #[cfg(unix)]
    #[test]
    fn a_socket_that_cannot_be_pinned_reports_why() {
        let dir = TempDir::new();
        let plain = dir.path().join("not-a-socket");
        std::fs::write(&plain, b"").unwrap();
        let Err(reason) = Endpoint::open(&plain) else {
            panic!("a regular file cannot pin a manager");
        };
        assert!(reason.contains("not a socket"), "{reason}");
        let failure = pin_failure(&plain, &reason);
        assert_eq!(failure.kind, FailureKind::Unavailable);
        assert!(failure.message.contains(&reason), "{}", failure.message);
        assert_ne!(failure.message, connection_closed().message);
    }

    #[test]
    fn a_wallpaper_audio_conflict_keeps_the_current_audio() {
        use serde_json::json;
        use wlr_control::protocol::ServerFrame;

        for (audio, expected) in [
            (
                json!({"volume": 77}),
                WallpaperAudio {
                    volume: Some(77),
                    ..WallpaperAudio::default()
                },
            ),
            (json!({}), WallpaperAudio::default()),
        ] {
            let frame = serde_json::from_value::<ServerFrame>(json!({
                "id": 7,
                "error": {
                    "code": "conflict",
                    "message": "the wallpaper's sound changed",
                    "audio": audio,
                },
            }))
            .unwrap();
            let ServerFrame::Error { error, .. } = frame else {
                panic!("expected a conflict error frame");
            };
            let failure = Failure::from(ClientError::Refused(error));
            assert_eq!(failure.kind, FailureKind::Refused);
            assert_eq!(failure.code, Some(ErrorCode::Conflict));
            assert_eq!(failure.audio, Some(expected));
        }
    }

    #[test]
    fn accepted_pending_keeps_its_revision() {
        let failure = Failure::from(ClientError::AcceptedPending {
            revision: 7,
            cause: Box::new(ClientError::ClosedBeforeReply),
        });
        assert_eq!(failure.kind, FailureKind::Pending { revision: 7 });
        assert_eq!(
            Failure::from(ClientError::ClosedBeforeReply).kind,
            FailureKind::Lost
        );
        assert_eq!(
            Failure::from(ClientError::ResultLost {
                cause: Box::new(ClientError::ClosedBeforeReply),
            })
            .kind,
            FailureKind::Lost
        );
    }

    /// The kind comes from the typed error alone: the same words in the
    /// message of another failure do not make a service absent.
    #[test]
    fn the_window_tells_an_absent_service_from_a_lost_one() {
        let absent = Failure::from(ClientError::NotRunning {
            path: PathBuf::from("manager.sock"),
            source: io::Error::from_raw_os_error(2),
        });
        assert_eq!(Offline::of(&absent), Offline::NotRunning);
        let lost = Failure::from(ClientError::Unavailable {
            attempts: 3,
            budget: Duration::from_secs(2),
            last: Box::new(ClientError::Frame(wlr_control::framing::FrameError::Io(
                io::Error::from_raw_os_error(2),
            ))),
        });
        assert_eq!(Offline::of(&lost), Offline::Lost);
    }

    /// Without an address nothing was lost and nothing is being reconnected:
    /// the window names what to correct, in the interface language.
    #[test]
    fn an_unknown_address_is_neither_absent_nor_lost() {
        use crate::i18n::{Language, translate_in};

        let folder = PathBuf::from("/run/user/1/wallarium");
        let errors = [
            (DiscoveryError::NotConfigured, RUNTIME_DIR_ENV),
            (
                DiscoveryError::NotAbsolute {
                    what: SOCKET_ENV,
                    path: "manager.sock".into(),
                },
                SOCKET_ENV,
            ),
            (
                DiscoveryError::NotPrivate {
                    path: folder.clone(),
                },
                "/run/user/1/wallarium",
            ),
            (
                DiscoveryError::Io {
                    action: "checking",
                    path: folder,
                    source: io::Error::from(io::ErrorKind::PermissionDenied),
                },
                "/run/user/1/wallarium",
            ),
            (DiscoveryError::Unsupported { os: "plan9" }, "plan9"),
        ];
        for (error, named) in errors {
            let failure = Failure::from(ClientError::Discovery(error));
            assert_eq!(Offline::of(&failure), Offline::NoAddress, "{failure:?}");
            assert_eq!(Offline::of(&failure).code(), 4);
            assert!(failure.message.contains(named), "{failure:?}");
        }
        let banner = "Cannot determine the address of the wallpaper service.";
        assert!(
            include_str!("../ui/app.slint")
                .contains(&format!("Backend.offline-kind == 4 ? @tr(\"{banner}\")"))
        );
        assert_eq!(
            translate_in(Language::Russian, banner),
            "Не удаётся определить адрес службы обоев."
        );
    }

    /// The first attempt already tells that nobody is there; only the
    /// watcher's own loop waits for the service.
    #[test]
    fn an_absent_service_is_reported_from_the_first_attempt() {
        let dir = TempDir::new();
        let (tx, events) = mpsc::channel();
        let _link = ManagerLink::start(
            Some(dir.path().join("manager.sock")),
            "test/1",
            move |event| {
                let _ = tx.send((Instant::now(), event));
            },
        )
        .unwrap();
        let next = || events.recv_timeout(Duration::from_secs(10)).unwrap();
        let (began, connecting) = next();
        assert!(matches!(connecting, LinkEvent::Connecting));
        let (reported, offline) = next();
        assert!(
            matches!(&offline, LinkEvent::Offline(failure)
                if Offline::of(failure) == Offline::NotRunning),
            "{offline:?}"
        );
        // The client's own retries take 1.27 s.
        let waited = reported - began;
        assert!(waited < Duration::from_secs(1), "{waited:?}");
    }

    /// While no service runs nothing is tried again and again; once it starts,
    /// however late, the link connects at once.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_service_started_late_is_reached_without_a_pause() {
        let dir = TempDir::new();
        let directory = dir.path().join("wallarium");
        let socket = directory.join("manager.sock");
        let (tx, events) = mpsc::channel();
        let _link = ManagerLink::start(Some(socket.clone()), "test/1", move |event| {
            let _ = tx.send(event);
        })
        .unwrap();
        let next = || events.recv_timeout(WAIT).unwrap();
        assert!(matches!(next(), LinkEvent::Connecting));
        assert!(matches!(next(), LinkEvent::Offline(_)));
        let quiet = events.recv_timeout(Duration::from_millis(1500));
        assert!(quiet.is_err(), "tried again without a reason: {quiet:?}");

        std::fs::create_dir(&directory).unwrap();
        let began = Instant::now();
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let _peer = handshake(&listener);
        let took = began.elapsed();
        assert!(took < Duration::from_secs(1), "{took:?}");
    }

    /// What a crashed service left is named by its path, not by the descriptor
    /// that pins it.
    #[cfg(unix)]
    #[test]
    fn a_dead_socket_is_named_by_its_path() {
        let dir = TempDir::new();
        let socket = dir.path().join("manager.sock");
        drop(UnixListener::bind(&socket).unwrap());
        let (tx, events) = mpsc::channel();
        let _link = ManagerLink::start(Some(socket.clone()), "test/1", move |event| {
            let _ = tx.send(event);
        })
        .unwrap();
        assert!(matches!(
            events.recv_timeout(WAIT).unwrap(),
            LinkEvent::Connecting
        ));
        let LinkEvent::Offline(failure) = events.recv_timeout(WAIT).unwrap() else {
            panic!("nobody listens");
        };
        assert_eq!(failure.kind, FailureKind::NotRunning);
        let path = format!("{socket:?}");
        assert!(failure.message.contains(&path), "{}", failure.message);
    }

    #[test]
    fn only_a_client_timeout_maps_to_timed_out() {
        let wait = Duration::from_secs(10);
        let timeout = Failure::from(ClientError::Timeout { wait });
        assert_eq!(timeout.kind, FailureKind::TimedOut);
        assert_eq!(Offline::of(&timeout), Offline::Lost);

        let connect = Failure::from(ClientError::Connect {
            path: PathBuf::from("manager.sock"),
            source: io::Error::from(io::ErrorKind::PermissionDenied),
        });
        assert_eq!(connect.kind, FailureKind::Unavailable);

        let unavailable = Failure::from(ClientError::Unavailable {
            attempts: 2,
            budget: wait,
            last: Box::new(ClientError::Timeout { wait }),
        });
        assert_eq!(unavailable.kind, FailureKind::Unavailable);
    }
}
