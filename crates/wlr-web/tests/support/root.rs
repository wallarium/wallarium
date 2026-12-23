//! A project directory that lives as long as the test.
use std::path::{Path, PathBuf};

/// A private directory removed when dropped.
pub struct TemporaryRoot(PathBuf);
impl TemporaryRoot {
    pub fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TemporaryRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An empty private root named after `name` and this process.
pub fn private_root(name: &str) -> TemporaryRoot {
    let root = TemporaryRoot(std::env::temp_dir().join(format!("{name}-{}", std::process::id())));
    std::fs::create_dir(root.path()).expect("private authored root");
    root
}
