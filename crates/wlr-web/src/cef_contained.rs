//! Managed browser containment beneath the current delegated service, and the
//! membership check of a transient systemd scope. The cgroup mechanics live in
//! `wlr_process::cgroup`; this keeps the browser's scope-name policy, its
//! limits, their rewrite and usage reads, and the stop deadline.
use crate::{
    WebError,
    cef_caps::LEAVING_LIMIT,
    cef_scope_limits::{ScopeLimits, Usage, ViewCount},
    cef_wear::Level,
    sandbox::ScopeProfile,
};
use std::{fs::File, io::Read, process::Command, time::Instant};
use wlr_process::cgroup::{CgroupError, Group, GroupLimits, ServiceDelegation};

fn unavailable(error: CgroupError) -> WebError {
    match error {
        CgroupError::Io(error) => WebError::Io(error),
        other => WebError::IsolationUnavailable(format!("contained Web scope: {other}")),
    }
}

/// One exclusive browser group; a verified empty group is removed on drop.
#[derive(Debug)]
pub(crate) struct Scope {
    group: Group,
    events: (File, File),
}
impl Scope {
    pub(crate) fn create(
        name: &str,
        scope_profile: ScopeProfile,
        parent: Option<&str>,
    ) -> Result<Self, WebError> {
        if !name
            .strip_prefix("wlr-web-")
            .and_then(|s| s.strip_suffix(".scope"))
            .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(WebError::IsolationUnavailable(
                "invalid exclusive browser scope name".into(),
            ));
        }
        let delegation = ServiceDelegation::probe().map_err(unavailable)?;
        let limits = Self::limits(scope_profile);
        let mut group = match parent {
            Some(parent) => Group::open_delegated(&delegation, parent)
                .and_then(|parent| parent.create_child(name, &limits)),
            None => Group::create(&delegation, name, &limits),
        }
        .map_err(unavailable)?;
        let events = open_events(&group).inspect_err(|_| {
            let _ = group.remove_empty();
        })?;
        Ok(Self { group, events })
    }
    /// The limits a contained browser group is created with: those of one view.
    fn limits(scope_profile: ScopeProfile) -> GroupLimits {
        let limits = scope_profile.limits(ViewCount::ONE);
        GroupLimits {
            memory_max: Some(limits.memory_max),
            swap_max: Some(0),
            pids_max: Some(limits.pids_max),
            oom_group: true,
        }
    }
    /// Rewrites `memory.max` and `pids.max` of the group; swap and OOM policy stay.
    pub(crate) fn apply(&self, limits: ScopeLimits) -> Result<(), WebError> {
        self.group
            .update_limits(&GroupLimits {
                memory_max: Some(limits.memory_max),
                pids_max: Some(limits.pids_max),
                ..GroupLimits::default()
            })
            .map_err(unavailable)
    }
    /// The group's current memory and task counts.
    pub(crate) fn usage(&self) -> Result<Usage, WebError> {
        usage(&self.group)
    }
    pub(crate) fn command(&self, command: &mut Command) -> Result<(), WebError> {
        self.group.admit_on_exec(command).map_err(unavailable)
    }
    /// Confirms the supervisor's membership in this exact group.
    pub(crate) fn verify(&self, pid: u32) -> Result<(), WebError> {
        self.group.confirm_member(pid).map_err(unavailable)
    }
    /// What the group holds of `memory_max` and of its processes' open file limits.
    pub(crate) fn level(&self, memory_max: u64) -> Result<Level, WebError> {
        level(&self.group, memory_max)
    }
    pub(crate) fn events(&self) -> (&File, &File) {
        (&self.events.0, &self.events.1)
    }
    pub(crate) fn stop(&mut self) -> Result<(), WebError> {
        end(&self.group)?;
        self.group.remove_empty().map_err(unavailable)
    }
}
/// Kills every process of `group` and waits until the kernel tells that none is left.
///
/// # Errors
/// `IsolationUnavailable` when a process cannot be ended, as in a driver that hangs.
fn end(group: &Group) -> Result<(), WebError> {
    let killed = group.kill();
    // A group that its owner removed meanwhile takes no kill and needs none.
    let limit = killed
        .as_ref()
        .map_or(Instant::now(), |()| Instant::now() + LEAVING_LIMIT);
    if group.wait_empty(limit).map_err(unavailable)? {
        return Ok(());
    }
    killed.map_err(unavailable)?;
    Err(WebError::IsolationUnavailable(
        "a killed browser did not end".into(),
    ))
}
/// Kills the transient systemd scope `unit` whose direct member is the supervisor
/// `pid`; the user manager then removes it. A supervisor not in its scope yet, or not any
/// more, has no browser there.
pub(crate) fn end_systemd_scope(pid: u32, unit: &str) -> Result<(), WebError> {
    systemd_group(pid, unit).map_or(Ok(()), |group| end(&group))
}
/// Confirms that the supervisor `pid` is a direct member of the transient
/// systemd scope `unit` (exact name, not a suffix) and opens its resource
/// event counters.
pub(crate) fn verify_systemd_scope(pid: u32, unit: &str) -> Result<(File, File), WebError> {
    open_events(&systemd_group(pid, unit)?)
}

/// The current memory and task counts of the transient systemd scope `unit`
/// whose direct member is the supervisor `pid`.
pub(crate) fn systemd_scope_usage(pid: u32, unit: &str) -> Result<Usage, WebError> {
    usage(&systemd_group(pid, unit)?)
}

/// [`Scope::level`] of the transient systemd scope `unit`.
pub(crate) fn systemd_scope_level(
    pid: u32,
    unit: &str,
    memory_max: u64,
) -> Result<Level, WebError> {
    level(&systemd_group(pid, unit)?, memory_max)
}

/// The transient systemd scope `unit` whose direct member is the supervisor `pid`.
fn systemd_group(pid: u32, unit: &str) -> Result<Group, WebError> {
    Group::of_member(pid, unit).map_err(|error| match error {
        CgroupError::Membership => WebError::Limit("supervisor cgroup identity mismatch"),
        other => unavailable(other),
    })
}

fn usage(group: &Group) -> Result<Usage, WebError> {
    Ok(Usage {
        memory_current: counter(group, "memory.current")?,
        pids_current: counter(group, "pids.current")?,
    })
}

fn level(group: &Group, memory_max: u64) -> Result<Level, WebError> {
    let read = |name: &str| -> Result<String, WebError> {
        let mut text = String::new();
        group
            .open_read(name)
            .map_err(unavailable)?
            .take(64 * 1024)
            .read_to_string(&mut text)?;
        Ok(text)
    };
    let held = held_memory(&read("memory.stat")?).ok_or_else(|| {
        WebError::IsolationUnavailable("malformed browser scope memory.stat".into())
    })?;
    let files = read("cgroup.procs")?
        .lines()
        .filter_map(|pid| open_files(pid.parse().ok()?))
        .max();
    Ok(Level {
        memory: thousandths(held, memory_max),
        files: files.unwrap_or(0),
    })
}

/// Bytes the kernel cannot drop: anonymous and shared memory, without the file cache
/// `memory.current` also counts.
fn held_memory(stat: &str) -> Option<u64> {
    let field = |name: &str| {
        stat.lines()
            .filter_map(|line| line.split_once(' '))
            .find(|(key, _)| *key == name)
            .and_then(|(_, value)| value.parse::<u64>().ok())
    };
    Some(field("anon")?.saturating_add(field("shmem")?))
}

/// Open files of process `pid` in thousandths of its soft limit; `None` when it ended
/// meanwhile or has no limit.
fn open_files(pid: u32) -> Option<u32> {
    let limits = std::fs::read_to_string(format!("/proc/{pid}/limits")).ok()?;
    let limit = limits
        .lines()
        .find_map(|line| line.strip_prefix("Max open files"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    let open = std::fs::read_dir(format!("/proc/{pid}/fd")).ok()?.count();
    Some(thousandths(open as u64, limit))
}

fn thousandths(part: u64, whole: u64) -> u32 {
    let share = u128::from(part) * 1000 / u128::from(whole.max(1));
    u32::try_from(share).unwrap_or(u32::MAX).min(1000)
}

/// One decimal counter interface file of `group`.
fn counter<T: std::str::FromStr>(group: &Group, name: &str) -> Result<T, WebError> {
    let mut text = String::new();
    group
        .open_read(name)
        .map_err(unavailable)?
        .take(32)
        .read_to_string(&mut text)?;
    text.trim_end()
        .parse()
        .map_err(|_| WebError::IsolationUnavailable(format!("malformed browser scope {name}")))
}

fn open_events(group: &Group) -> Result<(File, File), WebError> {
    Ok((
        group.open_read("memory.events").map_err(unavailable)?,
        group.open_read("pids.events").map_err(unavailable)?,
    ))
}

#[cfg(any(test, feature = "test-support"))]
impl Scope {
    /// A scope over the plain directory `name` under `parent`, standing in for
    /// a contained group with the interface files a test wrote into it, and
    /// the given resource event counters.
    pub(crate) fn fixture(parent: File, name: &str, events: (File, File)) -> Self {
        Self {
            group: Group::fixture(parent, name).expect("fixture browser group"),
            events,
        }
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        // Setup/spawn failures can only release a verified empty directory.
        // Populated owners remain visible in the delegated service census.
        let _ = self.group.remove_empty();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contained_scope_limits_follow_composition() {
        for (profile, memory_max) in [
            (ScopeProfile::SoftwareComposited, 1_073_741_824),
            (ScopeProfile::GpuComposited, 1_879_048_192),
        ] {
            assert_eq!(
                Scope::limits(profile),
                GroupLimits {
                    memory_max: Some(memory_max),
                    swap_max: Some(0),
                    pids_max: Some(192),
                    oom_group: true,
                }
            );
            assert_eq!(
                profile.limits(ViewCount::ONE).memory_max,
                memory_max,
                "a contained group starts with the limits of one view"
            );
        }
    }

    /// An optional generation parent leaves the browser leaf-name check in place.
    #[test]
    fn contained_scope_rejects_external_or_unbounded_names_before_kernel_access() {
        for parent in [None, Some("web-1-0011223344556677")] {
            for name in [
                "",
                "other.scope",
                "wlr-web-abc.scope",
                "../wlr-web-0123456789abcdef0123456789abcdef.scope",
                "wlr-web-0123456789abcdef0123456789abcdeg.scope",
            ] {
                assert!(
                    matches!(Scope::create(name, ScopeProfile::SoftwareComposited, parent), Err(WebError::IsolationUnavailable(ref m)) if m == "invalid exclusive browser scope name"),
                    "{name}"
                );
            }
        }
    }
}

#[cfg(test)]
#[path = "cef_contained_live_tests.rs"]
mod live_tests;
