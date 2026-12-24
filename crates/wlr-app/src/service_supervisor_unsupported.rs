//! Service supervisor adapter off Linux: the API of `service_supervisor.rs`
//! with no service manager behind it (decision `platform/service-supervisor-adapter`).
//!
//! Every observation refuses, so the service epoch is `unsupported-service`
//! and Shared ExecStop attestation is unavailable (fail closed); the manager
//! itself already refuses to serve here (decision `platform/wlr-app-non-linux-seams`).
//! Keep the signatures in step with `service_supervisor.rs`.
use anyhow::{Result, bail};
use std::{
    collections::BTreeMap,
    fs,
    time::{Duration, Instant},
};

/// Shared window for both unit queries in one attestation, as budgeted on Linux.
pub(crate) const UNIT_QUERY_WAIT: Duration = Duration::from_secs(3);

const UNSUPPORTED: &str = "the user service supervisor is Linux-only (systemd)";

/// A process by PID and kernel start time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Lifetime {
    pub(crate) pid: u32,
    pub(crate) starttime: u64,
}

pub(crate) fn process(pid: u32) -> Result<Option<(u32, u64)>> {
    let _ = pid;
    bail!(UNSUPPORTED)
}

pub(crate) fn invocation_id() -> Result<String> {
    bail!(UNSUPPORTED)
}

/// No `$MANAGERPID` outside systemd: the parent process.
pub(crate) fn supervisor_pid() -> Option<u32> {
    rustix::process::getppid().map(|pid| pid.as_raw_nonzero().get().unsigned_abs())
}

/// Nothing to look through: no process of an earlier manager is known here.
pub(crate) fn own_command_lines() -> Result<Vec<(u32, Vec<u8>)>> {
    Ok(Vec::new())
}

pub(crate) fn split_command_line(raw: &[u8]) -> Vec<&[u8]> {
    raw.split(|byte| *byte == 0).collect()
}

/// No `/proc` off Linux.
pub(crate) fn thread_activity(pid: u32) -> String {
    let _ = pid;
    "unknown".to_owned()
}

/// No `/proc` off Linux: the name is unknown, not "exited".
pub(crate) fn process_name(pid: u32) -> String {
    let _ = pid;
    "unknown".to_owned()
}

pub(crate) fn unit_properties(unit: &str, deadline: Instant) -> Result<BTreeMap<String, String>> {
    let _ = (unit, deadline);
    bail!(UNSUPPORTED)
}

/// No user service cgroup exists here.
pub(crate) fn in_own_user_service(path: &str) -> bool {
    let _ = path;
    false
}

/// Never constructed here: `pin` refuses.
///
/// The private `Infallible` field hides that the type is uninhabited from other
/// modules, so shared callers avoid `unreachable_code` warnings off Linux.
pub(crate) struct PinnedProcess(std::convert::Infallible);
impl PinnedProcess {
    pub(crate) fn pin(pid: rustix::process::Pid) -> Result<Option<Self>> {
        let _ = pid;
        bail!(UNSUPPORTED)
    }
    pub(crate) fn lifetime(&self) -> Lifetime {
        match self.0 {}
    }
    pub(crate) fn kill(&self) -> Result<()> {
        match self.0 {}
    }
    pub(crate) fn exit_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        match self.0 {}
    }
    pub(crate) fn executable(&self) -> Result<fs::Metadata> {
        match self.0 {}
    }
    pub(crate) fn command_line(&self) -> Result<Vec<Vec<u8>>> {
        match self.0 {}
    }
    pub(crate) fn unchanged(&self) -> Result<bool> {
        match self.0 {}
    }
}

pub(crate) fn attest_user_systemd_parent(host: &Lifetime, manager: &Lifetime) -> Result<()> {
    let _ = (host.pid, host.starttime, manager.pid, manager.starttime);
    bail!(UNSUPPORTED)
}
