//! Exclusive cgroup2 groups beneath the current delegated systemd service.
//!
//! Topology: the calling process lives in `…/<unit>.service/manager`
//! (`DelegateSubgroup=manager`), and groups are created as siblings of
//! `manager` under the service or as children of those groups. Every access goes through `openat`
//! with `O_NOFOLLOW` relative to a held descriptor; a path name is resolved
//! only once, in [`ServiceDelegation::probe`], from the kernel's own
//! `/proc/self/cgroup`. A group remembers the device and inode it was created
//! with and re-checks them before acting on its name again.
//!
//! An existing group (for example a transient systemd scope) is opened by its
//! unified-hierarchy path with [`Group::open`] or by the membership of a
//! process with [`Group::of_member`]; every component is opened the same
//! no-follow way.
//!
//! [`Group`] has no `Drop` cleanup: whether a leftover group is removed,
//! killed, or kept visible is the owner's decision.

use rustix::{
    fs::{AtFlags, Dir, FileType, Mode, OFlags},
    path::Arg,
};
use std::{
    fs::File,
    io::{self, Read, Write},
    os::unix::process::CommandExt,
    path::{Component, Path, PathBuf},
    process::Command,
    time::Instant,
};

const CGROUP2_MAGIC: u32 = 0x6367_7270;
const INTERFACE_BYTES: usize = 32 * 1024;
/// Directories allowed directly under the delegated service (including
/// `manager`) before [`Group::create`] refuses, and directories removed under one
/// group by [`Group::remove_empty`].
pub const MAX_GROUPS: usize = 128;
const MAX_DEPTH: usize = 16;

/// A cgroup operation that was refused or failed. Every refusal is fail-closed:
/// nothing is created, migrated, or removed past the failing check.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CgroupError {
    /// A kernel interface could not be opened, read, or written.
    #[error("cgroup I/O: {0}")]
    Io(#[from] io::Error),
    /// The process is not in the expected delegated service topology.
    #[error("delegated cgroup topology: {0}")]
    Topology(&'static str),
    /// The group name is not a plain bounded directory name.
    #[error("invalid cgroup group name")]
    Name,
    /// A directory count or depth bound was exceeded.
    #[error("cgroup bound exceeded: {0}")]
    Bound(&'static str),
    /// A kernel interface had unexpected content.
    #[error("malformed cgroup interface: {0}")]
    Malformed(&'static str),
    /// The group (or a descendant) still contains processes.
    #[error("cgroup group is populated")]
    Populated,
    /// The directory under the group's name is no longer the group created.
    #[error("cgroup group directory identity changed")]
    IdentityChanged,
    /// The process is not a member of the group.
    #[error("cgroup membership not confirmed")]
    Membership,
}

impl From<rustix::io::Errno> for CgroupError {
    fn from(errno: rustix::io::Errno) -> Self {
        Self::Io(errno.into())
    }
}

/// The verified delegated service cgroup of the calling process, held open.
#[derive(Debug)]
pub struct ServiceDelegation {
    service: File,
    manager: File,
}

impl ServiceDelegation {
    /// Verifies that the caller runs in `…/<unit>.service/manager` on cgroup2,
    /// that both directories are plain domains, that the service's
    /// `cgroup.procs` and `cgroup.kill` open for writing, and then
    /// [`Self::confirm_exclusive`].
    ///
    /// # Errors
    /// [`CgroupError::Topology`] for any other layout; I/O errors as such.
    pub fn probe() -> Result<Self, CgroupError> {
        let membership = read_membership("/proc/self/cgroup")?;
        let path = service_parent(&membership)?;
        Self::verify(walk(&hierarchy()?, path)?)
    }

    /// The checks of [`Self::probe`] past locating the service directory.
    fn verify(service: File) -> Result<Self, CgroupError> {
        let manager = directory(&service, "manager")?;
        for group in [&service, &manager] {
            if read(group, "cgroup.type")?.trim() != "domain" {
                return Err(CgroupError::Topology(
                    "delegated groups must be plain domains",
                ));
            }
        }
        // Qualification, not use: the service's own interfaces open for
        // writing (nothing is written), so a delegation without write access
        // is refused here instead of at the first admit or kill mid-launch.
        for name in ["cgroup.procs", "cgroup.kill"] {
            interface(&service, name, OFlags::WRONLY)?;
        }
        let delegation = Self { service, manager };
        delegation.confirm_exclusive()?;
        Ok(delegation)
    }

    /// Re-checks, through the held descriptors, that the service has no
    /// processes of its own (every process of the service lives in `manager`
    /// or in a group beneath it) and that the caller is still listed in
    /// `manager`. Any foreign process is a refusal, never a warning.
    ///
    /// # Errors
    /// [`CgroupError::Topology`] when either condition fails; I/O.
    pub fn confirm_exclusive(&self) -> Result<(), CgroupError> {
        if !read(&self.service, "cgroup.procs")?.trim().is_empty() {
            return Err(CgroupError::Topology(
                "service has processes outside manager",
            ));
        }
        let own = std::process::id().to_string();
        if !read(&self.manager, "cgroup.procs")?
            .lines()
            .any(|pid| pid == own)
        {
            return Err(CgroupError::Topology(
                "caller is not in the manager subgroup",
            ));
        }
        Ok(())
    }

    /// Test fixture: a delegation over arbitrary directories, without any of
    /// the checks of [`Self::probe`]. Never part of a shipped build.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn fixture(service: File, manager: File) -> Self {
        Self { service, manager }
    }
}

/// The unified-hierarchy (`0::`) path of the calling process, exactly as the
/// kernel prints it in `/proc/self/cgroup`. It names the caller's own group
/// whatever the topology; [`ServiceDelegation::probe`] is the delegated check.
///
/// # Errors
/// [`CgroupError::Topology`] for a missing, ambiguous, or non-canonical
/// unified membership; [`CgroupError::Bound`]; I/O.
pub fn own_path() -> Result<PathBuf, CgroupError> {
    let membership = read_membership("/proc/self/cgroup")?;
    Ok(unified_path(&membership)?.to_path_buf())
}

/// The unified hierarchy root, verified to be cgroup2.
fn hierarchy() -> Result<File, CgroupError> {
    let root = File::open("/sys/fs/cgroup")?;
    if rustix::fs::fstatfs(&root)?.f_type as u32 != CGROUP2_MAGIC {
        return Err(CgroupError::Topology(
            "unified cgroup2 hierarchy unavailable",
        ));
    }
    Ok(root)
}

/// Opens `path` (already canonical) beneath `root`, one no-follow component
/// at a time.
fn walk(root: &File, path: &Path) -> Result<File, CgroupError> {
    let mut current = root.try_clone()?;
    for component in path.components() {
        if let Component::Normal(name) = component {
            current = directory(&current, name)?;
        }
    }
    Ok(current)
}

/// A bounded `/proc/<pid>/cgroup` file.
fn read_membership(path: &str) -> Result<String, CgroupError> {
    let mut membership = String::new();
    File::open(path)?
        .take(INTERFACE_BYTES as u64 + 1)
        .read_to_string(&mut membership)?;
    if membership.len() > INTERFACE_BYTES {
        return Err(CgroupError::Bound("cgroup membership size"));
    }
    Ok(membership)
}

/// The single unified (`0::`) path of a membership file, in canonical form.
fn unified_path(membership: &str) -> Result<&Path, CgroupError> {
    let mut paths = membership
        .lines()
        .filter_map(|line| line.strip_prefix("0::"));
    let path = paths
        .next()
        .ok_or(CgroupError::Topology("unified cgroup membership missing"))?;
    if paths.next().is_some() {
        return Err(CgroupError::Topology("ambiguous cgroup membership"));
    }
    canonical(path)
}

/// An absolute unified-hierarchy path exactly as the kernel prints it.
/// `Path::components` silently drops `.` and repeated or trailing `/`; the
/// kernel never prints them, so the raw text must already be canonical.
fn canonical(raw: &str) -> Result<&Path, CgroupError> {
    let canonical = raw.strip_prefix('/').is_some_and(|rest| {
        rest.split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
    });
    if !canonical {
        return Err(CgroupError::Topology("invalid cgroup path"));
    }
    Ok(Path::new(raw))
}

/// The service cgroup of a delegated manager: the parent of the unified
/// (`0::`) membership path, which must end in `<unit>.service/manager`.
fn service_parent(membership: &str) -> Result<&Path, CgroupError> {
    let path = unified_path(membership)?;
    if path.file_name().and_then(|name| name.to_str()) != Some("manager") {
        return Err(CgroupError::Topology(
            "own cgroup is not DelegateSubgroup=manager",
        ));
    }
    let service = path
        .parent()
        .ok_or(CgroupError::Topology("service parent missing"))?;
    let unit = service.file_name().and_then(|name| name.to_str());
    if !unit.is_some_and(|unit| unit.len() > ".service".len() && unit.ends_with(".service")) {
        return Err(CgroupError::Topology(
            "own immediate parent is not a service",
        ));
    }
    Ok(service)
}

/// The group `membership` (a `/proc/<pid>/cgroup` file) places the process
/// in directly, provided its last component is exactly `name`.
fn member_path<'a>(membership: &'a str, name: &str) -> Result<&'a Path, CgroupError> {
    let path = unified_path(membership)?;
    if path.file_name().and_then(|leaf| leaf.to_str()) != Some(name) {
        return Err(CgroupError::Membership);
    }
    Ok(path)
}

/// Kernel limits written into a new group. `None` and `false` leave the
/// kernel default; any set field requires its controller on the service.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GroupLimits {
    /// `memory.max` in bytes.
    pub memory_max: Option<u64>,
    /// `memory.swap.max` in bytes.
    pub swap_max: Option<u64>,
    /// `pids.max`.
    pub pids_max: Option<u32>,
    /// `memory.oom.group`: an OOM kill takes the whole group.
    pub oom_group: bool,
}

impl GroupLimits {
    fn controllers(&self) -> Vec<&'static str> {
        let mut wanted = Vec::new();
        if self.memory_max.is_some() || self.swap_max.is_some() || self.oom_group {
            wanted.push("memory");
        }
        if self.pids_max.is_some() {
            wanted.push("pids");
        }
        wanted
    }

    fn apply(&self, group: &File) -> Result<(), CgroupError> {
        if let Some(bytes) = self.memory_max {
            write(group, "memory.max", bytes.to_string().as_bytes())?;
        }
        if let Some(bytes) = self.swap_max {
            write(group, "memory.swap.max", bytes.to_string().as_bytes())?;
        }
        if let Some(count) = self.pids_max {
            write(group, "pids.max", count.to_string().as_bytes())?;
        }
        if self.oom_group {
            write(group, "memory.oom.group", b"1")?;
        }
        Ok(())
    }
}

/// An exclusive cgroup this process created, held by descriptor together with
/// its parent and the device/inode it was created with.
#[derive(Debug)]
pub struct Group {
    parent: File,
    directory: File,
    name: String,
    identity: (u64, u64),
    removed: bool,
    /// A [`Group::fixture`] over a plain directory: its stand-in interface
    /// files are the test's own and go before `rmdir`.
    #[cfg(feature = "test-support")]
    fixture: bool,
}

impl Group {
    /// Creates `name` directly under the delegated service, enables the
    /// controllers `limits` needs in the service's subtree, and writes the
    /// limits. Refuses when the service already holds [`MAX_GROUPS`]
    /// directories. A group whose limits cannot be written is removed again
    /// (it is still empty) before the error returns.
    ///
    /// # Errors
    /// [`CgroupError::Name`] before any kernel access; [`CgroupError::Topology`]
    /// when a controller is not delegated; [`CgroupError::Bound`]; I/O errors.
    pub fn create(
        delegation: &ServiceDelegation,
        name: &str,
        limits: &GroupLimits,
    ) -> Result<Self, CgroupError> {
        Self::validate_name(name)?;
        let service = &delegation.service;
        let controllers = limits.controllers();
        if !controllers.is_empty() {
            if !missing_controllers(service, &controllers)?.is_empty() {
                return Err(CgroupError::Topology(
                    "required controllers are not delegated",
                ));
            }
            enable_controllers(service, &controllers)?;
        }
        Self::create_beneath(service, name, limits, Self::make)
    }

    /// Validates a plain bounded group name without accessing the hierarchy.
    ///
    /// # Errors
    /// [`CgroupError::Name`] for a name that cannot be used in a delegated group.
    pub fn validate_name(name: &str) -> Result<(), CgroupError> {
        if valid_name(name) {
            Ok(())
        } else {
            Err(CgroupError::Name)
        }
    }

    /// Opens an existing group directly beneath the held delegated service.
    ///
    /// # Errors
    /// [`CgroupError::Name`] before kernel access; I/O, including a symlink
    /// under that name.
    pub fn open_delegated(delegation: &ServiceDelegation, name: &str) -> Result<Self, CgroupError> {
        Self::validate_name(name)?;
        Self::pin(delegation.service.try_clone()?, name)
    }

    /// Creates a limited child of this group. Passes required controllers down
    /// from the held parent if needed, then from this group to the child.
    /// The count bound and cleanup of an unready child match [`Self::create`].
    ///
    /// # Errors
    /// [`CgroupError::Name`] before kernel access; [`CgroupError::Topology`] if
    /// a required controller is unavailable; [`CgroupError::Bound`],
    /// [`CgroupError::Populated`], malformed interfaces or I/O errors.
    pub fn create_child(&self, name: &str, limits: &GroupLimits) -> Result<Self, CgroupError> {
        self.create_child_with(name, limits, Self::make)
    }

    fn create_child_with(
        &self,
        name: &str,
        limits: &GroupLimits,
        make: impl FnOnce(File, &str) -> Result<Self, CgroupError>,
    ) -> Result<Self, CgroupError> {
        Self::validate_name(name)?;
        let controllers = limits.controllers();
        if !controllers.is_empty() {
            let missing = missing_controllers(&self.directory, &controllers)?;
            if !missing.is_empty() {
                if !missing_controllers(&self.parent, &missing)?.is_empty() {
                    return Err(CgroupError::Topology(
                        "required controllers are not delegated to the parent",
                    ));
                }
                // The kernel makes the controllers available to this group
                // as part of the parent write.
                enable_controllers(&self.parent, &missing)?;
            }
            enable_controllers(&self.directory, &controllers)?;
        }
        Self::create_beneath(&self.directory, name, limits, make)
    }

    fn create_beneath(
        parent: &File,
        name: &str,
        limits: &GroupLimits,
        make: impl FnOnce(File, &str) -> Result<Self, CgroupError>,
    ) -> Result<Self, CgroupError> {
        subdirectories(parent, MAX_GROUPS - 1)?;
        let mut group = make(parent.try_clone()?, name)?;
        let ready = limits.apply(&group.directory).and_then(|()| {
            if group.populated()? {
                Err(CgroupError::Populated)
            } else {
                Ok(())
            }
        });
        if let Err(error) = ready {
            // Never admitted anything: only a verified empty group is removed.
            let _ = group.remove_empty();
            return Err(error);
        }
        Ok(group)
    }

    /// Opens an existing group by its absolute unified-hierarchy path, in the
    /// canonical form the kernel prints in `/proc/<pid>/cgroup`. The group may
    /// be owned by someone else (a transient systemd scope); whether to
    /// [`Self::kill`] or [`Self::remove_empty`] it stays the caller's decision.
    ///
    /// # Errors
    /// [`CgroupError::Topology`] for a non-canonical path, the hierarchy root,
    /// or a hierarchy that is not cgroup2; `CgroupError::Io` with
    /// [`io::ErrorKind::NotFound`] when the group does not exist; other I/O,
    /// including a symlink anywhere on the path.
    pub fn open(path: &str) -> Result<Self, CgroupError> {
        Self::open_beneath(&hierarchy()?, canonical(path)?)
    }

    /// Opens the group that process `pid` is a direct member of, provided its
    /// last path component is exactly `name` (a suffix or an ancestor match
    /// is not enough), and confirms the membership through the held group.
    ///
    /// # Errors
    /// [`CgroupError::Membership`] when the leaf differs or `pid` is not a
    /// direct member; [`CgroupError::Topology`] for an ambiguous or
    /// non-canonical membership file; I/O (also when `pid` does not exist).
    pub fn of_member(pid: u32, name: &str) -> Result<Self, CgroupError> {
        let membership = read_membership(&format!("/proc/{pid}/cgroup"))?;
        let path = member_path(&membership, name)?;
        let group = Self::open_beneath(&hierarchy()?, path)?;
        group.confirm_member(pid)?;
        Ok(group)
    }

    /// `path` is canonical; its parent is walked and its leaf pinned.
    fn open_beneath(root: &File, path: &Path) -> Result<Self, CgroupError> {
        let (Some(parent), Some(name)) = (
            path.parent(),
            path.file_name().and_then(|name| name.to_str()),
        ) else {
            return Err(CgroupError::Topology("cgroup path names no group"));
        };
        Self::pin(walk(root, parent)?, name)
    }

    /// Test fixture: the existing directory `name` under `parent`, pinned like
    /// a created group. Never part of a shipped build.
    ///
    /// # Errors
    /// I/O when `name` is not a directory reachable without following links.
    /// [`Self::remove_empty`] of a fixture passes the same checks and then
    /// unlinks the stand-in interface files ([`FIXTURE_INTERFACES`]) a test
    /// wrote into the group directory, which a kernel group removes itself.
    #[cfg(feature = "test-support")]
    pub fn fixture(parent: File, name: &str) -> Result<Self, CgroupError> {
        let mut group = Self::pin(parent, name)?;
        group.fixture = true;
        Ok(group)
    }

    /// The direct child group `name` of this group, pinned like
    /// [`Self::open`] pins its leaf, or `None` when no such directory exists.
    ///
    /// # Errors
    /// [`CgroupError::Name`] for a name that is not one plain path component;
    /// I/O, including a symlink under that name.
    pub fn child(&self, name: &str) -> Result<Option<Self>, CgroupError> {
        if !plain_component(name) {
            return Err(CgroupError::Name);
        }
        match Self::pin(self.directory.try_clone()?, name) {
            Ok(group) => Ok(Some(group)),
            Err(CgroupError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Whether [`Self::remove_empty`] has removed this group. A removed
    /// group accepts no new member: a later write to its `cgroup.procs` fails.
    #[must_use]
    pub fn removed(&self) -> bool {
        self.removed
    }

    /// The group's directory name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Device and inode of the group directory, pinned when it was created
    /// or opened.
    #[must_use]
    pub fn identity(&self) -> (u64, u64) {
        self.identity
    }

    /// Device and inode of the held parent directory.
    ///
    /// # Errors
    /// I/O.
    pub fn parent_identity(&self) -> Result<(u64, u64), CgroupError> {
        let stat = rustix::fs::fstat(&self.parent)?;
        Ok((stat.st_dev, stat.st_ino))
    }

    /// `mkdirat` + held no-follow descriptor + identity; the new directory is
    /// removed again if it cannot be pinned.
    fn make(parent: File, name: &str) -> Result<Self, CgroupError> {
        rustix::fs::mkdirat(&parent, name, Mode::RWXU)?;
        match pinned(&parent, name) {
            Ok((directory, identity)) => Ok(Self::held(parent, directory, name, identity)),
            Err(error) => {
                let _ = rustix::fs::unlinkat(&parent, name, AtFlags::REMOVEDIR);
                Err(error)
            }
        }
    }

    /// The existing `name` under `parent`, held with its identity.
    fn pin(parent: File, name: &str) -> Result<Self, CgroupError> {
        let (directory, identity) = pinned(&parent, name)?;
        Ok(Self::held(parent, directory, name, identity))
    }

    fn held(parent: File, directory: File, name: &str, identity: (u64, u64)) -> Self {
        Self {
            parent,
            directory,
            name: name.to_owned(),
            identity,
            removed: false,
            #[cfg(feature = "test-support")]
            fixture: false,
        }
    }

    /// Arranges for the child of `command` to enter this group between fork and
    /// exec, so it never runs a single instruction of the executed program
    /// outside the group. A failed write fails the spawn.
    ///
    /// # Errors
    /// I/O when the group's `cgroup.procs` cannot be opened.
    #[allow(
        unsafe_code,
        reason = "the child joins the group through an owned descriptor before exec"
    )]
    pub fn admit_on_exec(&self, command: &mut Command) -> Result<(), CgroupError> {
        let procs = interface(&self.directory, "cgroup.procs", OFlags::WRONLY)?;
        // SAFETY: `procs` is an owned descriptor moved into the closure, so it is
        // open in the forked child. After fork the closure only calls write(2)
        // with a static byte slice and builds `io::Error` from an errno (no
        // allocation); no allocator, lock, or other async-signal-unsafe call is
        // used. Writing "0" moves the calling (child) process.
        unsafe {
            command.pre_exec(move || {
                let written = rustix::io::write(&procs, b"0").map_err(io::Error::from)?;
                if written != 1 {
                    return Err(io::Error::from_raw_os_error(
                        rustix::io::Errno::IO.raw_os_error(),
                    ));
                }
                Ok(())
            });
        }
        Ok(())
    }

    /// Moves the already running process `pid` into this group and confirms
    /// it is a direct member ([`Self::confirm_member`]). The caller must keep
    /// `pid` from being reused (an unreaped child); a process that must never
    /// run outside the group enters it with [`Self::admit_on_exec`] instead.
    ///
    /// # Errors
    /// [`CgroupError::IdentityChanged`], [`CgroupError::Membership`], I/O.
    pub fn admit(&self, pid: u32) -> Result<(), CgroupError> {
        write(
            &self.directory,
            "cgroup.procs",
            format!("{pid}\n").as_bytes(),
        )?;
        self.confirm_member(pid)
    }

    /// Rewrites the limits of this held group: writes only the fields `limits`
    /// sets, through the same writes as at creation, and enables no
    /// controllers (the ones a limit needs were enabled when it was created).
    ///
    /// # Errors
    /// I/O, including a limit whose controller the group does not have.
    pub fn update_limits(&self, limits: &GroupLimits) -> Result<(), CgroupError> {
        limits.apply(&self.directory)
    }

    /// Every process listed in this group and in its descendant groups
    /// (`cgroup.procs`, recursively), each group read through a held no-follow
    /// descriptor. A threaded group is refused: its `cgroup.procs` does not
    /// list every process of the subtree's threads.
    ///
    /// # Errors
    /// [`CgroupError::Bound`] past `max_groups` groups (this one included) or
    /// `max_processes` listed processes; [`CgroupError::Topology`] for a
    /// group that is not a plain domain; [`CgroupError::Malformed`]; I/O.
    pub fn processes(
        &self,
        max_groups: usize,
        max_processes: usize,
    ) -> Result<Vec<u32>, CgroupError> {
        let mut pending = vec![self.directory.try_clone()?];
        let mut visited = 0;
        let mut processes = Vec::new();
        while let Some(group) = pending.pop() {
            visited += 1;
            if visited > max_groups {
                return Err(CgroupError::Bound("group count"));
            }
            if read(&group, "cgroup.type")?.trim() != "domain" {
                return Err(CgroupError::Topology("threaded group in census"));
            }
            for pid in read(&group, "cgroup.procs")?.lines() {
                processes.push(
                    pid.parse()
                        .map_err(|_| CgroupError::Malformed("cgroup.procs entry"))?,
                );
                if processes.len() > max_processes {
                    return Err(CgroupError::Bound("process count"));
                }
            }
            let room = max_groups.saturating_sub(visited + pending.len());
            for name in subdirectories(&group, room)? {
                pending.push(directory(&group, name.as_c_str())?);
            }
        }
        Ok(processes)
    }

    /// Confirms that the directory under the group's name is still this group
    /// and that `pid` is a direct member.
    ///
    /// # Errors
    /// [`CgroupError::IdentityChanged`], [`CgroupError::Membership`], I/O.
    pub fn confirm_member(&self, pid: u32) -> Result<(), CgroupError> {
        self.check_identity()?;
        let pid = pid.to_string();
        if !read(&self.directory, "cgroup.procs")?
            .lines()
            .any(|member| member == pid)
        {
            return Err(CgroupError::Membership);
        }
        Ok(())
    }

    /// Opens one of the group's interface files read-only (for example
    /// `memory.events`) for polling.
    ///
    /// # Errors
    /// [`CgroupError::Malformed`] for a name that is not a plain file name; I/O.
    pub fn open_read(&self, name: &str) -> Result<File, CgroupError> {
        if !plain_component(name) {
            return Err(CgroupError::Malformed("interface name"));
        }
        interface(&self.directory, name, OFlags::RDONLY)
    }

    /// Whether the group or any descendant contains processes, from the strict
    /// `populated` field of `cgroup.events`.
    ///
    /// # Errors
    /// [`CgroupError::Malformed`] when the field is missing, duplicated, or not
    /// `0`/`1`; I/O.
    pub fn populated(&self) -> Result<bool, CgroupError> {
        populated(&read(&self.directory, "cgroup.events")?)
    }

    /// Kills every process in the group and its descendants (`cgroup.kill`).
    /// Extinction is asynchronous: wait for [`Self::populated`] to turn false.
    ///
    /// # Errors
    /// I/O.
    pub fn kill(&self) -> Result<(), CgroupError> {
        write(&self.directory, "cgroup.kill", b"1")
    }

    /// Waits until neither the group nor any descendant holds a process; `false`
    /// when that has not happened by `deadline`. The kernel wakes the wait at each
    /// change of `cgroup.events`.
    ///
    /// # Errors
    /// [`CgroupError::Malformed`] as [`Self::populated`]; I/O.
    pub fn wait_empty(&self, deadline: Instant) -> Result<bool, CgroupError> {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        let events = interface(&self.directory, "cgroup.events", OFlags::RDONLY)?;
        loop {
            // The read comes first: it also arms the next wake.
            let mut text = [0; 512];
            let length = match rustix::io::pread(&events, &mut text, 0) {
                Ok(length) => length,
                // Whoever owns the group, as the user manager its scope, removed it,
                // which only an empty group allows.
                Err(rustix::io::Errno::NODEV) => return Ok(true),
                Err(error) => return Err(error.into()),
            };
            let text = std::str::from_utf8(&text[..length])
                .map_err(|_| CgroupError::Malformed("cgroup.events"))?;
            if !populated(text)? {
                return Ok(true);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            // A plain file of a fixture tells of no change.
            #[cfg(feature = "test-support")]
            let remaining = if self.fixture {
                remaining.min(std::time::Duration::from_millis(5))
            } else {
                remaining
            };
            let timeout =
                Timespec::try_from(remaining).map_err(|_| CgroupError::Bound("time to wait"))?;
            match poll(&mut [PollFd::new(&events, PollFlags::PRI)], Some(&timeout)) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Removes the group and its empty descendant groups. Refuses while
    /// anything in the subtree is populated or when the directory under the
    /// group's name is no longer the one created. Idempotent after success.
    ///
    /// # Errors
    /// [`CgroupError::Populated`], [`CgroupError::IdentityChanged`],
    /// [`CgroupError::Bound`], I/O.
    pub fn remove_empty(&mut self) -> Result<(), CgroupError> {
        if self.removed {
            return Ok(());
        }
        self.check_identity()?;
        remove_descendants(&self.directory, &mut MAX_GROUPS.clone(), 0)?;
        // The name is used once more, only for the directory still proven ours.
        // There is no rmdir-by-descriptor, so this re-check narrows, not closes,
        // the window; a substitute would have to be an empty group of this user.
        self.check_identity()?;
        #[cfg(feature = "test-support")]
        if self.fixture {
            for name in FIXTURE_INTERFACES {
                match rustix::fs::unlinkat(&self.directory, name, AtFlags::empty()) {
                    Ok(()) | Err(rustix::io::Errno::NOENT) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        rustix::fs::unlinkat(&self.parent, self.name.as_str(), AtFlags::REMOVEDIR)?;
        self.removed = true;
        Ok(())
    }

    fn check_identity(&self) -> Result<(), CgroupError> {
        let current = directory(&self.parent, self.name.as_str())?;
        let stat = rustix::fs::fstat(&current)?;
        if (stat.st_dev, stat.st_ino) != self.identity {
            return Err(CgroupError::IdentityChanged);
        }
        Ok(())
    }
}

fn missing_controllers<'a>(
    group: &File,
    controllers: &[&'a str],
) -> Result<Vec<&'a str>, CgroupError> {
    let available = read(group, "cgroup.controllers")?;
    Ok(controllers
        .iter()
        .copied()
        .filter(|wanted| !available.split_whitespace().any(|have| have == *wanted))
        .collect())
}

fn enable_controllers(group: &File, controllers: &[&str]) -> Result<(), CgroupError> {
    let enable: Vec<String> = controllers.iter().map(|name| format!("+{name}")).collect();
    write(group, "cgroup.subtree_control", enable.join(" ").as_bytes())
}

/// No-follow descriptor of the directory `name` under `parent` and its
/// device/inode.
fn pinned(parent: &File, name: &str) -> Result<(File, (u64, u64)), CgroupError> {
    let directory = directory(parent, name)?;
    let stat = rustix::fs::fstat(&directory)?;
    Ok((directory, (stat.st_dev, stat.st_ino)))
}

/// Stand-in interface files a test writes into a [`Group::fixture`]
/// directory; removing the fixture unlinks them before `rmdir`.
#[cfg(feature = "test-support")]
pub const FIXTURE_INTERFACES: [&str; 4] = [
    "cgroup.events",
    "cgroup.kill",
    "cgroup.procs",
    "cgroup.type",
];

/// One plain path component: not empty, not `.` or `..`, no `/`.
fn plain_component(name: &str) -> bool {
    !(name.is_empty() || name == "." || name == ".." || name.contains('/'))
}

/// A plain bounded directory name that cannot collide with a kernel interface
/// file or `manager`.
fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        && name != "manager"
        && !name.starts_with("cgroup.")
}

/// Strict `populated` from `cgroup.events`: exactly one field, `0` or `1`.
fn populated(events: &str) -> Result<bool, CgroupError> {
    let mut values = events
        .lines()
        .filter_map(|line| line.strip_prefix("populated "));
    let value = values
        .next()
        .ok_or(CgroupError::Malformed("populated field missing"))?;
    if values.next().is_some() {
        return Err(CgroupError::Malformed("duplicate populated field"));
    }
    match value {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(CgroupError::Malformed("invalid populated value")),
    }
}

// cgroup.events counts nested groups recursively, so after extinction empty
// nested directories would block removal forever. Descent and removal stay
// relative to pinned no-follow descriptors and re-check each child's inode.
fn remove_descendants(group: &File, budget: &mut usize, depth: usize) -> Result<(), CgroupError> {
    if depth > MAX_DEPTH {
        return Err(CgroupError::Bound("group depth"));
    }
    if populated(&read(group, "cgroup.events")?)? {
        return Err(CgroupError::Populated);
    }
    let names = subdirectories(group, *budget)?;
    *budget -= names.len();
    for name in names {
        let child = directory(group, name.as_c_str())?;
        let identity = rustix::fs::fstat(&child)?;
        remove_descendants(&child, budget, depth + 1)?;
        let current = rustix::fs::fstat(&directory(group, name.as_c_str())?)?;
        if (current.st_dev, current.st_ino) != (identity.st_dev, identity.st_ino) {
            return Err(CgroupError::IdentityChanged);
        }
        if populated(&read(&child, "cgroup.events")?)? {
            return Err(CgroupError::Populated);
        }
        rustix::fs::unlinkat(group, name.as_c_str(), AtFlags::REMOVEDIR)?;
    }
    Ok(())
}

/// Names of the subdirectories of `group`, read through the held descriptor.
/// More than `limit` directories is [`CgroupError::Bound`].
fn subdirectories(group: &File, limit: usize) -> Result<Vec<std::ffi::CString>, CgroupError> {
    let mut names = Vec::new();
    for entry in Dir::read_from(group)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == c"." || name == c".." {
            continue;
        }
        let kind = match entry.file_type() {
            FileType::Unknown => FileType::from_raw_mode(
                rustix::fs::statat(group, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode,
            ),
            kind => kind,
        };
        if kind != FileType::Directory {
            continue;
        }
        if names.len() >= limit {
            return Err(CgroupError::Bound("directory count"));
        }
        names.push(name.to_owned());
    }
    Ok(names)
}

fn directory(parent: &File, name: impl Arg) -> Result<File, CgroupError> {
    Ok(File::from(rustix::fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?))
}

fn interface(group: &File, name: &str, flags: OFlags) -> Result<File, CgroupError> {
    Ok(File::from(rustix::fs::openat(
        group,
        name,
        flags | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?))
}

fn read(group: &File, name: &str) -> Result<String, CgroupError> {
    let mut bytes = Vec::new();
    interface(group, name, OFlags::RDONLY)?
        .take(INTERFACE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > INTERFACE_BYTES {
        return Err(CgroupError::Bound("interface size"));
    }
    String::from_utf8(bytes).map_err(|_| CgroupError::Malformed("interface is not UTF-8"))
}

fn write(group: &File, name: &str, bytes: &[u8]) -> Result<(), CgroupError> {
    interface(group, name, OFlags::WRONLY)?.write_all(bytes)?;
    Ok(())
}

#[cfg(test)]
#[path = "cgroup_tests.rs"]
mod tests;
