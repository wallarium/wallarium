//! Persistent shader workers on Linux and macOS. Each child owns one process
//! group and handles one framed request at a time, over its inherited pipes.
//! Linux applies RLIMIT_AS (address space, not RSS) and no_new_privs. macOS
//! applies deny-default Seatbelt with no file rules before reading stdin.
//!
//! Supervision proves direct-child reap and settles the group signal before
//! releasing the PID. The trusted compiler does not launch subprocesses.

use std::{
    cell::Cell,
    io::{self, Read, Write},
    mem::size_of,
    os::{fd::AsFd, unix::process::ExitStatusExt},
    path::Path,
    process::Command,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    process::{Rlimit, Signal, getrlimit, setrlimit},
    time::{ClockId, clock_gettime},
};
use wlr_content::shader::{
    model::{CompileRequest, CompileResponse, SpikeError},
    worker::{CleanupError, PROGRAM_SECONDS, ShaderHostError, ShaderWorkerCleanup},
};
use wlr_process::{
    limits::{Inherited, Profile, Resource, cap_inherited, restore_cpu_signal},
    supervisor::Supervised,
};

const SERVE: &str = "--wlr-shader-worker-serve";
const IPC_BYTES: usize = 8 << 20;
const LENGTH_BYTES: usize = size_of::<u32>();
const REQUEST_ID_BYTES: usize = size_of::<u64>();
const HEADER_BYTES: usize = LENGTH_BYTES + REQUEST_ID_BYTES;
#[cfg(target_os = "linux")]
const ADDRESS_BYTES: u64 = 512 << 20;
// Bound lifetime CPU even when the host is suspended and the worker defeats
// its per-request soft limit.
const TOTAL_CPU_SECONDS: u64 = 3 * PROGRAM_SECONDS;
const MAX_WORKERS: usize = 8;
const MAX_REQUESTS: u64 = 256;
const RETIRE_WAIT: Duration = Duration::from_millis(500);
const POLL_SLICE: Duration = Duration::from_millis(5);
const EXIT_STATUS_WAIT: Duration = Duration::from_millis(25);

fn error(feature: &str, detail: impl Into<String>) -> SpikeError {
    SpikeError::new("worker", feature, detail)
}

fn failed(value: impl std::fmt::Display) -> ShaderHostError {
    ShaderHostError::Failed(value.to_string())
}

fn frame_too_large() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "IPC exceeds 8 MiB")
}

/// A frame is a little-endian payload length and request ID, then JSON.
/// Clean EOF is distinct from a short header or a short payload.
fn read_frame(reader: &mut impl Read, bytes: &mut Vec<u8>) -> io::Result<Option<u64>> {
    let mut length = [0; LENGTH_BYTES];
    let mut received = 0;
    while received < LENGTH_BYTES {
        match reader.read(&mut length[received..]) {
            Ok(0) if received == 0 => return Ok(None),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(count) => received += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            Err(error) => return Err(error),
        }
    }
    let len = u32::from_le_bytes(length) as usize;
    if len > IPC_BYTES {
        return Err(frame_too_large());
    }
    let mut request_id = [0; REQUEST_ID_BYTES];
    reader.read_exact(&mut request_id)?;
    bytes.resize(len, 0);
    reader.read_exact(bytes)?;
    Ok(Some(u64::from_le_bytes(request_id)))
}

fn write_frame(writer: &mut impl Write, frame: &mut [u8], request_id: u64) -> io::Result<()> {
    frame[LENGTH_BYTES..HEADER_BYTES].copy_from_slice(&request_id.to_le_bytes());
    writer.write_all(frame)
}

struct BoundedFrame<F> {
    bytes: Vec<u8>,
    check: F,
}

impl<F: Fn() -> Result<(), SpikeError>> BoundedFrame<F> {
    fn new(check: F) -> Self {
        Self {
            bytes: vec![0; HEADER_BYTES],
            check,
        }
    }

    fn finish(mut self) -> Vec<u8> {
        let len = (self.bytes.len() - HEADER_BYTES) as u32;
        self.bytes[..LENGTH_BYTES].copy_from_slice(&len.to_le_bytes());
        self.bytes
    }
}

impl<F: Fn() -> Result<(), SpikeError>> Write for BoundedFrame<F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        (self.check)().map_err(io::Error::other)?;
        if bytes.len() > (IPC_BYTES + HEADER_BYTES).saturating_sub(self.bytes.len()) {
            return Err(frame_too_large());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Applied before exec and again before reading authored bytes. CPU's hard
/// ceiling stays fixed; the worker updates the soft ceiling for each request.
const PROFILE: Profile = Profile {
    limits: &[
        #[cfg(target_os = "linux")]
        (Resource::AddressSpace, ADDRESS_BYTES),
        (Resource::CpuSeconds, TOTAL_CPU_SECONDS),
        (Resource::FileSize, IPC_BYTES as u64),
        (Resource::CoreSize, 0),
        (Resource::OpenFiles, 64),
    ],
    #[cfg(target_os = "linux")]
    no_new_privs: true,
};

fn cpu_cap() -> u64 {
    let limits = getrlimit(rustix::process::Resource::Cpu);
    cap_inherited(
        TOTAL_CPU_SECONDS,
        Inherited {
            soft: limits.current,
            hard: limits.maximum,
        },
    )
}

fn set_request_cpu(hard: u64, request_seconds: u64) -> Result<(), SpikeError> {
    let used = clock_gettime(ClockId::ProcessCPUTime);
    let used_rounded_up = used.tv_sec as u64 + u64::from(used.tv_nsec > 0);
    setrlimit(
        rustix::process::Resource::Cpu,
        Rlimit {
            current: Some(hard.min(used_rounded_up.saturating_add(request_seconds))),
            maximum: Some(hard),
        },
    )
    .map_err(|value| error("setrlimit", value.to_string()))
}

#[cfg(any(target_os = "macos", test))]
fn seatbelt_profile() -> wlr_process::seatbelt::Profile {
    wlr_process::seatbelt::Profile::deny_default()
}

fn pin_to_worker_cpus() {
    // Compile on the helpers' non-low-power CPUs by narrowing the inherited mask.
    wlr_cpu::worker_set(1).pin_current_thread();
}

pub(crate) fn worker_main(args: &[String]) -> Result<(), SpikeError> {
    if args != [SERVE] {
        return Err(error("arguments", "expected --wlr-shader-worker-serve"));
    }
    pin_to_worker_cpus();
    PROFILE.apply().map_err(|value| match value {
        #[cfg(target_os = "linux")]
        wlr_process::limits::LimitError::NoNewPrivs(_) => error("no_new_privs", value.to_string()),
        _ => error("setrlimit", value.to_string()),
    })?;
    restore_cpu_signal().map_err(|value| error("sigxcpu", value.to_string()))?;
    let hard = cpu_cap();
    #[cfg(target_os = "macos")]
    wlr_process::seatbelt::confine(&seatbelt_profile())
        .map_err(|value| error("sandbox", value.to_string()))?;

    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut bytes = Vec::new();
    loop {
        set_request_cpu(hard, PROGRAM_SECONDS)?;
        let Some(request_id) = read_frame(&mut stdin, &mut bytes)
            .map_err(|value| error("ipc_read", value.to_string()))?
        else {
            return Ok(());
        };
        let request: CompileRequest = serde_json::from_slice(&bytes)
            .map_err(|value| error("request_json", value.to_string()))?;
        #[cfg(all(test, target_os = "linux"))]
        if let CompileRequest::Prepare(source) = &request
            && source.label == tests::CPU_LIMIT_REQUEST
        {
            set_request_cpu(hard, 1)?;
            loop {
                std::hint::spin_loop();
            }
        }
        let response = wlr_content::shader::worker::serve(request);
        let mut frame = BoundedFrame::new(|| Ok(()));
        serde_json::to_writer(&mut frame, &response)
            .map_err(|value| error("response_json", value.to_string()))?;
        write_frame(&mut stdout, &mut frame.finish(), request_id)
            .and_then(|()| stdout.flush())
            .map_err(|value| error("ipc_write", value.to_string()))?;
    }
}

#[derive(Clone, Copy)]
enum Stop {
    Cancelled,
    Deadline,
}

struct Budget<'a> {
    end: Instant,
    cancel: &'a dyn Fn() -> bool,
    stopped: Cell<Option<Stop>>,
}

impl Budget<'_> {
    fn check(&self) -> Result<(), SpikeError> {
        let stop = self.stopped.get().or_else(|| {
            if (self.cancel)() {
                Some(Stop::Cancelled)
            } else if Instant::now() >= self.end {
                Some(Stop::Deadline)
            } else {
                None
            }
        });
        self.stopped.set(stop);
        match stop {
            None => Ok(()),
            Some(Stop::Cancelled) => Err(error("cancelled", "host requested stop")),
            Some(Stop::Deadline) => Err(error("program_timeout", "host/program deadline")),
        }
    }

    fn slice(&self) -> Duration {
        POLL_SLICE.min(self.end.saturating_duration_since(Instant::now()))
    }
}

/// Adapts a supervisor-owned nonblocking pipe to checked frame I/O.
struct Pipe<'a, 'b, Fd> {
    fd: &'a mut Fd,
    budget: &'a Budget<'b>,
}

impl<Fd: AsFd> Pipe<'_, '_, Fd> {
    fn transfer(
        &mut self,
        flags: PollFlags,
        mut transfer: impl FnMut(&mut Fd) -> io::Result<usize>,
    ) -> io::Result<usize> {
        loop {
            self.budget.check().map_err(io::Error::other)?;
            match transfer(self.fd) {
                Err(value) if value.kind() == io::ErrorKind::Interrupted => continue,
                Err(value) if value.kind() == io::ErrorKind::WouldBlock => (),
                result => return result,
            }
            let mut fds = [PollFd::new(self.fd, flags)];
            let timeout =
                Timespec::try_from(self.budget.slice()).expect("poll slice fits timespec");
            match poll(&mut fds, Some(&timeout)) {
                Ok(_) | Err(rustix::io::Errno::INTR) => (),
                Err(value) => return Err(value.into()),
            }
        }
    }
}

impl<Fd: AsFd + Read> Read for Pipe<'_, '_, Fd> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.transfer(PollFlags::IN, |fd| fd.read(bytes))
    }
}

impl<Fd: AsFd + Write> Write for Pipe<'_, '_, Fd> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.transfer(PollFlags::OUT, |fd| fd.write(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug, Default)]
struct Capacity {
    occupied: AtomicUsize,
    available: Condvar,
}

/// A slot stays charged throughout spawn, checkout, retry and pending cleanup.
#[derive(Debug)]
struct Slot {
    capacity: Arc<Capacity>,
    release_on_drop: bool,
}

impl Drop for Slot {
    fn drop(&mut self) {
        if self.release_on_drop {
            self.capacity.occupied.fetch_sub(1, Ordering::Relaxed);
            self.capacity.available.notify_one();
        }
    }
}

#[derive(Debug)]
struct Worker {
    child: Option<Supervised>,
    slot: Option<Slot>,
    requests: u64,
    recycle_at: Instant,
}

/// How long a worker serves: the compiler is single-threaded, so age bounds
/// CPU time from above. Recycle before reusing a worker with less than one
/// request plus a second for rounding left under its lifetime CPU cap.
fn worker_lifetime() -> Duration {
    Duration::from_secs(cpu_cap().saturating_sub(PROGRAM_SECONDS + 1))
}

impl Worker {
    fn spawn(
        executable: &Path,
        slot: Slot,
        lifetime: Duration,
        budget: &Budget<'_>,
    ) -> Result<Self, ShaderHostError> {
        budget.check().map_err(failed)?;
        let recycle_at = Instant::now() + lifetime;
        let child = Supervised::spawn_piped(&mut command(executable), &PROFILE)
            .map_err(|value| failed(format!("shader worker spawn: {value}")))?;
        let mut worker = Self {
            child: Some(child),
            slot: Some(slot),
            requests: 0,
            recycle_at,
        };
        if let Err(value) = worker.child_mut().set_pipes_nonblocking() {
            let reason = format!("shader worker pipes: {value}");
            worker.stop(&reason)?;
            return Err(failed(reason));
        }
        Ok(worker)
    }

    fn recycle(&self) -> bool {
        self.requests > 0 && (self.requests >= MAX_REQUESTS || Instant::now() >= self.recycle_at)
    }

    fn child_mut(&mut self) -> &mut Supervised {
        self.child.as_mut().expect("worker still owns its child")
    }

    fn replace(
        mut self,
        executable: &Path,
        lifetime: Duration,
        budget: &Budget<'_>,
    ) -> Result<Self, ShaderHostError> {
        let slot = self
            .slot
            .take()
            .expect("retired worker still holds its slot");
        Self::spawn(executable, slot, lifetime, budget)
    }

    fn exchange(
        &mut self,
        request: &CompileRequest,
        frame: &mut [u8],
        budget: &Budget<'_>,
    ) -> Result<CompileResponse, String> {
        // Bytes already waiting before a request are unsolicited. The ID
        // check also rejects delayed responses to earlier requests.
        let stdout = self
            .child_mut()
            .stdout_mut()
            .expect("checked-out worker has stdout");
        loop {
            budget.check().map_err(|value| value.to_string())?;
            match stdout.read(&mut [0]) {
                Err(value) if value.kind() == io::ErrorKind::WouldBlock => break,
                Err(value) if value.kind() == io::ErrorKind::Interrupted => continue,
                Err(value) => return Err(error("ipc_read", value.to_string()).to_string()),
                Ok(0) => return Err(error("ipc_read", "missing shader response frame").to_string()),
                Ok(_) => {
                    return Err(error("ipc_read", "unsolicited shader response bytes").to_string());
                }
            }
        }
        self.requests += 1;
        let request_id = self.requests;
        write_frame(
            &mut Pipe {
                fd: self
                    .child_mut()
                    .stdin_mut()
                    .expect("checked-out worker has stdin"),
                budget,
            },
            frame,
            request_id,
        )
        .map_err(|value| error("ipc_write", value.to_string()).to_string())?;

        let mut bytes = Vec::new();
        let received_id = read_frame(
            &mut Pipe {
                fd: self
                    .child_mut()
                    .stdout_mut()
                    .expect("checked-out worker has stdout"),
                budget,
            },
            &mut bytes,
        )
        .map_err(|value| error("ipc_read", value.to_string()).to_string())?;
        let Some(received_id) = received_id else {
            return Err(error("ipc_read", "missing shader response frame").to_string());
        };
        if received_id != request_id {
            return Err(format!(
                "shader response request ID mismatch: expected {request_id}, got {received_id}"
            ));
        }
        let response = serde_json::from_slice(&bytes)
            .map_err(|value| format!("shader response JSON: {value}"))?;
        match (request, &response) {
            (CompileRequest::Prepare(_), CompileResponse::Prepared(_))
            | (CompileRequest::Compile { .. }, CompileResponse::Compiled(_))
            | (CompileRequest::Compare(_), CompileResponse::Compared(_)) => Ok(response),
            (CompileRequest::Prepare(_), _) => {
                Err("shader response phase mismatch: expected prepare".into())
            }
            (CompileRequest::Compile { .. }, _) => {
                Err("shader response phase mismatch: expected compile".into())
            }
            (CompileRequest::Compare(_), _) => {
                Err("shader response phase mismatch: expected compare".into())
            }
        }
    }

    fn stop(mut self, reason: &str) -> Result<Self, ShaderHostError> {
        match self.child_mut().retire_until(Instant::now() + RETIRE_WAIT) {
            Ok(_) => Ok(self),
            Err(value) => Err(ShaderHostError::CleanupUnconfirmed {
                reason: format!("{value}; original failure: {reason}"),
                cleanup: Box::new(PendingCleanup(vec![self])),
            }),
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let mut child = self.child.take().expect("worker still owns its child");
        if child.retire_until(Instant::now() + RETIRE_WAIT).is_err()
            && let Some(mut slot) = self.slot.take()
        {
            slot.release_on_drop = false;
            child.reap_in_background(move |result| {
                // Both Ok(Some(status)) and Ok(None) complete the wait.
                slot.release_on_drop = result.is_ok();
                drop(slot);
            });
        }
    }
}

// Each owned worker performs the bounded kill and reap when this guard drops.
#[derive(Debug)]
struct PendingCleanup(Vec<Worker>);

impl ShaderWorkerCleanup for PendingCleanup {
    fn retry_retire(&mut self, deadline: Instant) -> Result<(), CleanupError> {
        let end = deadline.min(Instant::now() + RETIRE_WAIT);
        let mut first_error = None;
        self.0
            .retain_mut(|worker| match worker.child_mut().retire_until(end) {
                Ok(_) => false,
                Err(value) => {
                    first_error.get_or_insert(value);
                    true
                }
            });
        match first_error {
            None => Ok(()),
            Some(value) => Err(CleanupError {
                reason: value.to_string(),
            }),
        }
    }
}

#[derive(Debug, Default)]
struct Idle {
    // Dropping the pool drops each worker, including during unwinding.
    workers: Vec<Worker>,
    closed: bool,
}

#[derive(Debug)]
pub(crate) struct Pool {
    idle: Mutex<Idle>,
    capacity: Arc<Capacity>,
    max_workers: usize,
    /// Age at which a worker is recycled before its next request.
    worker_lifetime: Duration,
}

fn pool_worker_count(affinity_cpus: Option<usize>, available: usize) -> usize {
    affinity_cpus
        .unwrap_or(available)
        .min(available)
        .clamp(1, MAX_WORKERS)
}

impl Default for Pool {
    fn default() -> Self {
        Self::with_worker_lifetime(worker_lifetime())
    }
}

impl Pool {
    pub(crate) fn with_worker_lifetime(worker_lifetime: Duration) -> Self {
        let cpus = wlr_cpu::worker_set(MAX_WORKERS).cpus;
        let available = std::thread::available_parallelism().map_or(1, |count| count.get());
        let max_workers = pool_worker_count(cpus.as_ref().map(Vec::len), available);
        Self {
            idle: Mutex::default(),
            capacity: Arc::default(),
            max_workers,
            worker_lifetime,
        }
    }

    pub(crate) fn max_workers(&self) -> usize {
        self.max_workers
    }

    fn checkout(&self, executable: &Path, budget: &Budget<'_>) -> Result<Worker, ShaderHostError> {
        loop {
            budget.check().map_err(failed)?;
            let mut idle = self.idle.lock().expect("shader worker pool poisoned");
            if idle.closed {
                return Err(failed("shader worker pool is retired"));
            }
            if let Some(worker) = idle.workers.pop() {
                return Ok(worker);
            }
            if self.capacity.occupied.load(Ordering::Relaxed) < self.max_workers {
                // Only callers holding the idle mutex may reserve a slot.
                let capacity = Arc::clone(&self.capacity);
                capacity.occupied.fetch_add(1, Ordering::Relaxed);
                let slot = Slot {
                    capacity,
                    release_on_drop: true,
                };
                drop(idle);
                return Worker::spawn(executable, slot, self.worker_lifetime, budget);
            }
            let _wait = self
                .capacity
                .available
                .wait_timeout(idle, budget.slice())
                .expect("shader worker pool poisoned while waiting for an idle worker");
        }
    }

    fn checkin(&self, worker: Worker) -> Result<(), ShaderHostError> {
        let mut idle = self.idle.lock().expect("shader worker pool poisoned");
        if idle.closed {
            drop(idle);
            worker.stop("shader worker pool retired while the request was active")?;
        } else {
            idle.workers.push(worker);
            self.capacity.available.notify_one();
        }
        Ok(())
    }

    pub(crate) fn transact(
        &self,
        executable: &Path,
        request: &CompileRequest,
        end: Instant,
        cancel: &dyn Fn() -> bool,
    ) -> Result<CompileResponse, ShaderHostError> {
        let budget = Budget {
            end,
            cancel,
            stopped: Cell::new(None),
        };
        budget.check().map_err(failed)?;
        if !executable.is_absolute() {
            return Err(failed(
                "trusted shader worker must be an absolute executable capability path",
            ));
        }
        let mut frame = BoundedFrame::new(|| budget.check());
        if let Err(value) = serde_json::to_writer(&mut frame, request) {
            budget.check().map_err(failed)?;
            return Err(failed(format!("shader request JSON: {value}")));
        }
        let mut frame = frame.finish();

        let mut worker = self.checkout(executable, &budget)?;
        if worker.recycle() {
            worker = worker.stop("shader worker recycle")?.replace(
                executable,
                self.worker_lifetime,
                &budget,
            )?;
        }
        // A fresh worker already gives the request its own process, exactly as
        // a one-shot child did; only a reused worker earns one fresh retry.
        let mut retry = worker.requests > 0;
        loop {
            let response = worker.exchange(request, &mut frame, &budget);
            if let Err(value) = budget.check() {
                worker.stop(&value.to_string())?;
                return Err(failed(value));
            }
            let reason = match response {
                Ok(response) => {
                    self.checkin(worker)?;
                    return Ok(response);
                }
                Err(reason) => reason,
            };

            // EOF can precede the exit event; let a worker that is exiting
            // naturally publish its status before issuing the group kill.
            let exited = wait_for_exit(
                worker.child_mut(),
                end.min(Instant::now() + EXIT_STATUS_WAIT),
            );
            if let Err(value) = budget.check() {
                worker.stop(&value.to_string())?;
                return Err(failed(value));
            }
            worker = worker.stop(&reason)?;
            if !retry {
                let status = worker
                    .child_mut()
                    .reaped()
                    .expect("retirement confirmed the reap");
                return Err(
                    if !status.success()
                        && (exited || status.signal() != Some(Signal::KILL.as_raw()))
                    {
                        failed(format!("shader worker exited {status}"))
                    } else {
                        failed(reason)
                    },
                );
            }
            retry = false;
            worker = worker.replace(executable, self.worker_lifetime, &budget)?;
        }
    }

    pub(crate) fn retire(&self, deadline: Instant) -> Result<(), Box<dyn ShaderWorkerCleanup>> {
        let mut workers = {
            let mut idle = self.idle.lock().expect("shader worker pool poisoned");
            idle.closed = true;
            self.capacity.available.notify_all();
            std::mem::take(&mut idle.workers)
        };
        let now = Instant::now();
        let end = deadline.min(now + RETIRE_WAIT);
        // Give every worker EOF at once and reserve part of the same bound to
        // kill and reap any that did not exit on EOF.
        let grace_end = now + end.saturating_duration_since(now) / 2;
        for worker in &mut workers {
            drop(worker.child_mut().take_stdin());
        }
        for worker in &mut workers {
            wait_for_exit(worker.child_mut(), grace_end);
        }
        // Settle every process group before waiting for any individual reap.
        for worker in &mut workers {
            worker.child_mut().kill();
        }

        let mut pending = PendingCleanup(workers);
        match pending.retry_retire(end) {
            Ok(()) => Ok(()),
            Err(_) => Err(Box::new(pending)),
        }
    }
}

fn wait_for_exit(child: &mut Supervised, end: Instant) -> bool {
    loop {
        match child.wait_exit(end.saturating_duration_since(Instant::now())) {
            Ok(true) => return true,
            Ok(false) if Instant::now() < end => (),
            Ok(false) | Err(_) => return false,
        }
    }
}

fn command(executable: &Path) -> Command {
    // The host passes the capability path verbatim and sets no environment.
    let mut command = Command::new(executable);
    command.arg(SERVE);
    command
}

// The manual probes use an independent process for each sampled response.
#[cfg(test)]
fn transact(
    executable: &Path,
    request: &CompileRequest,
    deadline: Instant,
    cancel: &dyn Fn() -> bool,
) -> Result<CompileResponse, ShaderHostError> {
    Pool::default().transact(executable, request, deadline, cancel)
}

#[cfg(test)]
use std::{
    fs::File,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
};

#[cfg(test)]
use rustix::fs::{Mode, OFlags};

// The manual response exporter writes owned evidence files.
#[cfg(test)]
fn create_file(directory: &Path, name: &str) -> Result<File, SpikeError> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(directory.join(name))
        .map_err(|value| error("evidence_create", value.to_string()))
}

#[cfg(test)]
#[path = "unix_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "a44_export_tests.rs"]
mod a44_export_tests;
