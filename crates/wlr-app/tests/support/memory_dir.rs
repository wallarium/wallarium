//! Where test directories that hold a manager Store live.

use std::path::PathBuf;

/// The parent of such directories: in memory, like the Store of the running
/// service in `$XDG_RUNTIME_DIR`. Every Store write is an fsync, which takes
/// seconds on a busy disk. Other systems than Linux have only the temporary
/// directory.
pub(crate) fn root() -> PathBuf {
    let shared_memory = std::path::Path::new("/dev/shm");
    if cfg!(target_os = "linux") && shared_memory.is_dir() {
        shared_memory.to_owned()
    } else {
        std::env::temp_dir()
    }
}
