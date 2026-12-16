//! Managed browser containment beneath the current delegated service, and the
//! membership check of a transient systemd scope. The cgroup mechanics live in
//! `wlr_process::cgroup`; this keeps the browser's scope-name policy, its
//! limits, and the stop deadline.
use crate::{WebError, sandbox::ScopeProfile};
use std::{
    fs::File,
    process::Command,
    time::{Duration, Instant},
};
use wlr_process::cgroup::{CgroupError, Group, GroupLimits, ServiceDelegation};

const STOP_DEADLINE: Duration = Duration::from_secs(2);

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
    fn limits(scope_profile: ScopeProfile) -> GroupLimits {
        GroupLimits {
            memory_max: Some(scope_profile.memory_max()),
            swap_max: Some(0),
            pids_max: Some(crate::sandbox::PIDS_MAX),
            oom_group: true,
        }
    }
    pub(crate) fn command(&self, command: &mut Command) -> Result<(), WebError> {
        self.group.admit_on_exec(command).map_err(unavailable)
    }
    /// Confirms the supervisor's membership in this exact group.
    pub(crate) fn verify(&self, pid: u32) -> Result<(), WebError> {
        self.group.confirm_member(pid).map_err(unavailable)
    }
    pub(crate) fn events(&self) -> (&File, &File) {
        (&self.events.0, &self.events.1)
    }
    pub(crate) fn stop(&mut self) -> Result<(), WebError> {
        self.group.kill().map_err(unavailable)?;
        let deadline = Instant::now() + STOP_DEADLINE;
        while self.group.populated().map_err(unavailable)? {
            if Instant::now() >= deadline {
                return Err(WebError::IsolationUnavailable(
                    "contained browser scope extinction timed out".into(),
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.group.remove_empty().map_err(unavailable)
    }
}
/// Confirms that the supervisor `pid` is a direct member of the transient
/// systemd scope `unit` (exact name, not a suffix) and opens its resource
/// event counters.
pub(crate) fn verify_systemd_scope(pid: u32, unit: &str) -> Result<(File, File), WebError> {
    let group = Group::of_member(pid, unit).map_err(|error| match error {
        CgroupError::Membership => WebError::Limit("supervisor cgroup identity mismatch"),
        other => unavailable(other),
    })?;
    open_events(&group)
}

fn open_events(group: &Group) -> Result<(File, File), WebError> {
    Ok((
        group.open_read("memory.events").map_err(unavailable)?,
        group.open_read("pids.events").map_err(unavailable)?,
    ))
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
    fn contained_scope_limits_follow_the_frame_path() {
        assert_eq!(
            Scope::limits(ScopeProfile::SoftwareComposited).memory_max,
            Some(1_073_741_824)
        );
        assert_eq!(
            Scope::limits(ScopeProfile::GpuComposited).memory_max,
            Some(1_879_048_192)
        );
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
