//! Display processes that show nothing (decision
//! `manager/output-change-parked-processes`): the spare and parked
//! processes. Each holds its own scope and shows nothing, so they share one
//! way to see its exit and its memory, to ask whether memory admits keeping
//! one, to retire one (its root killed and reaped, then its scope removed)
//! and which content may live in one. Which of them to keep is the policy
//! of their owners.

use super::*;

/// A retired process: its root killed and awaited, then its scope removed.
struct Retiring {
    /// `None` once reaped.
    root: Option<PartialRoot>,
    scope: Scope,
}

impl Retiring {
    /// Reaps the root, then removes the empty scope. `true` once both are done.
    fn settle(&mut self) -> Result<bool> {
        if let Some(root) = &mut self.root {
            let exit = match root {
                PartialRoot::Pinned(root) => root.try_wait()?,
                PartialRoot::Unpinned(child) => child.try_wait()?,
            };
            if exit.is_none() {
                return Ok(false);
            }
            self.root = None;
        }
        cgroup::remove_if_empty(&mut self.scope.group)
    }
}

/// The retired processes of one owner, until each is reaped and its scope
/// removed.
pub(super) struct Retirements {
    /// Names the owner in the journal.
    label: &'static str,
    retiring: Vec<Retiring>,
}

impl Retirements {
    pub(super) fn new(label: &'static str) -> Self {
        Self {
            label,
            retiring: Vec::new(),
        }
    }

    /// Some retired process still holds its root or its scope.
    pub(super) fn pending(&self) -> bool {
        !self.retiring.is_empty()
    }

    /// The scopes of the retired processes not yet removed.
    pub(super) fn scopes(&self) -> impl Iterator<Item = &Scope> {
        self.retiring.iter().map(|retiring| &retiring.scope)
    }

    /// Kills `root` by its pidfd and the rest of `scope` by `cgroup.kill`
    /// (it holds no content and nothing to clean up), then awaits both.
    pub(super) fn kill(&mut self, mut root: PartialRoot, scope: Scope) {
        if let Err(error) = root.force_kill() {
            journal(&format!("{}: killing its root: {error:#}", self.label));
        }
        if let Err(error) = scope.kill() {
            journal(&format!("{}: killing its scope: {error:#}", self.label));
        }
        self.retiring.push(Retiring {
            root: Some(root),
            scope,
        });
    }

    /// Removes `scope`, which holds no root of its own, once it is empty.
    pub(super) fn scope_only(&mut self, scope: Scope) {
        self.retiring.push(Retiring { root: None, scope });
    }

    /// Settles what has ended. A retired process whose end cannot be
    /// observed is given up; `true` when one was.
    pub(super) fn settle(&mut self) -> bool {
        let label = self.label;
        let mut unobserved = false;
        self.retiring
            .retain_mut(|retiring| match retiring.settle() {
                Ok(done) => !done,
                Err(error) => {
                    journal(&format!("{label}: its end cannot be observed: {error:#}"));
                    unobserved = true;
                    false
                }
            });
        unobserved
    }

    /// Shutdown escalation: SIGKILL the roots not yet reaped again.
    pub(super) fn force(&mut self) -> Result<()> {
        let mut result = Ok(());
        for retiring in &mut self.retiring {
            if let Some(root) = &mut retiring.root {
                result = crate::web::finish(result, root.force_kill());
            }
        }
        result
    }
}

/// `memory.current` of `scope`.
pub(super) fn scope_memory(scope: &Scope) -> Result<u64> {
    use std::io::Read as _;
    let mut text = String::new();
    scope
        .group
        .open_read("memory.current")?
        .take(64)
        .read_to_string(&mut text)?;
    Ok(text.trim().parse()?)
}

/// The process has exited (its pidfd is readable); a failed poll reads as
/// exited, so an unobservable process is never taken into use.
pub(super) fn exited(root: &OwnedProcess) -> bool {
    readable([root.exit_fd()], Duration::ZERO).unwrap_or(true)
}

/// Whether memory admits keeping a process that shows nothing:
/// `MemAvailable` at least the reserve plus `headroom`, and memory pressure
/// `some avg10` at most [`group_fit::PRESSURE_LIMIT`]. A reading that fails
/// refuses.
pub(super) fn memory_admits(
    roots: &wlr_host_env::memory::Roots,
    headroom: u64,
) -> std::result::Result<(), String> {
    use wlr_host_env::memory;
    let system = memory::system_memory(roots).map_err(|error| error.to_string())?;
    let wanted = group_fit::reserve(system).saturating_add(headroom);
    if system.available < wanted {
        return Err(format!(
            "MemAvailable {} MiB < reserve and headroom {} MiB",
            system.available >> 20,
            wanted >> 20
        ));
    }
    match memory::memory_pressure(roots).map_err(|error| error.to_string())? {
        Some(pressure) if pressure.some_avg10 > group_fit::PRESSURE_LIMIT => Err(format!(
            "memory pressure some avg10 {} > {}",
            pressure.some_avg10,
            group_fit::PRESSURE_LIMIT
        )),
        _ => Ok(()),
    }
}

impl Recovery {
    /// Memory the processes that show nothing hold now: a Shared switch has
    /// it once they are gone, so its fit counts it as available.
    pub(in crate::manager_runtime) fn unshown_memory(&self) -> u64 {
        self.spare_memory().saturating_add(self.parked_memory())
    }
}

impl Server {
    /// Whether a process that shows nothing may serve the launch of
    /// `assignment`: Scene, or Video that decodes in software. Web keeps its
    /// browser in its own scope, and Video decoded in hardware does not
    /// sleep without its surface; Shared roots are launched by the group
    /// runtime.
    pub(in crate::manager_runtime) fn unshown_admits(&self, assignment: &Assignment) -> bool {
        use wlr_content::ProjectKind;
        match crate::project_selection::resolve(&assignment.project, &assignment.dependencies)
            .map(|resolved| resolved.project().kind())
        {
            Ok(ProjectKind::Scene) => true,
            Ok(ProjectKind::Video) => !self.installation.video_hwdec_available(),
            _ => false,
        }
    }
}
