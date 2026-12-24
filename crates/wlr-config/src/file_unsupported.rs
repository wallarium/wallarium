//! The settings file where swapping files is not written yet: every call says
//! so, and nothing is read or lost.

use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use wlr_control::socket_watch::Waker;

use crate::{
    Change,
    file_error::{ReadError, UpdateError},
};

/// The settings file at a path.
#[derive(Debug, Clone)]
pub struct SettingsFile {
    path: PathBuf,
}

impl SettingsFile {
    /// The file at `path`, which need not exist.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The same file for a caller that has less time.
    #[must_use]
    pub fn within(&self, _: Duration) -> Self {
        self.clone()
    }

    /// The path as given.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the file is there and cannot be changed.
    pub fn is_read_only(&self) -> bool {
        false
    }

    /// # Errors
    ///
    /// Always: not supported on this system.
    pub fn read(&self, _: &Waker) -> Result<Vec<u8>, ReadError> {
        Err(ReadError::Io(io::ErrorKind::Unsupported.into()))
    }

    /// # Errors
    ///
    /// Always: not supported on this system.
    pub fn update(&self, _: &str, _: &[Change], _: &Waker) -> Result<String, UpdateError> {
        Err(UpdateError::Io(io::ErrorKind::Unsupported.into()))
    }
}
