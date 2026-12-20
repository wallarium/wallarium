//! The spare display process (decision `manager/output-change-parked-processes`,
//! refinement 2026-12-20): a process started ahead of any assignment that the
//! next change of an independent output adopts instead of starting its own.
//!
//! A spare is a resource before a generation, not a phase of one: it has no
//! output, request, assignment, sound or surface. It holds its own scope from
//! its first exec, says hello and waits for a bootstrap holding only the
//! process GPU policy. A launch that adopts it registers its generation with
//! the spare's scope ([`Recovery::register_launch`]) and continues as any
//! launch: containment, bootstrap, sound and pointer come with the
//! assignment.
//!
//! It lives only while outputs switch: the switching window opens when a
//! change replaced the previous wallpaper of an output and ends
//! [`IDLE_WINDOW`] after the last such change. Every display process of this
//! manager takes the manager's one GPU choice, so one spare covers the GPU.
//! It needs the delegated scope, retires first (settings, stop, quiesce, a
//! Shared launch, no independent output left) and is
//! never a failure: a spare that dies before use is
//! retired without an episode, and after [`UNUSED_DEATHS_LIMIT`] in a row this
//! manager starts no more.

use super::*;

/// How long after the last change the spare waits for the next one.
pub(in crate::manager_runtime) const IDLE_WINDOW: Duration = Duration::from_secs(60);
/// Spares in a row that may die before use; then this manager starts no more.
const UNUSED_DEATHS_LIMIT: u8 = 2;
/// Bound on reading the hello of a spare that has connected: it sends the
/// hello right after its connect.
const HELLO_LIMIT: Duration = Duration::from_millis(500);
/// Memory beyond [`group_fit::reserve`] that a spare needs to start.
const MEMORY_HEADROOM: u64 = 128 << 20;

/// The manager's end of the spare's connection.
enum Link {
    /// Started; its hello has not been accepted.
    Connecting(WorkerHandshake),
    /// Said hello; waits for a bootstrap.
    Connected(UnixStream),
}

/// One display process waiting for an assignment, in its own scope.
pub(super) struct SpareWorker {
    root: OwnedProcess,
    scope: Scope,
    link: Link,
    token: String,
}

/// What a launch takes from the spare it adopts. The spare's scope already
/// belongs to the launch's generation, which also holds its root until the
/// launch takes it ([`Recovery::take_adopted_root`]): a launch that fails
/// before leaves it to the generation's retirement like any failed root.
pub(in crate::manager_runtime) struct Adopted {
    pub(in crate::manager_runtime) stream: UnixStream,
    /// The token the process presented; its bootstrap's audio nonce.
    pub(in crate::manager_runtime) token: String,
}

/// Where the process of a registered launch comes from.
pub(in crate::manager_runtime) enum LaunchSource {
    /// A new process started for the launch.
    Exec,
    /// The adopted spare.
    Spare(Adopted),
}

/// A retired spare: its root killed and awaited, then its scope removed.
struct Retiring {
    /// `None` once reaped.
    root: Option<PartialRoot>,
    scope: Scope,
}

/// Kills `root` by its pidfd and the rest of `scope` by `cgroup.kill` (a
/// spare holds no content and nothing to clean up), then awaits both in
/// `retiring`.
fn kill_into(retiring: &mut Vec<Retiring>, mut root: PartialRoot, scope: Scope) {
    if let Err(error) = root.force_kill() {
        journal(&format!("manager spare: killing its root: {error:#}"));
    }
    if let Err(error) = scope.kill() {
        journal(&format!("manager spare: killing its scope: {error:#}"));
    }
    retiring.push(Retiring {
        root: Some(root),
        scope,
    });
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

/// The switching window and the spare in it.
#[derive(Default)]
enum Window {
    /// No change recently: no spare.
    #[default]
    Closed,
    /// A change replaced a wallpaper before `until`; `spare: None` while the
    /// spare waits to be started.
    Open {
        until: Instant,
        spare: Option<Box<SpareWorker>>,
    },
}

/// This manager's spare, the spares it retires and whether it may start more.
#[derive(Default)]
pub(super) struct Spares {
    window: Window,
    retiring: Vec<Retiring>,
    /// Spares that died before use since the last adoption.
    unused_deaths: u8,
    /// Numbers the scopes of this manager's spares.
    sequence: u64,
}

/// A spare ready for adoption, taken apart.
struct Ready {
    root: OwnedProcess,
    scope: Scope,
    stream: UnixStream,
    token: String,
}

impl Spares {
    fn spare(&self) -> Option<&SpareWorker> {
        match &self.window {
            Window::Open {
                spare: Some(spare), ..
            } => Some(spare),
            _ => None,
        }
    }

    /// Some retired spare still holds a process or its scope.
    pub(super) fn retiring(&self) -> bool {
        !self.retiring.is_empty()
    }

    fn retire(&mut self, root: PartialRoot, scope: Scope) {
        kill_into(&mut self.retiring, root, scope);
    }

    /// Closes the window and retires its spare; `reason` goes to the journal
    /// when there was one.
    pub(super) fn close(&mut self, reason: &str) {
        if let Window::Open {
            spare: Some(spare), ..
        } = std::mem::take(&mut self.window)
        {
            journal(&format!(
                "manager spare pid={} retired: {reason}",
                spare.root.id()
            ));
            self.retire(PartialRoot::Pinned(spare.root), spare.scope);
        }
    }

    /// `spare` ended before any launch took it: retired, and the window
    /// closes, so no spare starts before the next change.
    fn died(&mut self, spare: SpareWorker, reason: &str) {
        self.unused_deaths = self.unused_deaths.saturating_add(1);
        let off = if self.unused_deaths >= UNUSED_DEATHS_LIMIT {
            "; no more spares in this manager"
        } else {
            ""
        };
        journal(&format!(
            "manager spare pid={} ended before use: {reason}{off}",
            spare.root.id()
        ));
        self.retire(PartialRoot::Pinned(spare.root), spare.scope);
        self.window = Window::Closed;
    }

    /// Takes the spare when it has said hello and still runs; an unusable
    /// one is retired.
    fn take_ready(&mut self) -> Option<Ready> {
        let Window::Open { spare, .. } = &mut self.window else {
            return None;
        };
        let spare = spare.take()?;
        if exited(&spare.root) {
            self.died(*spare, "exited before a change took it");
            return None;
        }
        let SpareWorker {
            root,
            scope,
            link,
            token,
        } = *spare;
        match link {
            Link::Connected(stream) => Some(Ready {
                root,
                scope,
                stream,
                token,
            }),
            Link::Connecting(handshake) => {
                let spare = SpareWorker {
                    root,
                    scope,
                    link: Link::Connecting(handshake),
                    token,
                };
                self.died(spare, "not connected when a change wanted it");
                None
            }
        }
    }

    /// Accepts the hello of a connecting spare and notices its death.
    fn poll_spare(&mut self) {
        let Window::Open {
            spare: Some(spare), ..
        } = &mut self.window
        else {
            return;
        };
        let ended = if exited(&spare.root) {
            Some("exited while it waited".to_owned())
        } else if let Link::Connecting(handshake) = &spare.link {
            match handshake.poll_accept(&spare.root, Instant::now() + HELLO_LIMIT) {
                Ok(Some(stream)) => {
                    spare.link = Link::Connected(stream);
                    None
                }
                Ok(None) => None,
                Err(error) => Some(format!("handshake failed: {error:#}")),
            }
        } else {
            None
        };
        if let Some(reason) = ended
            && let Window::Open {
                spare: Some(spare), ..
            } = std::mem::take(&mut self.window)
        {
            self.died(*spare, &reason);
        }
    }
}

/// `memory.current` of `scope`.
fn scope_memory(scope: &Scope) -> Result<u64> {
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
/// exited, so an unobservable spare is never adopted.
fn exited(root: &OwnedProcess) -> bool {
    readable([root.exit_fd()], Duration::ZERO).unwrap_or(true)
}

/// Starts a spare root in `scope`: admitted on exec, pinned, then confirmed.
/// On failure what is left (the scope, and the child if one was started)
/// goes to `retiring`.
fn start_root(
    scope: Scope,
    command: &mut Command,
    spawn: impl FnOnce(&mut Command) -> std::io::Result<Child>,
    retiring: &mut Vec<Retiring>,
) -> Result<(OwnedProcess, Scope)> {
    if let Err(error) = scope.admit_root_on_exec(command) {
        retiring.push(Retiring { root: None, scope });
        return Err(error);
    }
    let child = match spawn(command) {
        Ok(child) => child,
        Err(error) => {
            retiring.push(Retiring { root: None, scope });
            return Err(error.into());
        }
    };
    let root = match OwnedProcess::new_unreaped(child) {
        Ok(root) => root,
        Err((child, error)) => {
            kill_into(retiring, PartialRoot::Unpinned(child), scope);
            return Err(error);
        }
    };
    if let Err(error) = scope.confirm_root(&root) {
        kill_into(retiring, PartialRoot::Pinned(root), scope);
        return Err(error);
    }
    Ok((root, scope))
}

/// Whether memory admits a spare: `MemAvailable` at least the reserve plus
/// [`MEMORY_HEADROOM`], and memory pressure `some avg10` at most
/// [`group_fit::PRESSURE_LIMIT`]. A reading that fails refuses.
fn memory_admits(roots: &wlr_host_env::memory::Roots) -> std::result::Result<(), String> {
    use wlr_host_env::memory;
    let system = memory::system_memory(roots).map_err(|error| error.to_string())?;
    let wanted = group_fit::reserve(system).saturating_add(MEMORY_HEADROOM);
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
    /// A change replaced the wallpaper of an independent output at `now`:
    /// the switching window opens or extends.
    pub(in crate::manager_runtime) fn open_spare_window(&mut self, now: Instant) {
        if self.capability.is_none()
            || self.shutdown_started()
            || self.spares.unused_deaths >= UNUSED_DEATHS_LIMIT
        {
            return;
        }
        let until = now + IDLE_WINDOW;
        match &mut self.spares.window {
            Window::Open { until: end, .. } => *end = until,
            closed @ Window::Closed => *closed = Window::Open { until, spare: None },
        }
    }

    /// Ends the switching window and retires its spare: settings changed,
    /// memory refused, or the manager stops.
    pub(in crate::manager_runtime) fn close_spare_window(&mut self, reason: &str) {
        self.spares.close(reason);
    }

    /// The window waits for its spare and nothing is left of the last one.
    pub(in crate::manager_runtime) fn spare_wanted(&self) -> bool {
        matches!(self.spares.window, Window::Open { spare: None, .. })
            && self.spares.retiring.is_empty()
            && self.capability.is_some()
            && !self.shutdown_started()
    }

    /// Starts the spare by `command`, which connects to `handshake`, through
    /// `spawn`, in a new scope it enters before exec as a launch root does
    /// ([`Self::spawn_root`]). A failure closes the window; a started process
    /// is retired, never lost.
    pub(in crate::manager_runtime) fn spawn_spare(
        &mut self,
        handshake: WorkerHandshake,
        command: &mut Command,
        spawn: impl FnOnce(&mut Command) -> std::io::Result<Child>,
    ) -> Result<()> {
        self.spawn_spare_with(handshake, command, spawn, Capability::create_spare_scope)
    }

    /// [`Self::spawn_spare`] with `create` making its scope (production:
    /// [`Capability::create_spare_scope`]; CPU tests: a stand-in directory).
    fn spawn_spare_with(
        &mut self,
        handshake: WorkerHandshake,
        command: &mut Command,
        spawn: impl FnOnce(&mut Command) -> std::io::Result<Child>,
        create: impl FnOnce(&Capability, u64) -> Result<Scope>,
    ) -> Result<()> {
        ensure!(self.spare_wanted(), "no spare is wanted");
        let capability = self.capability.as_ref().context("spare without a scope")?;
        let spares = &mut self.spares;
        spares.sequence += 1;
        let started = create(capability, spares.sequence)
            .and_then(|scope| start_root(scope, command, spawn, &mut spares.retiring));
        match started {
            Ok((root, scope)) => {
                if let Window::Open { spare, .. } = &mut spares.window {
                    *spare = Some(Box::new(SpareWorker {
                        root,
                        scope,
                        token: handshake.token.clone(),
                        link: Link::Connecting(handshake),
                    }));
                }
                Ok(())
            }
            Err(error) => {
                spares.window = Window::Closed;
                Err(error.context("starting the spare"))
            }
        }
    }

    /// Registers generation `ticket` of `assignment` and where its process
    /// comes from: the spare when `spare_admitted` and it is ready
    /// ([`Self::adopt_spare`]), otherwise a new exec ([`Self::register`]).
    pub(in crate::manager_runtime) fn register_launch(
        &mut self,
        assignment: &Assignment,
        ticket: Ticket,
        spare_admitted: bool,
    ) -> Result<LaunchSource> {
        if spare_admitted && let Some(adopted) = self.adopt_spare(assignment, ticket)? {
            return Ok(LaunchSource::Spare(adopted));
        }
        self.register(assignment, ticket)?;
        Ok(LaunchSource::Exec)
    }

    /// Registers generation `ticket` of `assignment` with the ready spare:
    /// its scope becomes the generation's scope, its root the generation's
    /// root. `None` when there is no ready spare: one that exited or has not
    /// said hello is retired and counted as an unused death (the window
    /// closes), and the launch starts its own process in the same
    /// transaction. A registration the manager refuses retires the spare.
    fn adopt_spare(&mut self, assignment: &Assignment, ticket: Ticket) -> Result<Option<Adopted>> {
        if self.capability.is_none() {
            return Ok(None);
        }
        let Some(Ready {
            root,
            scope,
            stream,
            token,
        }) = self.spares.take_ready()
        else {
            return Ok(None);
        };
        let web = match self.admit_registration(assignment, ticket) {
            Ok(web) => web,
            Err(error) => {
                self.spares.retire(PartialRoot::Pinned(root), scope);
                return Err(error);
            }
        };
        if web {
            // A browser scope holds no root: Web launches exec their own.
            self.spares.retire(PartialRoot::Pinned(root), scope);
            return Ok(None);
        }
        self.insert_generation(assignment, ticket, Role::Ordinary, false, Some(scope));
        let generation = self
            .generations
            .get_mut(&ticket.request)
            .expect("just inserted");
        generation.root_created = true;
        generation.partial = Some(PartialRoot::Pinned(root));
        self.spares.unused_deaths = 0;
        Ok(Some(Adopted { stream, token }))
    }

    /// The adopted root of launch `ticket` ([`Self::register_launch`]), now
    /// the launch's worker.
    pub(in crate::manager_runtime) fn take_adopted_root(
        &mut self,
        ticket: Ticket,
    ) -> Result<OwnedProcess> {
        let generation = self
            .generations
            .get_mut(&ticket.request)
            .context("adopting launch is not registered")?;
        match generation.partial.take() {
            Some(PartialRoot::Pinned(root)) => Ok(root),
            other => {
                generation.partial = other;
                bail!("the launch holds no adopted spare root")
            }
        }
    }

    /// Ends an expired window, accepts the spare's hello, notices its death
    /// and settles retired spares. A retired spare whose end cannot be
    /// observed is given up and makes the shutdown unclean.
    pub(in crate::manager_runtime) fn poll_spares(&mut self, now: Instant) {
        if let Window::Open { until, .. } = self.spares.window
            && now >= until
        {
            self.spares.close("no change within the idle window");
        }
        self.spares.poll_spare();
        let mut unobserved = false;
        self.spares
            .retiring
            .retain_mut(|retiring| match retiring.settle() {
                Ok(done) => !done,
                Err(error) => {
                    journal(&format!(
                        "manager spare: its end cannot be observed: {error:#}"
                    ));
                    unobserved = true;
                    false
                }
            });
        self.shutdown_unclean |= unobserved;
    }

    /// The end of the switching window: the loop wakes then to retire the
    /// spare.
    pub(in crate::manager_runtime) fn spare_deadline(&self) -> Option<Instant> {
        match self.spares.window {
            Window::Open { until, .. } => Some(until),
            Window::Closed => None,
        }
    }

    /// What wakes the loop for the spare: its exit, and its connection
    /// while it has not said hello. A retired spare is polled
    /// ([`Self::retiring`]).
    pub(in crate::manager_runtime) fn spare_fds(
        &self,
    ) -> impl Iterator<Item = std::os::fd::BorrowedFd<'_>> {
        use std::os::fd::AsFd;
        self.spares.spare().into_iter().flat_map(|spare| {
            let listener = match &spare.link {
                Link::Connecting(handshake) => Some(handshake.listener.as_fd()),
                Link::Connected(_) => None,
            };
            std::iter::once(spare.root.exit_fd()).chain(listener)
        })
    }

    /// Whether the window holds a spare, connected or not: a launch asks
    /// for it ([`Self::register_launch`]), which adopts a ready one and
    /// counts one that has not said hello as an unused death.
    pub(in crate::manager_runtime) fn holds_spare(&self) -> bool {
        self.capability.is_some() && self.spares.spare().is_some()
    }

    /// Memory the spares hold now (`memory.current` of their scopes, the
    /// waiting one and the retired ones): a Shared switch has it once they
    /// are gone, so its fit counts it as available. An unreadable scope
    /// counts nothing, the safe side for the fit.
    pub(in crate::manager_runtime) fn spare_memory(&self) -> u64 {
        self.spares
            .spare()
            .map(|spare| &spare.scope)
            .into_iter()
            .chain(self.spares.retiring.iter().map(|retiring| &retiring.scope))
            .filter_map(|scope| scope_memory(scope).ok())
            .fold(0, u64::saturating_add)
    }

    /// Shutdown escalation: SIGKILL the roots of retired spares again.
    pub(super) fn force_spares(&mut self) -> Result<()> {
        let mut result = Ok(());
        for retiring in &mut self.spares.retiring {
            if let Some(root) = &mut retiring.root {
                result = crate::web::finish(result, root.force_kill());
            }
        }
        result
    }
}

impl Server {
    /// Whether the spare may serve the launch of `assignment`: Scene, or Video
    /// that decodes in software. Web keeps its browser in its own scope and
    /// Shared roots are launched by the group runtime.
    pub(in crate::manager_runtime) fn spare_admits(&self, assignment: &Assignment) -> bool {
        use wlr_content::ProjectKind;
        match crate::project_selection::resolve(&assignment.project, &assignment.dependencies)
            .map(|resolved| resolved.project().kind())
        {
            Ok(ProjectKind::Scene) => true,
            Ok(ProjectKind::Video) => !self.installation.video_hwdec_available(),
            _ => false,
        }
    }

    /// Keeps the spare to its policy. It goes when no independent output is
    /// left to change, and when a Shared candidate generation prepares next
    /// to a running one (a Shared launch retires it first,
    /// `launch_group`; the fit counts its memory as available).
    /// Otherwise the spare the window wants starts once no independent
    /// change prepares and memory admits it; a memory refusal closes the
    /// window.
    pub(in crate::manager_runtime) fn replenish_spare(&mut self) {
        if self.active.is_empty() && self.candidates.is_empty() {
            self.recovery
                .close_spare_window("no independent output is left to change");
            return;
        }
        if !self.group_candidates.is_empty() {
            self.recovery
                .close_spare_window("a Shared candidate prepares next to its running generation");
            return;
        }
        if !self.recovery.spare_wanted() || !self.candidates.is_empty() {
            return;
        }
        if let Err(reason) = memory_admits(&self.memory_roots) {
            journal(&format!("manager spare not started: {reason}"));
            self.recovery.close_spare_window(&reason);
            return;
        }
        if let Err(error) = self.spawn_spare() {
            journal(&format!("manager spare not started: {error:#}"));
        }
    }
}

#[cfg(test)]
#[path = "../tests/manager/spare.rs"]
mod tests;
