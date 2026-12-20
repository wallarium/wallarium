//! The manager's only door to cgroup2: `wlr_process::cgroup` on Linux
//! (decision `platform/os-logic-behind-adapters`). Elsewhere every entry
//! refuses and the held types are uninhabited, so nothing past an entry runs
//! (decision `platform/wlr-app-non-linux-seams`).

#[cfg(target_os = "linux")]
pub(super) use wlr_process::cgroup::{Group, GroupLimits, ServiceDelegation, own_path};

#[cfg(not(target_os = "linux"))]
pub(super) use unsupported::{Group, GroupLimits, ServiceDelegation, own_path, remove_if_empty};

/// Removes `group` and its empty descendants. `Ok(false)` when the kernel
/// refuses because the subtree is populated: a member joined after the last
/// read, so the caller retries later instead of recording a failure.
#[cfg(target_os = "linux")]
pub(super) fn remove_if_empty(group: &mut Group) -> anyhow::Result<bool> {
    use wlr_process::cgroup::CgroupError;
    match group.remove_empty() {
        Ok(()) => Ok(true),
        Err(CgroupError::Populated) => Ok(false),
        Err(CgroupError::Io(error))
            if matches!(
                error.raw_os_error(),
                Some(code) if code == rustix::io::Errno::BUSY.raw_os_error()
                    || code == rustix::io::Errno::NOTEMPTY.raw_os_error()
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(target_os = "linux"))]
mod unsupported {
    use anyhow::{Result, bail};
    use std::path::PathBuf;

    const UNSUPPORTED: &str = "delegated cgroup2 is Linux-only";

    pub(crate) enum ServiceDelegation {}
    impl ServiceDelegation {
        pub(crate) fn probe() -> Result<Self> {
            bail!(UNSUPPORTED)
        }
    }

    #[derive(Default)]
    pub(crate) struct GroupLimits;

    pub(crate) enum Group {}
    impl Group {
        pub(crate) fn create(
            delegation: &ServiceDelegation,
            _name: &str,
            _limits: &GroupLimits,
        ) -> Result<Self> {
            match *delegation {}
        }
        pub(crate) fn open(_path: &str) -> Result<Self> {
            bail!(UNSUPPORTED)
        }
        pub(crate) fn name(&self) -> &str {
            match *self {}
        }
        pub(crate) fn identity(&self) -> (u64, u64) {
            match *self {}
        }
        pub(crate) fn parent_identity(&self) -> Result<(u64, u64)> {
            match *self {}
        }
        pub(crate) fn admit_on_exec(&self, _command: &mut std::process::Command) -> Result<()> {
            match *self {}
        }
        pub(crate) fn confirm_member(&self, _pid: u32) -> Result<()> {
            match *self {}
        }
        pub(crate) fn processes(&self, _groups: usize, _processes: usize) -> Result<Vec<u32>> {
            match *self {}
        }
        pub(crate) fn populated(&self) -> Result<bool> {
            match *self {}
        }
        pub(crate) fn open_read(&self, _name: &str) -> Result<std::fs::File> {
            match *self {}
        }
        pub(crate) fn kill(&self) -> Result<()> {
            match *self {}
        }
        pub(crate) fn remove_empty(&mut self) -> Result<()> {
            match *self {}
        }
        pub(crate) fn removed(&self) -> bool {
            match *self {}
        }
    }

    pub(crate) fn remove_if_empty(group: &mut Group) -> Result<bool> {
        match *group {}
    }

    pub(crate) fn own_path() -> Result<PathBuf> {
        bail!(UNSUPPORTED)
    }
}
