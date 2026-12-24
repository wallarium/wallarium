//! Service supervisor adapter, Linux: what the user service manager
//! (`systemd --user`) and the kernel (`/proc`, cgroup2) report about the
//! manager's own service (decision `platform/service-supervisor-adapter`).
//!
//! Apart from the notices of its own start and stop ([`Notices`]), observation
//! only: loaded unit properties (`systemctl show`), the
//! authenticated user-systemd parent, process lifetimes, the invocation
//! identity, the ExecStop peer's executable and command line. The
//! service cgroup and its census go through the cgroup seam
//! (`manager_cgroup`, `wlr_process::cgroup`). The attestation policy over these facts (which properties
//! and values a supported unit has, who may quiesce, what proves a prior epoch
//! extinct) stays in the manager (`manager_service_epoch`,
//! `manager_service_recovery`). Off Linux the same API answers Unsupported
//! (`service_supervisor_unsupported.rs`).
use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{Mode, OFlags};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::{self, File},
    io::{ErrorKind, Read},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::Path,
    process::{Command, Stdio},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};
use wlr_host_env::{TrustedExecutable, Visibility};

/// Properties of the loaded unit that the manager attests.
const SHOW: &str = "Id,LoadState,ActiveState,SubState,MainPID,ControlPID,InvocationID,ExecMainPID,Job,ControlGroup,KillMode,Restart,FragmentPath,ExecStart,ExecStartPre,ExecStartPost,ExecStop,ExecStopPost,ExecCondition,ExecReload,Type,Delegate,DelegateSubgroup,NeedDaemonReload";

const MAX_COMMAND_LINE: usize = 16_384;

/// A process by PID and kernel start time (clock ticks since boot): a reused
/// PID has another start time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Lifetime {
    pub(crate) pid: u32,
    pub(crate) starttime: u64,
}

/// Kernel parent and start time of `pid`; `None` when no such process exists.
pub(crate) fn process(pid: u32) -> Result<Option<(u32, u64)>> {
    let text = match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(text) => text,
        // A process that ends between the opening and the reading gives ESRCH.
        Err(error)
            if error.kind() == ErrorKind::NotFound
                || error.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error).with_context(|| format!("reading /proc/{pid}/stat")),
    };
    let fields: Vec<_> = text
        .rsplit_once(')')
        .context("invalid process stat")?
        .1
        .split_whitespace()
        .collect();
    ensure!(fields.len() > 19, "incomplete process stat");
    Ok(Some((fields[1].parse()?, fields[19].parse()?)))
}

/// The invocation identity the service manager gave this process.
pub(crate) fn invocation_id() -> Result<String> {
    Ok(std::env::var("INVOCATION_ID")?)
}

/// The supervisor PID: `$MANAGERPID` (set by systemd for its services) wins
/// over the parent PID: under systemd the parent is the same process, and an
/// explicit value lets a test name a supervisor that is not its own process.
pub(crate) fn supervisor_pid() -> Option<u32> {
    if let Some(value) = std::env::var_os("MANAGERPID") {
        return value.to_str().and_then(|value| value.parse().ok());
    }
    rustix::process::getppid().map(|pid| pid.as_raw_nonzero().get().unsigned_abs())
}

/// What the service manager has been told (`sd_notify(3)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Told {
    /// Nothing: the start is not over.
    Nothing,
    /// The start is not over, and the stop is due right after it.
    StopIsDue,
    Ready,
    Stopping,
}

/// The notices of this process to its service manager. systemd takes a service
/// that ends before it was ready for a failed start and starts it again, so
/// `READY=1` always goes first, whichever thread comes with its news first.
pub(crate) struct Notices(Mutex<Told>);

/// One service manager watches one process.
pub(crate) static NOTICES: Notices = Notices(Mutex::new(Told::Nothing));

impl Notices {
    /// The control socket answers: whoever waits for the start can go on.
    pub(crate) fn ready(&self) {
        let mut told = self.0.lock().expect("notices poisoned");
        match *told {
            Told::Nothing => {
                notify(b"READY=1");
                *told = Told::Ready;
            }
            Told::StopIsDue => {
                // Two messages: systemd reads one as a single state.
                notify(b"READY=1");
                notify(b"STOPPING=1");
                *told = Told::Stopping;
            }
            Told::Ready | Told::Stopping => {}
        }
    }

    /// The service stops by itself. The unit is `deactivating` from then on: a
    /// start waits until this process has ended, and gets a new one with the
    /// environment of then.
    pub(crate) fn stopping(&self) {
        let mut told = self.0.lock().expect("notices poisoned");
        match *told {
            Told::Nothing => *told = Told::StopIsDue,
            Told::Ready => {
                notify(b"STOPPING=1");
                *told = Told::Stopping;
            }
            Told::StopIsDue | Told::Stopping => {}
        }
    }
}

/// Outside a unit with `NotifyAccess=` there is nobody to tell.
fn notify(state: &[u8]) {
    let Some(address) = std::env::var_os("NOTIFY_SOCKET").filter(|address| !address.is_empty())
    else {
        return;
    };
    if let Err(error) = send_notification(address.as_bytes(), state) {
        let state = String::from_utf8_lossy(state);
        eprintln!("manager: telling the service manager {state}: {error}");
    }
}

fn send_notification(address: &[u8], state: &[u8]) -> std::io::Result<()> {
    use std::os::{
        linux::net::SocketAddrExt as _,
        unix::net::{SocketAddr, UnixDatagram},
    };
    let address = match address.strip_prefix(b"@") {
        Some(name) => SocketAddr::from_abstract_name(name)?,
        None => SocketAddr::from_pathname(OsStr::from_bytes(address))?,
    };
    UnixDatagram::unbound()?.send_to_addr(state, &address)?;
    Ok(())
}

/// Every running process of this user, with its command line as
/// `/proc/PID/cmdline` has it.
pub(crate) fn own_command_lines() -> Result<Vec<(u32, Vec<u8>)>> {
    use std::os::unix::fs::MetadataExt as _;
    let uid = rustix::process::geteuid().as_raw();
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc").context("listing the running processes")? {
        let entry = entry?;
        let pid = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok());
        let Some(pid) = pid else { continue };
        // Neither can be read of a process that ended meanwhile.
        if let (Ok(owner), Ok(line)) = (entry.metadata(), fs::read(entry.path().join("cmdline")))
            && owner.uid() == uid
        {
            found.push((pid, line));
        }
    }
    Ok(found)
}

/// What each thread of `pid` does, for the journal: its name, state and, asleep
/// in the kernel, the function it waits in.
pub(crate) fn thread_activity(pid: u32) -> String {
    const MAX_THREADS: usize = 64;
    let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
        return "nothing any more".to_owned();
    };
    let threads: Vec<String> = tasks
        .flatten()
        .take(MAX_THREADS)
        .map(|task| {
            let read = |file: &str| fs::read_to_string(task.path().join(file)).unwrap_or_default();
            let stat = read("stat");
            let state = stat
                .rsplit_once(") ")
                .and_then(|(_, rest)| rest.chars().next())
                .unwrap_or('?');
            format!("{} {state} {}", read("comm").trim(), read("wchan"))
        })
        .collect();
    threads.join(", ")
}

/// Best-effort name of a process for the journal; it may already have exited.
pub(crate) fn process_name(pid: u32) -> String {
    fs::read_to_string(format!("/proc/{pid}/comm"))
        .map(|name| name.trim_end().to_owned())
        .unwrap_or_else(|_| "exited".to_owned())
}

/// Window for one Shared ExecStop attestation, shared by both `systemctl show` queries.
pub(crate) const UNIT_QUERY_WAIT: Duration = Duration::from_secs(3);
/// Extra time to reap the failed query that ends a Shared ExecStop attestation.
pub(crate) const UNIT_QUERY_REAP_WAIT: Duration = Duration::from_millis(500);

/// `systemctl` for unit queries, admitted once by the trusted-tool rules
/// (decision `platform/trusted-external-tool`: `WLR_TOOL_SYSTEMCTL` or the fixed
/// system directories, root owned all the way).
fn systemctl() -> Result<&'static Path> {
    static FOUND: std::sync::OnceLock<std::result::Result<TrustedExecutable, String>> =
        std::sync::OnceLock::new();
    match FOUND.get_or_init(|| {
        TrustedExecutable::resolve("systemctl", "WLR_TOOL_SYSTEMCTL", Visibility::Host)
            .map_err(|error| error.to_string())
    }) {
        Ok(found) => Ok(found.path()),
        Err(error) => bail!("no trusted systemctl: {error}"),
    }
}
struct Query(Option<std::process::Child>);

impl Query {
    fn reap(&mut self) -> Result<()> {
        let Some(mut child) = self.0.take() else {
            return Ok(());
        };
        // A successful query already collected the status. Otherwise SIGKILL
        // can stay pending in a kernel wait, so never call Child::wait here.
        if matches!(child.try_wait(), Ok(Some(_))) {
            return Ok(());
        }
        let _ = child.kill();
        let deadline = Instant::now() + UNIT_QUERY_REAP_WAIT;
        loop {
            if child
                .try_wait()
                .context("unit query did not end")?
                .is_some()
            {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            // No reaper keeps this Child after the bound. It can become a
            // zombie until the manager exits and the kernel reparents it.
            ensure!(!remaining.is_zero(), "unit query did not end");
            thread::sleep(remaining.min(Duration::from_millis(2)));
        }
    }
}

impl Drop for Query {
    fn drop(&mut self) {
        if let Err(error) = self.reap() {
            use std::io::Write as _;
            let _ = writeln!(std::io::stderr(), "manager: {error:#}");
        }
    }
}

/// The loaded properties of the user unit `unit` (`systemctl --user show`),
/// bounded in size and by the caller's deadline. systemctl omits some unset properties.
pub(crate) fn unit_properties(unit: &str, deadline: Instant) -> Result<BTreeMap<String, String>> {
    let mut command = Command::new(systemctl()?);
    // systemctl reports to the service manager of whoever runs it; that is not
    // this service's word (`NotifyAccess=main` refuses it with a warning).
    command.env_remove("NOTIFY_SOCKET");
    command.args([
        "--user",
        "show",
        "--no-pager",
        unit,
        &format!("--property={SHOW}"),
    ]);
    parse_properties(&read_unit_query_output(command, deadline)?)
}

fn read_unit_query_output(command: Command, deadline: Instant) -> Result<Vec<u8>> {
    ensure!(
        Instant::now() < deadline,
        "service property query timed out"
    );
    // Spawn can wait for the child's exec. Let the query worker own the
    // Child so the manager can time out even if exec is stuck in the kernel.
    let query = thread::Builder::new()
        .name("unit-query".into())
        .spawn(move || run_unit_query(command, deadline))
        .context("starting unit query worker")?;
    match crate::thread_stop::join_until(query, deadline + UNIT_QUERY_REAP_WAIT) {
        Some(Ok(result)) => result,
        Some(Err(_)) => bail!("unit query worker panicked"),
        None => bail!("unit query did not end"),
    }
}

fn run_unit_query(mut command: Command, deadline: Instant) -> Result<Vec<u8>> {
    ensure!(
        Instant::now() < deadline,
        "service property query timed out"
    );
    let mut query = Query(Some(
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("querying own user service")?,
    ));
    let result = read_spawned_query(
        query.0.as_mut().expect("query owns the child until reap"),
        deadline,
    );
    // Keep the query's own failure when the killed child also fails to end:
    // the attestation refusal must show the cause, not only its consequence.
    match (result, query.reap()) {
        (result, Ok(())) => result,
        (Ok(_), Err(reap)) => Err(reap),
        (Err(error), Err(reap)) => Err(error.context(format!("{reap:#}"))),
    }
}

fn read_spawned_query(child: &mut std::process::Child, deadline: Instant) -> Result<Vec<u8>> {
    let mut pipe = child
        .stdout
        .take()
        .context("service property query stdout unavailable")?;
    rustix::fs::fcntl_setfl(&pipe, OFlags::NONBLOCK)?;
    let mut bytes = Vec::new();
    let mut eof = false;
    let status = loop {
        let mut buffer = [0; 4096];
        match pipe.read(&mut buffer) {
            Ok(0) => eof = true,
            Ok(n) => {
                bytes.extend_from_slice(&buffer[..n]);
                ensure!(bytes.len() <= 65536, "service properties exceed bound");
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(e) => return Err(e.into()),
        }
        let status = child.try_wait()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "service property query timed out");
        if let Some(status) = status
            && eof
        {
            break status;
        }
        thread::sleep(remaining.min(Duration::from_millis(2)));
    };
    ensure!(status.success(), "service property query failed: {status}");
    Ok(bytes)
}

/// `systemctl show` output: one `Key=value` per line, the value verbatim (it
/// may contain `=`); a line without `=` or a repeated key refuses.
fn parse_properties(bytes: &[u8]) -> Result<BTreeMap<String, String>> {
    let mut values = BTreeMap::new();
    for line in std::str::from_utf8(bytes)?.lines() {
        let (key, value) = line.split_once('=').context("invalid service property")?;
        ensure!(
            values.insert(key.to_owned(), value.to_owned()).is_none(),
            "duplicate service property"
        );
    }
    Ok(values)
}

/// Whether the cgroup `path` lies inside this user's own service manager.
pub(crate) fn in_own_user_service(path: &str) -> bool {
    let uid = rustix::process::geteuid().as_raw();
    path.starts_with(&format!("/user.slice/user-{uid}.slice/user@{uid}.service/"))
}

/// Opens the directory `name` under `parent` without following a link.
fn directory_at(parent: &File, name: &std::ffi::OsStr) -> Result<File> {
    Ok(File::from(rustix::fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?))
}
/// A process held by a pidfd from its start-time read on: while the pidfd
/// reports no exit, the PID cannot name another process.
pub(crate) struct PinnedProcess {
    pid: u32,
    start: u64,
    fd: OwnedFd,
}
impl PinnedProcess {
    /// `None` when the process has no stat after the pidfd was opened.
    pub(crate) fn pin(pid: rustix::process::Pid) -> Result<Option<Self>> {
        let fd = crate::process_supervisor::pidfd_open(pid)?;
        let pid = pid.as_raw_pid() as u32;
        Ok(process(pid)?.map(|(_, start)| Self { pid, start, fd }))
    }
    pub(crate) fn lifetime(&self) -> Lifetime {
        Lifetime {
            pid: self.pid,
            starttime: self.start,
        }
    }
    /// SIGKILL to exactly this process.
    pub(crate) fn kill(&self) -> Result<()> {
        match rustix::process::pidfd_send_signal(&self.fd, rustix::process::Signal::KILL) {
            // It has ended already.
            Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(error) => Err(error).context("killing it"),
        }
    }
    /// Readable once the process has ended.
    pub(crate) fn exit_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        use std::os::fd::AsFd as _;
        self.fd.as_fd()
    }
    /// Inode identity of the file the process executes.
    pub(crate) fn executable(&self) -> Result<fs::Metadata> {
        Ok(File::open(format!("/proc/{}/exe", self.pid))?.metadata()?)
    }
    /// The process arguments as raw bytes, including empty arguments.
    ///
    /// # Errors
    /// Returns an error if the command line cannot be read or exceeds 16 KiB.
    pub(crate) fn command_line(&self) -> Result<Vec<Vec<u8>>> {
        let mut raw = Vec::new();
        File::open(format!("/proc/{}/cmdline", self.pid))?
            .take((MAX_COMMAND_LINE + 1) as u64)
            .read_to_end(&mut raw)?;
        ensure!(raw.len() <= MAX_COMMAND_LINE, "command line exceeds bound");
        Ok(split_command_line(&raw)
            .into_iter()
            .map(<[u8]>::to_vec)
            .collect())
    }
    /// Still the same live process: no exit on the pidfd and the same start time.
    pub(crate) fn unchanged(&self) -> Result<bool> {
        Ok(not_exited(&self.fd)?
            && process(self.pid)?.is_some_and(|identity| identity.1 == self.start))
    }
}

/// Splits `/proc/PID/cmdline`, where each argument is terminated by a NUL byte.
/// A missing final terminator is tolerated, and empty arguments are preserved.
pub(crate) fn split_command_line(raw: &[u8]) -> Vec<&[u8]> {
    if raw.is_empty() {
        return Vec::new();
    }
    raw.strip_suffix(b"\0")
        .unwrap_or(raw)
        .split(|byte| *byte == 0)
        .collect()
}

fn not_exited(fd: &OwnedFd) -> Result<bool> {
    let mut poll = [rustix::event::PollFd::new(fd, rustix::event::PollFlags::IN)];
    Ok(rustix::event::poll(
        &mut poll,
        Some(&rustix::event::Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        }),
    )? == 0)
}

/// A root-controlled executable by the trusted-tool rules (decision `platform/trusted-external-tool`).
fn trusted_system_binary(path: &[u8]) -> bool {
    use std::os::unix::ffi::OsStrExt;
    TrustedExecutable::verify(
        Path::new(std::ffi::OsStr::from_bytes(path)),
        Visibility::Host,
    )
    .is_ok()
}
/// Command line of the user service manager: a fresh `systemd --user`, or the
/// same manager after `systemctl --user daemon-reexec` (pacman/apt systemd
/// upgrades do this), which re-executes itself with its serialization fd as
/// `--deserialize=N` (seen with systemd 262) or `--deserialize N` (older
/// releases). The parent is authenticated by its private socket; argv only
/// narrows the accepted shape. `argv[0]` is an absolute path to a file named
/// `systemd` that `trusted` admits (production: root-controlled by decision
/// 610), not one distribution's fixed path; `/proc/PID/exe`, where readable,
/// must be that same file.
fn user_systemd_argv(argv: &[&[u8]], trusted: impl Fn(&[u8]) -> bool) -> bool {
    let fd = |value: &[u8]| {
        (1..=10).contains(&value.len())
            && value.iter().all(u8::is_ascii_digit)
            && (value == b"0" || value[0] != b'0')
    };
    let binary = argv.first().is_some_and(|path| {
        let named = path.rsplit(|byte| *byte == b'/').next() == Some(b"systemd".as_slice());
        let normal = path.first() == Some(&b'/')
            && path[1..]
                .split(|byte| *byte == b'/')
                .all(|part| !part.is_empty() && part != b"." && part != b"..");
        named && normal && trusted(path)
    });
    binary
        && argv.get(1).is_some_and(|scope| *scope == b"--user")
        && match &argv[2..] {
            [] => true,
            [option] => option.strip_prefix(b"--deserialize=").is_some_and(fd),
            [option, value] => *option == b"--deserialize" && fd(value),
            _ => false,
        }
}

/// Where the kernel lets this user read it, `/proc/PID/exe` of the parent is
/// held open and must be the very file its trusted `argv[0]` names (same
/// device and inode), so a renamed or foreign binary cannot pass as systemd.
/// A non-dumpable user-systemd (started through setuid credentials, as on this
/// host) refuses the open; the pinned private socket peer and lifetimes remain
/// the authority then, and argv only narrows the shape.
fn parent_executable(host_pid: u32, argv0: &[u8]) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let binary = TrustedExecutable::verify(
        Path::new(std::ffi::OsStr::from_bytes(argv0)),
        Visibility::Host,
    )
    .context("user-systemd argv[0] is not a trusted system executable")?;
    match File::open(format!("/proc/{host_pid}/exe")) {
        Ok(executable) => {
            let running = executable
                .metadata()
                .context("reading user-systemd parent executable")?;
            let named = fs::metadata(binary.target()).context("reading user-systemd binary")?;
            ensure!(
                (running.dev(), running.ino()) == (named.dev(), named.ino()),
                "user-systemd parent executable is not its trusted argv[0] binary"
            );
        }
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {}
        Err(error) => return Err(error).context("opening user-systemd parent executable"),
    }
    Ok(())
}
fn validate_parent_peer(
    host: &Lifetime,
    manager: &Lifetime,
    uid: u32,
    peer: (u32, u32),
    host_start: Option<u64>,
    own: Option<(u32, u64)>,
) -> Result<()> {
    ensure!(
        peer == (host.pid, uid),
        "private user-systemd peer is not the kernel parent/UID"
    );
    ensure!(
        host_start == Some(host.starttime),
        "user-systemd parent lifetime changed"
    );
    ensure!(
        own == Some((host.pid, manager.starttime)),
        "manager lifetime/kernel parent changed"
    );
    Ok(())
}
fn private_socket(parent: &File, uid: u32) -> Result<File> {
    use std::os::unix::fs::FileTypeExt;
    let file = File::from(
        rustix::fs::openat(
            parent,
            "private",
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .context("pinning private user-systemd socket inode")?,
    );
    let info = file
        .metadata()
        .context("reading private user-systemd socket metadata")?;
    ensure!(
        info.file_type().is_socket() && info.uid() == uid && info.mode() & 0o077 == 0,
        "private user-systemd socket type/owner/mode mismatch"
    );
    Ok(file)
}
fn authenticate_parent(host: &Lifetime, manager: &Lifetime) -> Result<()> {
    let uid = rustix::process::geteuid().as_raw();
    let mut directory = File::from(
        rustix::fs::open(
            "/run",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .context("opening fixed /run directory")?,
    );
    let run_info = directory
        .metadata()
        .context("checking fixed /run directory")?;
    ensure!(
        run_info.uid() == 0 && run_info.mode() & 0o022 == 0,
        "fixed /run owner/mode mismatch"
    );
    for name in ["user".to_owned(), uid.to_string(), "systemd".to_owned()] {
        directory = directory_at(&directory, std::ffi::OsStr::new(&name))
            .with_context(|| format!("opening fixed user-systemd directory {name}"))?;
        let info = directory
            .metadata()
            .context("checking fixed user-systemd directory")?;
        let expected_uid = if name == "user" { 0 } else { uid };
        ensure!(
            info.uid() == expected_uid && info.mode() & 0o022 == 0,
            "fixed user-systemd directory owner/mode mismatch"
        );
    }
    let socket = private_socket(&directory, uid)?;
    let before = socket
        .metadata()
        .context("reading pinned user-systemd socket identity")?;
    let connection = crate::control_transport::stream_socket()
        .context("creating nonblocking private user-systemd peer query")?;
    // A full local backlog is an immediate refusal. No D-Bus message or service
    // mutation is sent; the held directory fixes the endpoint's parent inode.
    let address = rustix::net::SocketAddrUnix::new(format!(
        "/proc/self/fd/{}/private",
        directory.as_raw_fd()
    ))
    .context("forming held private user-systemd socket address")?;
    rustix::net::connect(&connection, &address)
        .context("connecting fixed private user-systemd socket nonblocking")?;
    let peer = crate::control_transport::peer_credentials(&connection)
        .context("authenticating private user-systemd SO_PEERCRED")?;
    validate_parent_peer(
        host,
        manager,
        uid,
        (peer.pid.as_raw_pid() as u32, peer.uid.as_raw()),
        process(host.pid)
            .context("rechecking user-systemd parent lifetime")?
            .map(|identity| identity.1),
        process(manager.pid).context("rechecking manager kernel parent/lifetime")?,
    )?;
    let after = private_socket(&directory, uid)?
        .metadata()
        .context("rechecking private user-systemd socket identity")?;
    ensure!(
        (before.dev(), before.ino()) == (after.dev(), after.ino()),
        "private user-systemd socket inode changed"
    );
    Ok(())
}

/// Proves that `host` is this user's `systemd --user` and the kernel parent of
/// `manager`: the peer of its fixed private socket is that PID and UID, its
/// command line is the user-manager shape with a trusted `systemd` binary
/// (`/proc/PID/exe` the same file where readable), and its lifetime held still
/// throughout (pidfd and start time).
pub(crate) fn attest_user_systemd_parent(host: &Lifetime, manager: &Lifetime) -> Result<()> {
    let host_pid = host.pid;
    // Held across the exe/cmdline reads below: while it reports no exit,
    // the PID cannot name another process.
    let pinned = crate::process_supervisor::pidfd_open(
        rustix::process::Pid::from_raw(
            i32::try_from(host_pid).context("user-systemd parent PID out of range")?,
        )
        .context("user-systemd parent PID is not a process")?,
    )
    .context("pinning user-systemd parent")?;
    authenticate_parent(host, manager)?;
    let mut host_args = Vec::new();
    File::open(format!("/proc/{host_pid}/cmdline"))
        .context("opening user-systemd parent cmdline")?
        .take((MAX_COMMAND_LINE + 1) as u64)
        .read_to_end(&mut host_args)
        .context("reading bounded user-systemd parent cmdline")?;
    ensure!(
        host_args.len() <= MAX_COMMAND_LINE,
        "user-systemd parent command line exceeds bound"
    );
    let argv = split_command_line(&host_args);
    ensure!(
        user_systemd_argv(&argv, trusted_system_binary),
        "parent has unsupported user-systemd argv"
    );
    parent_executable(host_pid, argv[0])?;
    ensure!(
        not_exited(&pinned)?
            && process(host_pid)?.is_some_and(|identity| identity.1 == host.starttime),
        "user-systemd parent lifetime changed"
    );
    Ok(())
}

#[cfg(test)]
#[path = "../tests/manager/service_supervisor.rs"]
mod tests;
