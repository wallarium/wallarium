//! Where test directories that hold a manager Store or its intent file live.

use std::path::{Path, PathBuf};

/// The parent of such directories: in memory, like the Store of the running
/// service in `$XDG_RUNTIME_DIR`. Every write of a Store, and of the intent file
/// that the service keeps on the disk, is an fsync, which takes seconds on a busy
/// disk. Where shared memory is missing or does not serve, and on other systems
/// than Linux, it is the temporary directory.
pub(crate) fn root() -> PathBuf {
    let shared_memory = Path::new("/dev/shm");
    if serves(shared_memory) {
        shared_memory.to_owned()
    } else {
        std::env::temp_dir()
    }
}

/// Tests create files in `directory` and execute some of them. A container
/// often mounts its shared memory without the right to execute.
#[cfg(target_os = "linux")]
fn serves(directory: &Path) -> bool {
    use rustix::fs::{Access, StatVfsMountFlags, access, statvfs};
    access(directory, Access::WRITE_OK | Access::EXEC_OK).is_ok()
        && statvfs(directory).is_ok_and(|mount| !mount.f_flag.contains(StatVfsMountFlags::NOEXEC))
}

#[cfg(not(target_os = "linux"))]
fn serves(_: &Path) -> bool {
    false
}
