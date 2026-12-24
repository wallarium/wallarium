//! Processes an earlier manager left behind: found among the running ones and
//! ended like the manager's own, by time and then by force (decision
//! `manager/start-waits-only-for-living`).
//!
//! What an earlier manager wrote says nothing about whether its processes
//! still run, so nothing saved is asked. Two facts of the kernel are: who else
//! is in the service's own process area, and which display processes were
//! started for this Store directory, wherever they run.
use super::*;
use crate::service_supervisor::{PinnedProcess, process, process_name, split_command_line};
use std::os::{
    fd::BorrowedFd,
    unix::{ffi::OsStrExt, fs::MetadataExt},
};
use wlr_control::protocol::Problem;

/// They lost their manager and leave by themselves; as long as a stop gives the
/// manager's own.
const LEAVE: Duration = super::SHUTDOWN_GRACE;
/// How long after a failed search the next one follows.
const SEARCH_AGAIN: Duration = Duration::from_millis(200);
/// How long an area nobody can read holds the start while no display process
/// is known: the kernel may refuse it for good.
const UNREADABLE_AREA: Duration = Duration::from_secs(10);
/// Processes watched at once, a descriptor each. The search is repeated when
/// they have ended, so the others are met then.
const WATCHED: usize = 32;

/// While this value exists a process of an earlier manager may run, and the
/// manager launches nothing.
pub(super) struct Previous {
    directory: PathBuf,
    /// The process area of this service, if the manager runs as one.
    scope: Option<cgroup::Group>,
    running: Vec<Running>,
    /// The last search found nobody but did not see everything.
    unseen: Option<Unseen>,
    /// The area was given up as unreadable.
    unread: bool,
    /// Whoever is found from then on is killed. Set by the first search.
    force_at: Option<Instant>,
    problem: Problem,
}

struct Running {
    process: PinnedProcess,
    name: String,
    /// It ran before this manager, in the area of its unit or for its Store:
    /// it belongs to the manager before. Anything else is only waited for.
    left_behind: bool,
    killed: bool,
}

struct Unseen {
    since: Instant,
    again: Instant,
}

/// What is known about the processes of an earlier manager.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Known {
    /// Some run, or it could not be found out.
    Waits,
    /// None is left. `proven`: everything was looked through.
    Gone { proven: bool },
}

impl Previous {
    /// Nothing is known before the first [`Self::check`].
    pub(super) fn new(directory: &Path, scope: Option<cgroup::Group>) -> Self {
        Self {
            directory: directory.to_owned(),
            scope,
            running: Vec::new(),
            unseen: None,
            unread: false,
            force_at: None,
            problem: crate::manager::problem(ProblemCode::PreviousManagerUnconfirmed, ""),
        }
    }

    /// Asks the kernel. A process may have started another one before it
    /// ended, so the last end is followed by another search.
    pub(super) fn check(&mut self, now: Instant) -> Known {
        let force_at = *self.force_at.get_or_insert(now + LEAVE);
        let known = self.look(now);
        if now >= force_at {
            self.kill();
        }
        known
    }

    /// SIGKILL to what was left behind. A process that survives it is stuck in
    /// the kernel: its end is waited for.
    fn kill(&mut self) {
        for running in &mut self.running {
            if !running.left_behind || std::mem::replace(&mut running.killed, true) {
                continue;
            }
            let pid = running.process.lifetime().pid;
            let result = running.process.kill();
            eprintln!(
                "manager: process {pid} ({}) of the previous manager did not end in time and is killed{}",
                running.name,
                result.map_or_else(|error| format!(": {error:#}"), |()| String::new()),
            );
        }
        self.tell();
    }

    fn look(&mut self, now: Instant) -> Known {
        // A process that cannot be asked counts as running.
        self.running
            .retain(|running| running.process.unchanged().unwrap_or(true));
        if !self.running.is_empty() || self.unseen.as_ref().is_some_and(|last| now < last.again) {
            self.tell();
            return Known::Waits;
        }
        let area = self.scope.as_ref().map_or(Ok(BTreeSet::new()), |scope| {
            scope
                .processes(usize::MAX, usize::MAX)
                .map(BTreeSet::from_iter)
                .map_err(anyhow::Error::from)
        });
        let displays = display_processes(&self.directory);
        let displays_seen = displays.is_ok();
        let mut failure = None;
        let mut found = BTreeSet::new();
        for part in [displays, area] {
            match part {
                Ok(pids) => found.extend(pids),
                Err(error) => failure = Some(error),
            }
        }
        let mut asked_all = true;
        for pid in found {
            if self.running.len() == WATCHED {
                break;
            }
            match foreign(pid) {
                Ok(Some(running)) => self.running.push(running),
                Ok(None) => {}
                Err(error) => {
                    asked_all = false;
                    failure = Some(error);
                }
            }
        }
        if !self.running.is_empty() {
            self.unseen = None;
            self.tell();
            return Known::Waits;
        }
        let Some(failure) = failure else {
            return Known::Gone {
                proven: !self.unread,
            };
        };
        let since = self.unseen.as_ref().map_or(now, |last| last.since);
        if displays_seen && asked_all && now.duration_since(since) >= UNREADABLE_AREA {
            eprintln!(
                "manager: the process area of the service cannot be read ({failure:#}); no display process of the previous manager runs, starting"
            );
            self.scope = None;
            self.unread = true;
            return Known::Gone { proven: false };
        }
        self.unseen = Some(Unseen {
            since,
            again: now + SEARCH_AGAIN,
        });
        self.say(format!(
            "looking for processes of the previous manager failed and is repeated: {failure:#}; the wallpapers start by themselves then"
        ));
        Known::Waits
    }

    /// Readable once a process has ended.
    pub(super) fn fds(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        self.running.iter().map(|running| running.process.exit_fd())
    }

    /// When [`Self::check`] has something to do without an event.
    pub(super) fn deadline(&self) -> Option<Instant> {
        if self.running.is_empty() {
            return self.unseen.as_ref().map(|last| last.again);
        }
        self.force_at.filter(|_| {
            self.running
                .iter()
                .any(|running| running.left_behind && !running.killed)
        })
    }

    /// What the manager waits for.
    pub(super) fn problem(&self) -> &Problem {
        &self.problem
    }

    pub(super) fn message(&self) -> &str {
        self.problem.message.as_deref().unwrap_or_default()
    }

    fn tell(&mut self) {
        if self.running.is_empty() {
            return;
        }
        let list: Vec<String> = self
            .running
            .iter()
            .map(|running| format!("{} ({})", running.process.lifetime().pid, running.name))
            .collect();
        let forced = match self.deadline() {
            Some(_) => format!(" and killed {} s after the start", LEAVE.as_secs()),
            None => String::new(),
        };
        self.say(format!(
            "processes of the previous manager are waited for{forced}: {}; the wallpapers start by themselves then",
            list.join(", ")
        ));
    }

    /// The journal gets each message once.
    fn say(&mut self, message: String) {
        if self.message() != message {
            eprintln!("manager: {message}");
            self.problem =
                crate::manager::problem(ProblemCode::PreviousManagerUnconfirmed, &message);
        }
    }
}

/// `pid` held by a pidfd; `None` for this manager, what it started, and a
/// process that has ended meanwhile.
fn foreign(pid: u32) -> Result<Option<Running>> {
    if started_by_this_manager(pid)? {
        return Ok(None);
    }
    let Some(id) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return Ok(None);
    };
    let own = process(std::process::id())?
        .context("own process missing")?
        .1;
    Ok(pinned(id)?.map(|process| Running {
        left_behind: process.lifetime().starttime < own,
        process,
        name: process_name(pid),
        killed: false,
    }))
}

#[cfg(test)]
impl Previous {
    /// `pid` counts as a process of the previous manager.
    pub(super) fn for_test(directory: &Path, pid: u32) -> Self {
        let id = rustix::process::Pid::from_raw(pid as i32).unwrap();
        let mut previous = Self::new(directory, None);
        previous.running.push(Running {
            process: pinned(id).unwrap().expect("the process runs"),
            name: "fixture".into(),
            left_behind: false,
            killed: false,
        });
        previous
    }
}

/// `None` when the process has ended meanwhile.
fn pinned(pid: rustix::process::Pid) -> Result<Option<PinnedProcess>> {
    match PinnedProcess::pin(pid) {
        Ok(process) => Ok(process),
        Err(_) if process(pid.as_raw_pid().cast_unsigned())?.is_none() => Ok(None),
        Err(error) => Err(error),
    }
}

/// This process or a descendant of it.
fn started_by_this_manager(pid: u32) -> Result<bool> {
    let own = std::process::id();
    let mut cursor = pid;
    while cursor > 1 {
        if cursor == own {
            return Ok(true);
        }
        match process(cursor)? {
            Some((parent, _)) => cursor = parent,
            None => return Ok(false),
        }
    }
    Ok(false)
}

/// Display processes of this user that were started for the Store in
/// `directory`: their command line names a control socket in it.
fn display_processes(directory: &Path) -> Result<BTreeSet<u32>> {
    let store = fs::metadata(directory)?;
    Ok(crate::service_supervisor::own_command_lines()?
        .into_iter()
        .filter(|(_, line)| {
            control_socket(line)
                .and_then(Path::parent)
                .and_then(|parent| fs::metadata(parent).ok())
                .is_some_and(|parent| (parent.dev(), parent.ino()) == (store.dev(), store.ino()))
        })
        .map(|(pid, _)| pid)
        .collect())
}

/// The control socket in the command line of a display process
/// (`… manager worker --connect SOCKET …`).
fn control_socket(line: &[u8]) -> Option<&Path> {
    let args = split_command_line(line);
    let at = args
        .windows(3)
        .position(|args| args == [&b"manager"[..], b"worker", b"--connect"])?;
    args.get(at + 3)
        .map(|path| Path::new(std::ffi::OsStr::from_bytes(path)))
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/manager/previous.rs"]
pub(super) mod tests;
