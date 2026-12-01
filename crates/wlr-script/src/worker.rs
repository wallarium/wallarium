//! Concrete nonblocking child owner for the Linux/Unix SceneScript candidate.
use crate::{
    Assignment, Limits, PropertyVm, ScriptError, TickInput, TransactionId,
    protocol::{self, Request, Response},
};
use std::{
    fmt,
    io::{self, Read, Write},
    path::Path,
    process::Command,
    time::{Duration, Instant},
};
use wlr_process::{
    limits::{Profile, Resource},
    supervisor::Supervised,
};

// Delivery/scheduling is distinct from the VM execution budgets (100/5 ms).
// This is a finite delivery allowance, not a source-size throughput guarantee.
const IPC_ALLOWANCE: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum WorkerError {
    InvalidExecutable,
    InvalidInput,
    Spawn,
    Pipe,
    Protocol,
    Exited,
    Timeout,
    Script(ScriptError),
    Busy,
    StaleTransaction,
    Retiring,
}
impl fmt::Display for WorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "script worker {self:?}")
    }
}
impl std::error::Error for WorkerError {}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WorkerEvent {
    Assignment(Assignment),
    Accepted,
}

/// Cleanup is confirmed only by Reaped. Unconfirmed retains the owned Child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retirement {
    Running,
    Unconfirmed,
    Reaped,
}

#[derive(Clone, Copy, Debug)]
enum State {
    Running(TransactionId),
    AwaitingReceipt(Assignment),
    Accepting {
        transaction: TransactionId,
        revision: u64,
    },
    Ready {
        previous: TransactionId,
        revision: u64,
    },
    Retiring,
    Reaped,
}

/// One child, one request/result slot. Errors retain process ownership.
/// Callers must schedule poll at the deadline and poll_retirement until Reaped.
#[must_use = "the child owner must be retained until explicit retirement is confirmed"]
pub struct ScriptWorker {
    child: Supervised,
    state: State,
    request: Vec<u8>,
    written: usize,
    response: Vec<u8>,
    deadline: Instant,
    limits: Limits,
    terminal_error: Option<WorkerError>,
}
impl fmt::Debug for ScriptWorker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScriptWorker")
            .field("state", &self.state)
            .field("terminal_error", &self.terminal_error)
            .finish_non_exhaustive()
    }
}
impl ScriptWorker {
    /// Spawning is a preparation operation; subsequent pipe polls never wait.
    /// The executable must be an explicitly supplied absolute path.
    pub fn spawn(
        executable: &Path,
        source: &str,
        input: TickInput,
        limits: Limits,
    ) -> Result<Self, WorkerError> {
        Self::spawn_kind(executable, source, input, limits, false)
    }

    pub(crate) fn spawn_number(
        executable: &Path,
        source: &str,
        input: TickInput,
        limits: Limits,
    ) -> Result<Self, WorkerError> {
        Self::spawn_kind(executable, source, input, limits, true)
    }

    fn spawn_kind(
        executable: &Path,
        source: &str,
        input: TickInput,
        limits: Limits,
        number: bool,
    ) -> Result<Self, WorkerError> {
        let limits = limits.validate().map_err(WorkerError::Script)?;
        if !executable.is_absolute() {
            return Err(WorkerError::InvalidExecutable);
        }
        if source.len() > limits.source_bytes {
            return Err(WorkerError::Script(ScriptError::SourceLimit));
        }
        let deadline = Instant::now()
            .checked_add(limits.init_budget + IPC_ALLOWANCE)
            .ok_or(WorkerError::InvalidInput)?;
        let request = if number {
            protocol::prepare_number(source, input, limits)
        } else {
            protocol::prepare(source, input, limits)
        };
        let child = Supervised::spawn_piped(&mut Command::new(executable), &LIVE_PROFILE)
            .map_err(|_| WorkerError::Spawn)?;
        // Once spawn succeeds, even setup failure returns a retained owner, with
        // terminal_error visible through poll and explicit retirement required.
        let mut worker = Self {
            child,
            state: State::Running(input.transaction),
            request,
            written: 0,
            response: Vec::with_capacity(protocol::MAX_RESPONSE + 4),
            deadline,
            limits,
            terminal_error: None,
        };
        let setup = worker
            .child
            .set_pipes_nonblocking()
            .map_err(|_| WorkerError::Pipe);
        if let Err(error) = setup {
            worker.retire(error);
        }
        Ok(worker)
    }

    #[must_use]
    pub fn deadline(&self) -> Option<Instant> {
        if matches!(self.state, State::Running(_) | State::Accepting { .. }) {
            Some(self.deadline)
        } else {
            None
        }
    }

    pub fn tick(&mut self, input: TickInput) -> Result<(), WorkerError> {
        let State::Ready { previous, revision } = self.state else {
            return Err(self.admission_error());
        };
        if input.transaction.generation != previous.generation
            || input.transaction.property != previous.property
            || previous.sequence.checked_add(1) != Some(input.transaction.sequence)
            || input.transaction.base_revision != revision
        {
            self.retire(WorkerError::StaleTransaction);
            return Err(WorkerError::StaleTransaction);
        }
        self.admit(protocol::tick(input), State::Running(input.transaction));
        Ok(())
    }

    /// Send only after the host has atomically committed this exact candidate.
    pub fn accept(&mut self, id: TransactionId, revision: u64) -> Result<(), WorkerError> {
        let State::AwaitingReceipt(batch) = self.state else {
            return Err(self.admission_error());
        };
        if id != batch.transaction || revision <= id.base_revision {
            self.retire(WorkerError::StaleTransaction);
            return Err(WorkerError::StaleTransaction);
        }
        self.admit(
            protocol::accept(id, revision),
            State::Accepting {
                transaction: id,
                revision,
            },
        );
        Ok(())
    }

    fn admit(&mut self, request: Vec<u8>, state: State) {
        self.deadline = Instant::now() + self.limits.tick_budget + IPC_ALLOWANCE;
        self.request = request;
        self.written = 0;
        self.response.clear();
        self.state = state;
    }
    fn admission_error(&self) -> WorkerError {
        if matches!(self.state, State::Retiring | State::Reaped) {
            WorkerError::Retiring
        } else {
            WorkerError::Busy
        }
    }

    /// At most64KiB write work and260 bytes read work per call; WouldBlock is Pending.
    pub fn poll(&mut self) -> Result<Option<WorkerEvent>, WorkerError> {
        if let Some(error) = self.terminal_error {
            return Err(error);
        }
        if !matches!(self.state, State::Running(_) | State::Accepting { .. }) {
            return Ok(None);
        }
        // Never dispatch new work after its immutable delivery deadline. A fully
        // sent request may already have a complete reply even if this host was
        // descheduled; the child independently enforces its VM execution budget.
        if Instant::now() >= self.deadline && self.written < self.request.len() {
            self.retire(WorkerError::Timeout);
            return Err(WorkerError::Timeout);
        }
        let result = self.poll_pipes();
        match result {
            Ok(Some(Response::Assignment(batch))) => {
                let State::Running(id) = self.state else {
                    self.retire(WorkerError::Protocol);
                    return Err(WorkerError::Protocol);
                };
                if id != batch.transaction || batch.value.to_f32().is_err() {
                    self.retire(WorkerError::Protocol);
                    return Err(WorkerError::Protocol);
                }
                self.request.clear();
                self.state = State::AwaitingReceipt(batch);
                Ok(Some(WorkerEvent::Assignment(batch)))
            }
            Ok(Some(Response::Accepted)) => {
                let State::Accepting {
                    transaction,
                    revision,
                } = self.state
                else {
                    self.retire(WorkerError::Protocol);
                    return Err(WorkerError::Protocol);
                };
                self.request.clear();
                self.state = State::Ready {
                    previous: transaction,
                    revision,
                };
                Ok(Some(WorkerEvent::Accepted))
            }
            Ok(Some(Response::Fault(error))) => {
                let error = WorkerError::Script(error);
                self.retire(error);
                Err(error)
            }
            Ok(None) if Instant::now() >= self.deadline => {
                self.retire(WorkerError::Timeout);
                Err(WorkerError::Timeout)
            }
            Ok(None) => Ok(None),
            Err(error) => {
                self.retire(error);
                Err(error)
            }
        }
    }

    fn poll_pipes(&mut self) -> Result<Option<Response>, WorkerError> {
        if self.written < self.request.len() {
            let end = (self.written + 64 * 1024).min(self.request.len());
            match self
                .child
                .stdin_mut()
                .ok_or(WorkerError::Pipe)?
                .write(&self.request[self.written..end])
            {
                Ok(0) => return Err(WorkerError::Exited),
                Ok(n) => self.written += n,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        || error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return Err(WorkerError::Pipe),
            }
        }
        let mut bytes = [0; protocol::MAX_RESPONSE + 4];
        let remaining = bytes
            .len()
            .checked_sub(self.response.len())
            .ok_or(WorkerError::Protocol)?;
        if remaining == 0 {
            return Err(WorkerError::Protocol);
        }
        match self
            .child
            .stdout_mut()
            .ok_or(WorkerError::Pipe)?
            .read(&mut bytes[..remaining])
        {
            Ok(0) => return Err(WorkerError::Exited),
            Ok(n) => self.response.extend_from_slice(&bytes[..n]),
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.kind() == io::ErrorKind::Interrupted =>
            {
                return Ok(None);
            }
            Err(_) => return Err(WorkerError::Pipe),
        }
        if self.response.len() < 4 {
            return Ok(None);
        }
        let length = u32::from_le_bytes(
            self.response[..4]
                .try_into()
                .map_err(|_| WorkerError::Protocol)?,
        ) as usize;
        if length > protocol::MAX_RESPONSE || length == 0 || self.response.len() > length + 4 {
            return Err(WorkerError::Protocol);
        }
        if self.response.len() < length + 4 {
            return Ok(None);
        }
        protocol::decode_response(&self.response[4..])
            .map(Some)
            .map_err(|_| WorkerError::Protocol)
    }

    /// Independent of credit and never waits. Ownership remains until reap.
    pub fn stop(&mut self) {
        self.retire(WorkerError::Retiring);
    }
    pub fn reject(&mut self) {
        self.retire(WorkerError::Script(ScriptError::Faulted));
    }
    pub(crate) fn retire(&mut self, error: WorkerError) {
        if matches!(self.state, State::Reaped) {
            return;
        }
        self.state = State::Retiring;
        self.terminal_error.get_or_insert(error);
        self.request.clear();
        self.response.clear();
        // Kills the child's whole group; failure does not release ownership.
        self.child.kill();
        drop(self.child.take_stdin());
        drop(self.child.take_stdout());
    }
    pub fn poll_retirement(&mut self) -> Retirement {
        match self.state {
            State::Reaped => Retirement::Reaped,
            State::Retiring => match self.child.try_reap() {
                Ok(Some(_)) => {
                    self.state = State::Reaped;
                    Retirement::Reaped
                }
                Ok(None) | Err(_) => Retirement::Unconfirmed,
            },
            _ => Retirement::Running,
        }
    }
}
const FILE_BYTES: u64 = 64 << 20;
/// Address space of a SceneScript child. Its VM heap is at most 64 MiB
/// (`Limits`, `SceneLimits`); the binary, libc, QuickJS stack and 16 MiB IPC
/// buffers add tens of MiB more. 1 GiB leaves an order of magnitude of headroom,
/// yet a runaway native allocation (QuickJS's own limit does not cover a bug in
/// QuickJS itself) fails in the child instead of pressing on the desktop.
/// QuickJS reserves no large virtual regions, so `RLIMIT_AS` is usable as is.
#[cfg(not(target_vendor = "apple"))]
const ADDRESS_BYTES: u64 = 1 << 30;
/// CPU budget of the one-shot snapshot child: at most 3600 ticks of 5 ms plus
/// a 100 ms setup is ~18 s of VM time; 60 s is headroom, not a target.
const SNAPSHOT_CPU_SECONDS: u64 = 60;
/// Descriptor budget of a script child (`RLIMIT_NOFILE`). The child opens no
/// files of its own: it speaks over the three stdio pipes, QuickJS has no file
/// or socket API, and only the C library opens the time-zone file briefly for
/// `Date`. 64 matches the shader worker and is an order of magnitude of
/// headroom for lazy libc opens, yet a descriptor leak (a bug in the worker or
/// QuickJS) fails in the child instead of reaching the desktop's limit.
/// Descriptors leaked in from the parent keep working; the cap only refuses
/// new ones at or above it.
const OPEN_FILES: u64 = 64;

/// Kernel budget of a long-lived child (property, text batch, live scene):
/// own process group (always, by the supervisor), `no_new_privs`, address
/// space, file size, no core dumps, open descriptors. No `RLIMIT_CPU`: it counts the whole
/// lifetime, so any fixed cap would kill a healthy wallpaper after hours;
/// runaway work is cut by the host's wall deadlines. No address-space limit on
/// macOS (`wlr_process::limits::Resource`).
///
/// This and [`SNAPSHOT_PROFILE`] are the only place script limits are chosen:
/// the supervisor applies them between fork and exec, and the child again
/// ([`child_containment`]).
pub(crate) const LIVE_PROFILE: Profile = Profile {
    limits: &[
        #[cfg(not(target_vendor = "apple"))]
        (Resource::AddressSpace, ADDRESS_BYTES),
        (Resource::FileSize, FILE_BYTES),
        (Resource::CoreSize, 0),
        (Resource::OpenFiles, OPEN_FILES),
    ],
    #[cfg(target_os = "linux")]
    no_new_privs: true,
};
/// Kernel budget of the one-shot snapshot child: [`LIVE_PROFILE`] plus CPU.
pub(crate) const SNAPSHOT_PROFILE: Profile = Profile {
    limits: &[
        #[cfg(not(target_vendor = "apple"))]
        (Resource::AddressSpace, ADDRESS_BYTES),
        (Resource::CpuSeconds, SNAPSHOT_CPU_SECONDS),
        (Resource::FileSize, FILE_BYTES),
        (Resource::CoreSize, 0),
        (Resource::OpenFiles, OPEN_FILES),
    ],
    #[cfg(target_os = "linux")]
    no_new_privs: true,
};

/// Containment every script child applies to itself before it reads the
/// first protocol byte: its `profile` again (a worker started some other way
/// is bounded too; never raises what the launcher already set); on macOS also
/// a deny-default Seatbelt profile (no files, network, processes or Mach
/// services; the stdio pipes are already open) that admits only reading the
/// time-zone database. Failure exits before any authored input is read.
pub(crate) fn child_containment(profile: &Profile) -> io::Result<()> {
    profile.apply().map_err(io::Error::other)?;
    #[cfg(target_os = "macos")]
    wlr_process::seatbelt::confine(&script_profile().map_err(io::Error::other)?)
        .map_err(io::Error::other)?;
    Ok(())
}

/// Real paths (Seatbelt matches resolved paths) of the time-zone data the C
/// library reads for local time in `Date`: `/etc/localtime` links into
/// `/var/db/timezone`, and `/usr/share/zoneinfo` points there too on current
/// macOS. Read-only system data. **[not verified on a Mac]**
#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "macOS profile, tested everywhere")
)]
const ZONE_DATA: [&str; 3] = [
    "/private/etc/localtime",
    "/private/var/db/timezone",
    "/usr/share/zoneinfo",
];

/// The macOS profile of every script child.
#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "macOS profile, tested everywhere")
)]
fn script_profile() -> Result<wlr_process::seatbelt::Profile, wlr_process::seatbelt::ProfileError> {
    ZONE_DATA.iter().try_fold(
        wlr_process::seatbelt::Profile::deny_default(),
        |profile, path| profile.allow(wlr_process::seatbelt::Rule::ReadTree(Path::new(path))),
    )
}

/// Dedicated child entry point. Blocking IO is confined to this supervised process.
/// Errors cause process exit; no raw exception/diagnostic strings enter stdout.
pub fn run_worker_stdio() -> io::Result<()> {
    // Enforce child budgets independently of the host's GPU/memfd file budget.
    // Failure exits before any authored protocol input is read or VM is created.
    child_containment(&LIVE_PROFILE)?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut vm = None;
    loop {
        let mut header = [0_u8; 4];
        input.read_exact(&mut header)?;
        let length = u32::from_le_bytes(header) as usize;
        if length == 0 || length > protocol::MAX_REQUEST {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bytes = vec![0; length];
        input.read_exact(&mut bytes)?;
        let request = protocol::decode_request(bytes)
            .map_err(|()| io::Error::from(io::ErrorKind::InvalidData))?;
        let result = match request {
            Request::Prepare {
                source,
                input,
                limits,
                number,
            } if vm.is_none() => {
                let prepared = if number {
                    PropertyVm::prepare_number(&source, input, limits)
                } else {
                    PropertyVm::prepare(&source, input, limits)
                };
                prepared.map(|(prepared, batch)| {
                    vm = Some(prepared);
                    Response::Assignment(batch)
                })
            }
            Request::Tick(input) => vm
                .as_mut()
                .ok_or(ScriptError::Faulted)
                .and_then(|vm| vm.tick(input))
                .map(Response::Assignment),
            Request::Accept {
                transaction,
                revision,
            } => vm
                .as_mut()
                .ok_or(ScriptError::Faulted)
                .and_then(|vm| vm.accept(transaction, revision))
                .map(|()| Response::Accepted),
            Request::Prepare { .. } => Err(ScriptError::Busy),
        };
        let fault = result.is_err();
        let bytes = protocol::response(result.unwrap_or_else(Response::Fault));
        output.write_all(&bytes)?;
        output.flush()?;
        if fault {
            return Ok(());
        }
    }
}

#[cfg(test)]
#[path = "worker/seatbelt_tests.rs"]
mod seatbelt_tests;

#[cfg(test)]
#[path = "worker/file_limit_tests.rs"]
mod file_limit_tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "worker/kernel_limit_tests.rs"]
mod kernel_limit_tests;
#[cfg(test)]
#[path = "worker/late_poll_tests.rs"]
mod late_poll_tests;
