//! One trusted worker executable/inode policy shared by App-owned CPU workers.

use std::{
    fs::File,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use anyhow::{Result, ensure};

/// The spawn path (a process-fd path on Linux) is valid only while this exact
/// executable File is held.
#[derive(Debug)]
pub(crate) struct Executable {
    file: File,
    executable: PathBuf,
}

impl Executable {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        ensure!(path.is_absolute(), "trusted worker path must be absolute");
        let mut file = File::from(rustix::fs::open(
            path,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::NONBLOCK
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )?);
        let info = file.metadata()?;
        ensure!(
            info.is_file(),
            "trusted worker must be a regular executable"
        );
        ensure!(
            info.uid() == 0 || info.uid() == rustix::process::geteuid().as_raw(),
            "trusted worker must belong to root or the current user"
        );
        ensure!(
            info.mode() & 0o111 != 0 && info.mode() & 0o6022 == 0,
            "trusted worker must be executable without set-id or group/world write permission"
        );
        let mut magic = [0; 4];
        file.read_exact(&mut magic)?;
        ensure!(
            crate::process_supervisor::native_executable_magic(magic),
            "trusted worker must be an explicit trusted native executable"
        );
        let executable = crate::process_supervisor::worker_exec_path(path, &file)?;
        Ok(Self { file, executable })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.executable
    }

    /// Another handle on the pinned file, for reading the exact bytes that
    /// run (positioned reads; the shared offset is not used).
    pub(crate) fn pinned(&self) -> std::io::Result<File> {
        self.file.try_clone()
    }
}
