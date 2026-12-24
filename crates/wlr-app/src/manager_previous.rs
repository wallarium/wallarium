//! Processes an earlier manager left behind: found among the running ones,
//! waited for, never signalled (decision `manager/start-waits-only-for-living`).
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

const MAX_GROUPS: usize = 256;
const MAX_PROCESSES: usize = 512;

/// At least one process of an earlier manager runs. While this value exists
/// the manager launches nothing.
pub(super) struct Previous {
    directory: PathBuf,
    /// The process area of this service, if the manager runs as one.
    scope: Option<cgroup::Group>,
    running: Vec<Running>,
}

struct Running {
    process: PinnedProcess,
    name: String,
}

impl Previous {
    /// `None`: every process of an earlier manager has ended. Asked before
    /// this manager starts any process.
    pub(super) fn find(directory: &Path, scope: Option<cgroup::Group>) -> Result<Option<Self>> {
        let mut previous = Self {
            directory: directory.to_owned(),
            scope,
            running: Vec::new(),
        };
        previous.look()?;
        Ok((!previous.running.is_empty()).then_some(previous))
    }

    /// Whether all have ended. One of them may have started another before it
    /// ended, so the last end is followed by another look.
    pub(super) fn ended(&mut self) -> Result<bool> {
        let mut failed = Ok(());
        self.running
            .retain(|running| match running.process.unchanged() {
                Ok(runs) => runs,
                Err(error) => {
                    failed = Err(error);
                    true
                }
            });
        failed?;
        if self.running.is_empty() {
            self.look()?;
        }
        Ok(self.running.is_empty())
    }

    /// Readable once a process has ended.
    pub(super) fn fds(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        self.running.iter().map(|running| running.process.exit_fd())
    }

    /// What the manager waits for, for the status and the journal.
    pub(super) fn message(&self) -> String {
        let list: Vec<String> = self
            .running
            .iter()
            .map(|running| format!("{} ({})", running.process.lifetime().pid, running.name))
            .collect();
        format!(
            "waiting for processes of the previous manager to end: {}; the wallpapers start by themselves then",
            list.join(", ")
        )
    }

    fn look(&mut self) -> Result<()> {
        let mut found = display_processes(&self.directory)?;
        if let Some(scope) = &self.scope {
            match scope.processes(MAX_GROUPS, MAX_PROCESSES) {
                Ok(members) => found.extend(members),
                Err(error) => eprintln!(
                    "manager: listing the processes of the service: {error}; only its display processes are looked for"
                ),
            }
        }
        for pid in found {
            if started_by_this_manager(pid)? {
                continue;
            }
            let Some(id) = i32::try_from(pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
            else {
                continue;
            };
            if let Some(process) = pinned(id)? {
                self.running.push(Running {
                    process,
                    name: process_name(pid),
                });
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn for_test(directory: &Path, pid: u32) -> Self {
        let id = rustix::process::Pid::from_raw(pid as i32).unwrap();
        Self {
            directory: directory.to_owned(),
            scope: None,
            running: vec![Running {
                process: pinned(id).unwrap().expect("the process runs"),
                name: "fixture".into(),
            }],
        }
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
mod tests;
