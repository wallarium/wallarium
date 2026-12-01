//! Limits a worker applies to itself before it reads untrusted input, or that
//! its launcher applies to it between fork and exec ([`apply_before_exec`]).
//!
//! A worker's own budget never raises what it inherited: a stricter soft or hard
//! limit from the launcher (or the user's shell) wins, and both soft and hard are
//! set to the result, so the worker cannot raise it back.

use std::io;
use std::os::unix::process::CommandExt as _;
use std::process::Command;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod cpu_signal;
#[cfg(all(target_os = "linux", feature = "test-support"))]
pub use cpu_signal::inherit_ignored_cpu_signal_for_test;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use cpu_signal::restore_cpu_signal;

/// A per-process resource budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Resource {
    /// Address space in bytes (`RLIMIT_AS`); limits mappings, not RSS.
    ///
    /// Not offered on Apple systems. XNU enforces `RLIMIT_AS` only since
    /// macOS 13 (`xnu-8792`), only in `vm_map_enter`, and refuses a limit below
    /// the current map size (`vm_map_set_size_limit`, `osfmk/vm/vm_map.c` in
    /// `xnu-12377.121.6`), which at start already counts the dyld shared
    /// region, several GiB on Apple Silicon **[not verified on a Mac]**. A
    /// fixed budget would fail every worker start, and a budget relative to
    /// the start size is unmeasured, so there is no address-space limit there:
    /// memory is bounded by the workers' own budgets.
    #[cfg(not(any(target_os = "openbsd", target_vendor = "apple")))]
    AddressSpace,
    /// CPU time in seconds (`RLIMIT_CPU`).
    CpuSeconds,
    /// Largest file the process may write, in bytes (`RLIMIT_FSIZE`).
    FileSize,
    /// Core dump size in bytes (`RLIMIT_CORE`); zero disables core dumps.
    CoreSize,
    /// Number of open descriptors (`RLIMIT_NOFILE`).
    OpenFiles,
}

impl Resource {
    /// Stable short name for diagnostics.
    pub fn label(self) -> &'static str {
        match self {
            #[cfg(not(any(target_os = "openbsd", target_vendor = "apple")))]
            Self::AddressSpace => "address_space",
            Self::CpuSeconds => "cpu",
            Self::FileSize => "file_size",
            Self::CoreSize => "core",
            Self::OpenFiles => "open_files",
        }
    }
}

/// An inherited limit pair; `None` is infinity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inherited {
    /// Soft (current) limit.
    pub soft: Option<u64>,
    /// Hard (maximum) limit.
    pub hard: Option<u64>,
}

/// The budget to set for both soft and hard: the smallest of the worker's own
/// cap and the inherited soft and hard limits. `None` is infinity; `Some(0)` is a
/// real zero budget, never "unspecified".
pub fn cap_inherited(own_cap: u64, inherited: Inherited) -> u64 {
    own_cap
        .min(inherited.soft.unwrap_or(own_cap))
        .min(inherited.hard.unwrap_or(own_cap))
}

/// Failure to apply a self limit.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LimitError {
    /// The kernel refused the computed limit.
    #[error("{}: inherited {inherited:?}, requested {requested}: {source}", resource.label())]
    Set {
        /// The resource being limited.
        resource: Resource,
        /// What the process inherited.
        inherited: Inherited,
        /// The soft and hard value that was requested.
        requested: u64,
        /// The kernel error.
        source: io::Error,
    },
    /// `PR_SET_NO_NEW_PRIVS` failed.
    #[cfg(target_os = "linux")]
    #[error("no_new_privs: {0}")]
    NoNewPrivs(io::Error),
}

/// Applies each `(resource, own_cap)` to the calling process, capped by what it
/// inherited ([`cap_inherited`]). Stops at the first failure.
///
/// # Errors
/// [`LimitError::Set`] when the kernel refuses a limit.
pub fn apply_self_limits(limits: &[(Resource, u64)]) -> Result<(), LimitError> {
    for &(resource, own_cap) in limits {
        apply(resource, own_cap)?;
    }
    Ok(())
}

/// A worker kind's containment: the budgets its launcher applies between fork
/// and exec ([`apply_before_exec`], through the supervisor) and the child again
/// before it reads untrusted input ([`Profile::apply`]; never raises what the
/// launcher set). Each worker kind (shader compiler, script live, script
/// snapshot) owns one constant profile next to its entry point; this crate
/// owns only the type and its application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Profile {
    /// `(resource, own cap)` pairs, applied in order, each capped by what the
    /// process inherited ([`cap_inherited`]).
    pub limits: &'static [(Resource, u64)],
    /// Also set `no_new_privs` after the limits. Linux only: other systems
    /// have no such bit, so a profile cannot ask for it there.
    #[cfg(target_os = "linux")]
    pub no_new_privs: bool,
}

impl Profile {
    /// Applies the profile to the calling process.
    ///
    /// # Errors
    /// The first refused limit ([`LimitError::Set`]), or on Linux
    /// [`LimitError::NoNewPrivs`].
    pub fn apply(&self) -> Result<(), LimitError> {
        apply_self_limits(self.limits)?;
        #[cfg(target_os = "linux")]
        if self.no_new_privs {
            no_new_privs()?;
        }
        Ok(())
    }
}

/// Sets `no_new_privs` on the calling thread (inherited by its children and
/// across exec): no setuid/setgid/file-capability gain from here on.
///
/// # Errors
/// [`LimitError::NoNewPrivs`] when the kernel refuses.
#[cfg(target_os = "linux")]
pub fn no_new_privs() -> Result<(), LimitError> {
    rustix::thread::set_no_new_privs(true).map_err(|errno| LimitError::NoNewPrivs(errno.into()))
}

/// Applies `profile` ([`Profile::apply`] semantics: limits, then on Linux
/// `no_new_privs` if the profile asks) to the child of `command` between fork
/// and exec. The executed program never runs one instruction without them,
/// whatever it does or fails to do itself; a refused limit fails the spawn.
/// Only [`crate::supervisor::Supervised::spawn`] calls this, for every worker.
#[allow(
    unsafe_code,
    reason = "the child must be confined before exec, not by its own (untrusted) code"
)]
pub(crate) fn apply_before_exec(command: &mut Command, profile: &'static Profile) {
    // SAFETY: std runs the closure in the forked child immediately before exec.
    // It reads only the `'static` profile and calls getrlimit/setrlimit and
    // prctl(PR_SET_NO_NEW_PRIVS) through rustix — raw async-signal-safe syscalls.
    // Errors become `io::Error` from a raw errno (`into_raw_io`), so no
    // allocation, lock, formatting or user callback runs after fork.
    unsafe {
        command.pre_exec(move || {
            for &(resource, own_cap) in profile.limits {
                apply(resource, own_cap).map_err(LimitError::into_raw_io)?;
            }
            #[cfg(target_os = "linux")]
            if profile.no_new_privs {
                no_new_privs().map_err(LimitError::into_raw_io)?;
            }
            Ok(())
        });
    }
}

impl LimitError {
    /// The kernel error alone: moving it out allocates nothing (after fork).
    fn into_raw_io(self) -> io::Error {
        match self {
            Self::Set { source, .. } => source,
            #[cfg(target_os = "linux")]
            Self::NoNewPrivs(source) => source,
        }
    }
}

use rustix::process::{Resource as Raw, Rlimit};

fn raw(resource: Resource) -> Raw {
    match resource {
        #[cfg(not(any(target_os = "openbsd", target_vendor = "apple")))]
        Resource::AddressSpace => Raw::As,
        Resource::CpuSeconds => Raw::Cpu,
        Resource::FileSize => Raw::Fsize,
        Resource::CoreSize => Raw::Core,
        Resource::OpenFiles => Raw::Nofile,
    }
}

fn apply(resource: Resource, own_cap: u64) -> Result<(), LimitError> {
    let raw = raw(resource);
    let current = rustix::process::getrlimit(raw);
    let inherited = Inherited {
        soft: current.current,
        hard: current.maximum,
    };
    let requested = cap_inherited(own_cap, inherited);
    rustix::process::setrlimit(
        raw,
        Rlimit {
            current: Some(requested),
            maximum: Some(requested),
        },
    )
    .map_err(|errno| LimitError::Set {
        resource,
        inherited,
        requested,
        source: errno.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inherited_caps_keep_zero_infinity_and_the_stricter_soft_or_hard() {
        for (own, soft, hard, expected) in [
            (8, None, None, 8),
            (8, Some(0), None, 0),
            (8, None, Some(0), 0),
            (8, Some(2), Some(4), 2),
            (8, None, Some(3), 3),
            (8, Some(3), None, 3),
            (8, Some(12), Some(16), 8),
            (0, None, None, 0),
            (0, Some(1 << 30), None, 0),
        ] {
            assert_eq!(
                cap_inherited(own, Inherited { soft, hard }),
                expected,
                "own {own}, soft {soft:?}, hard {hard:?}"
            );
        }
    }

    #[test]
    fn errors_name_the_resource_and_both_budgets() {
        let error = LimitError::Set {
            resource: Resource::FileSize,
            inherited: Inherited {
                soft: Some(1),
                hard: None,
            },
            requested: 1,
            source: io::Error::from_raw_os_error(1),
        };
        let text = error.to_string();
        assert!(text.starts_with("file_size: inherited"), "{text}");
        assert!(text.contains("requested 1"), "{text}");
    }

    /// Set in the re-executed child; the parent test process keeps its limits.
    const CHILD: &str = "WLR_PROCESS_LIMITS_CHILD";

    #[test]
    fn self_limits_apply_in_a_child_and_never_raise_an_inherited_budget() {
        if std::env::var_os(CHILD).is_some() {
            use rustix::process::{getrlimit, setrlimit};
            // A stricter inherited soft limit must survive a larger own cap.
            let before = getrlimit(Raw::Fsize);
            setrlimit(
                Raw::Fsize,
                Rlimit {
                    current: Some(1 << 20),
                    maximum: before.maximum,
                },
            )
            .expect("lower own soft FSIZE in the child");
            Profile {
                limits: &[(Resource::FileSize, 64 << 20), (Resource::CoreSize, 0)],
                #[cfg(target_os = "linux")]
                no_new_privs: true,
            }
            .apply()
            .expect("apply self-limit profile");
            for (raw, expected) in [(Raw::Fsize, 1 << 20), (Raw::Core, 0)] {
                let limit = getrlimit(raw);
                assert_eq!(limit.current, Some(expected), "{raw:?} soft");
                assert_eq!(limit.maximum, Some(expected), "{raw:?} hard");
            }
            #[cfg(target_os = "linux")]
            {
                assert!(rustix::thread::no_new_privs().expect("read no_new_privs"));
            }
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "limits::tests::self_limits_apply_in_a_child_and_never_raise_an_inherited_budget",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .output()
            .expect("spawn child test");
        let stdout = String::from_utf8_lossy(&output.stdout);
        // A filter that matched nothing would also exit 0.
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "child {}: {stdout}{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
