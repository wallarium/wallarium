//! Automatic startup recovery for supported service-contained workers.
//! The durable epoch binds recovery to verified service ownership.
use super::*;
use crate::service_supervisor::{Lifetime, process_start};
use rustix::fs::{Mode, OFlags};
use std::os::unix::fs::MetadataExt;
use wlr_host_env::TrustedExecutable;

/// Restart policies a service may carry (decision `manager/release-unit-restart-policy`). `no` is the old unit;
/// `on-failure` brings the service back after a crash or a foreign stop
/// signal, while the clean paths (`quiesce`, a stop from systemd) exit 0 and
/// stay down. `always` and the other policies would also restart those clean
/// exits or restart on cases the manager does not report as failures.
fn supported_restart(policy: &str) -> bool {
    matches!(policy, "no" | "on-failure")
}

#[path = "manager_service_epoch.rs"]
mod epoch;
#[cfg(all(test, target_os = "linux"))]
pub(super) use epoch::synthetic_bootstrap;
pub(crate) use epoch::{Admission, StartupApply, saved_intent_decision};
pub(super) use epoch::{Epoch, bootstrap};

fn lifetime(value: &Value) -> Result<Lifetime> {
    let pid = u32::try_from(value["pid"].as_u64().context("missing PID")?)?;
    let starttime = value["starttime"].as_u64().context("missing starttime")?;
    ensure!(pid > 1 && starttime > 0, "invalid process lifetime");
    Ok(Lifetime { pid, starttime })
}

fn read_checked(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let file = File::from(rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let metadata = file.metadata()?;
    let uid = rustix::process::geteuid().as_raw();
    ensure!(
        metadata.is_file()
            && metadata.nlink() == 1
            && (metadata.uid() == uid || metadata.uid() == 0),
        "unsafe service file owner/type"
    );
    ensure!(
        metadata.mode() & 0o022 == 0,
        "unsafe service file permissions"
    );
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "service file exceeds bound");
    Ok(bytes)
}
