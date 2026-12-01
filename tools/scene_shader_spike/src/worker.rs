//! Owned serial compiler process with bounded private file IPC and retirement.
//!
//! RLIMIT_AS is an address-space limit. RSS is sampled separately; the sampler
//! can miss short peaks and is not a kernel RSS quota. The child's VmHWM is also
//! recorded on normal completion. Native dependency build cost is outside this API.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

use rustix::fs::{Mode, OFlags, ResolveFlags};
use rustix::process::{Pid, Resource, Rlimit, Signal, WaitId, WaitIdOptions};
use serde::{Deserialize, Serialize};

use crate::model::{CompileRequest, CompileResponse, SpikeError};

pub const IPC_BYTES: usize = 8 << 20;
pub const ADDRESS_BYTES: u64 = 512 << 20;
pub const PROGRAM_SECONDS: u64 = 10;
pub const JOB_SECONDS: u64 = 60;
pub const RETIRE_MILLIS: u64 = 500;
static NEXT: AtomicU64 = AtomicU64::new(0);

fn err(feature: &str, detail: impl Into<String>) -> SpikeError {
    SpikeError::new("worker", feature, detail)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WorkerRecord {
    pub ipc_directory: PathBuf,
    pub status: String,
    pub elapsed_millis: u64,
    pub address_limit_bytes: u64,
    pub sampled_peak_rss_kib: u64,
    pub rss_note: String,
    pub direct_child_reaped: bool,
    pub group_signal_sent: bool,
    pub retirement_scope: String,
    pub exit_code: Option<i32>,
    pub request_sha256: String,
    pub response_sha256: Option<String>,
    pub response: Option<CompileResponse>,
    pub error: Option<SpikeError>,
}

pub struct Cancellation {
    cancelled: Arc<AtomicBool>,
    registrations: Vec<signal_hook::SigId>,
}
impl Cancellation {
    pub fn install() -> Result<Self, SpikeError> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut registrations = Vec::new();
        for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
            match signal_hook::flag::register(signal, Arc::clone(&cancelled)) {
                Ok(id) => registrations.push(id),
                Err(e) => {
                    for id in registrations {
                        signal_hook::low_level::unregister(id);
                    }
                    return Err(err("signal_install", e.to_string()));
                }
            }
        }
        Ok(Self {
            cancelled,
            registrations,
        })
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
    pub fn request_stop(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}
impl Drop for Cancellation {
    fn drop(&mut self) {
        for id in self.registrations.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

pub fn private_directory(parent: &Path) -> Result<PathBuf, SpikeError> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| err("clock", e.to_string()))?
        .as_nanos();
    let path = parent.join(format!(
        "compiler-{}-{stamp}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .map_err(|e| err("private_directory", e.to_string()))?;
    Ok(path)
}

pub fn write_private(path: &Path, bytes: &[u8]) -> Result<(), SpikeError> {
    if bytes.len() > IPC_BYTES {
        return Err(err("ipc_bytes", "8 MiB"));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| err("ipc_create", e.to_string()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| err("ipc_write", e.to_string()))
}

fn ipc_root(path: &Path) -> Result<File, SpikeError> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(|e| err("ipc_root", e.to_string()))?;
    let root = File::from(fd);
    let meta = root
        .metadata()
        .map_err(|e| err("ipc_metadata", e.to_string()))?;
    if meta.uid() != rustix::process::getuid().as_raw() || meta.mode() & 0o777 != 0o700 {
        return Err(err("ipc_ownership", "owned mode0700 directory required"));
    }
    Ok(root)
}

fn ipc_file(root: &File, name: &str, write: bool) -> Result<File, SpikeError> {
    let flags = if write {
        OFlags::WRONLY
    } else {
        OFlags::RDONLY
    };
    let fd = rustix::fs::openat2(
        root,
        name,
        flags | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    )
    .map_err(|e| err("ipc_openat2", e.to_string()))?;
    let file = File::from(fd);
    let meta = file
        .metadata()
        .map_err(|e| err("ipc_metadata", e.to_string()))?;
    if !meta.is_file()
        || meta.uid() != rustix::process::getuid().as_raw()
        || meta.mode() & 0o777 != 0o600
        || meta.len() > IPC_BYTES as u64
    {
        return Err(err(
            "ipc_ownership",
            "owned bounded mode0600 regular file required",
        ));
    }
    Ok(file)
}

fn read_ipc(root: &File, name: &str) -> Result<Vec<u8>, SpikeError> {
    let mut bytes = Vec::new();
    ipc_file(root, name, false)?
        .take(IPC_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| err("ipc_read", e.to_string()))?;
    if bytes.len() > IPC_BYTES {
        return Err(err("ipc_bytes", "8 MiB"));
    }
    Ok(bytes)
}

fn proc_value(pid: u32, key: &str) -> Option<u64> {
    let mut text = String::new();
    File::open(format!("/proc/{pid}/status"))
        .ok()?
        .take(64 << 10)
        .read_to_string(&mut text)
        .ok()?;
    text.lines().find_map(|line| {
        line.strip_prefix(key)?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    })
}

fn limits() -> Result<(), SpikeError> {
    for (resource, value) in [
        (Resource::As, ADDRESS_BYTES),
        (Resource::Cpu, PROGRAM_SECONDS),
        (Resource::Fsize, IPC_BYTES as u64),
        (Resource::Core, 0),
        (Resource::Nofile, 64),
    ] {
        rustix::process::setrlimit(
            resource,
            Rlimit {
                current: Some(value),
                maximum: Some(value),
            },
        )
        .map_err(|e| err("setrlimit", format!("{resource:?}: {e}")))?;
    }
    rustix::thread::set_no_new_privs(true).map_err(|e| err("no_new_privs", e.to_string()))
}

pub fn child_main(directory: &Path) -> Result<(), SpikeError> {
    // Runs before deserializing or preprocessing any authored request.
    limits()?;
    let root = ipc_root(directory)?;
    let bytes = read_ipc(&root, "request.json")?;
    let request: CompileRequest =
        serde_json::from_slice(&bytes).map_err(|e| err("request_json", e.to_string()))?;
    let (pipeline, result) = match crate::frontend::prepare(&request.source) {
        Ok(input) => {
            let result = crate::compiler::compile(&input, request.route);
            (Some(input), result)
        }
        Err(e) => (None, Err(e)),
    };
    let response = CompileResponse {
        pipeline,
        result,
        peak_rss_kib: proc_value(std::process::id(), "VmHWM:"),
    };
    let bytes = serde_json::to_vec(&response).map_err(|e| err("response_json", e.to_string()))?;
    if bytes.len() > IPC_BYTES {
        return Err(err("response_bytes", "8 MiB"));
    }
    let mut file = ipc_file(&root, "response.json", true)?;
    file.set_len(0)
        .map_err(|e| err("response_truncate", e.to_string()))?;
    file.write_all(&bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| err("response_write", e.to_string()))
}

struct OwnedChild {
    child: Child,
    pid: Pid,
    retired: bool,
}
impl OwnedChild {
    fn retire(&mut self) -> (Option<ExitStatus>, bool, Option<SpikeError>) {
        // The leader is deliberately not reaped by try_wait/poll. Its PID pins
        // the process group identity until the group has been signalled.
        let (group, mut error) = match rustix::process::kill_process_group(self.pid, Signal::KILL) {
            Ok(()) => (true, None),
            Err(rustix::io::Errno::SRCH) => (false, None),
            Err(e) => (false, Some(err("group_signal", e.to_string()))),
        };
        if error.is_some() {
            let _ = self.child.kill();
        }
        let deadline = Instant::now() + Duration::from_millis(RETIRE_MILLIS);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.retired = true;
                    return (Some(status), group, error);
                }
                Err(e) => return (None, group, Some(err("child_reap", e.to_string()))),
                Ok(None) => (),
            }
            if Instant::now() >= deadline {
                if error.is_none() {
                    error = Some(err(
                        "retirement_uncertain",
                        "direct worker not reaped within 500ms after signal; outer runner cleanup is separate",
                    ));
                }
                return (None, group, error);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
impl Drop for OwnedChild {
    fn drop(&mut self) {
        if !self.retired {
            let _ = rustix::process::kill_process_group(self.pid, Signal::KILL);
            let _ = self.child.kill();
            // Drop never blocks: a pending worker remains an explicit cleanup
            // failure for the outer process runner, never a successful retirement.
            let _ = self.child.try_wait();
        }
    }
}

pub fn run_one(
    executable: &Path,
    request: &CompileRequest,
    artifacts: &Path,
    deadline: Instant,
    cancel: &Cancellation,
) -> Result<WorkerRecord, SpikeError> {
    if cancel.is_cancelled() {
        return Err(err("cancelled", "before worker"));
    }
    if Instant::now() >= deadline {
        return Err(err("job_deadline", "before worker"));
    }
    let directory = private_directory(artifacts)?;
    let request = serde_json::to_vec(request).map_err(|e| err("request_json", e.to_string()))?;
    write_private(&directory.join("request.json"), &request)?;
    write_private(&directory.join("response.json"), &[])?;
    let child = Command::new(executable)
        .arg("--worker")
        .arg(&directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| err("spawn", e.to_string()))?;
    let pid = Pid::from_raw(
        child
            .id()
            .try_into()
            .map_err(|_| err("child_pid", "outside pid_t"))?,
    )
    .ok_or_else(|| err("child_pid", "zero"))?;
    let mut owned = OwnedChild {
        child,
        pid,
        retired: false,
    };
    let start = Instant::now();
    let end = deadline.min(start + Duration::from_secs(PROGRAM_SECONDS));
    let mut peak = 0;
    let mut state = "exited";
    let mut monitor_error = None;
    loop {
        if let Some(rss) = proc_value(owned.child.id(), "VmRSS:") {
            peak = peak.max(rss);
            if rss > ADDRESS_BYTES / 1024 {
                state = "sampled_rss_limit";
                break;
            }
        }
        if cancel.is_cancelled() {
            state = "cancelled";
            break;
        }
        if Instant::now() >= end {
            state = if end == deadline {
                "job_deadline"
            } else {
                "program_timeout"
            };
            break;
        }
        let status = match rustix::process::waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        ) {
            Ok(status) => status,
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => {
                monitor_error = Some(err("waitid", e.to_string()));
                break;
            }
        };
        if status.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let (exit, group, retirement_error) = owned.retire();
    let mut record = WorkerRecord {
        ipc_directory: directory.clone(),
        status: state.into(),
        elapsed_millis: start.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
        address_limit_bytes: ADDRESS_BYTES,
        sampled_peak_rss_kib: peak,
        rss_note: concat!(
            "RLIMIT_AS is not an RSS quota; 5ms RSS samples can miss peaks. ",
            "Child VmHWM is available only on normal response."
        ).into(),
        direct_child_reaped: exit.is_some(),
        group_signal_sent: group,
        retirement_scope: concat!(
            "Only direct worker reap is proven. Group signal does not prove grandchild reap; ",
            "trusted compiler is not intended to spawn subprocesses. Outer work_run cleanup is separate."
        ).into(),
        exit_code: exit.as_ref().and_then(ExitStatus::code),
        request_sha256: crate::input::digest(&request),
        response_sha256: None,
        response: None,
        error: retirement_error,
    };
    if record.error.is_some() {
        record.status = "cleanup_uncertain".into();
        if let (Some(cleanup), Some(monitor)) = (&mut record.error, monitor_error) {
            cleanup
                .detail
                .push_str(&format!("; original monitor error: {monitor}"));
        }
        return Ok(record);
    }
    let Some(exit) = exit else {
        record.status = "cleanup_uncertain".into();
        record.error = Some(err("retirement_uncertain", "missing direct child exit"));
        return Ok(record);
    };
    if let Some(error) = monitor_error {
        record.status = "worker_monitor_failure".into();
        record.error = Some(error);
        return Ok(record);
    }
    if state != "exited" {
        record.error = Some(err(state, "worker retired"));
        return Ok(record);
    }
    if !exit.success() {
        record.status = "worker_failure".into();
        record.error = Some(err("worker_exit", format!("{exit}")));
        return Ok(record);
    }
    let root = ipc_root(&directory)?;
    let response = read_ipc(&root, "response.json")?;
    record.response_sha256 = Some(crate::input::digest(&response));
    let response: CompileResponse =
        serde_json::from_slice(&response).map_err(|e| err("response_json", e.to_string()))?;
    record.status = if response.result.is_ok() {
        "compile_pass"
    } else {
        "compile_failure"
    }
    .into();
    record.response = Some(response);
    Ok(record)
}
