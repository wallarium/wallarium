//! Locating the manager socket and publishing its stable runtime link.
//!
//! Order (the first configured source wins; there is no silent fallback):
//! 1. an explicit state directory (`--state-dir DIR`) → `DIR/manager.sock`;
//! 2. `$WLR_CONTROL_SOCKET` — an absolute socket path;
//! 3. `$RUNTIME/wallarium/manager.sock`, a symlink the manager
//!    publishes to its real socket.
//!
//! `$RUNTIME` is [`RUNTIME_DIR_ENV`]: `$XDG_RUNTIME_DIR` on Linux and other
//! Unix systems, `$TMPDIR` (the per-user `/var/folders/…` directory) on macOS.
//! On Windows the private-directory check and the link are not implemented and
//! fail with [`DiscoveryError::Unsupported`].
//!
//! The address does not depend on a manager having run: a client may take it
//! before the first start and wait for the socket there. Whether a manager
//! answers is learned by connecting ([`crate::client::ClientError::NotRunning`]).
//!
//! The link does not weaken access control: both sides check the peer UID on
//! every connection.

use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

/// Environment variable with an explicit absolute socket path.
pub const SOCKET_ENV: &str = "WLR_CONTROL_SOCKET";
/// Environment variable of the per-user runtime directory holding the link:
/// `XDG_RUNTIME_DIR`, or `TMPDIR` on macOS.
pub const RUNTIME_DIR_ENV: &str = runtime_dir_env_for(std::env::consts::OS);
/// Directory under the runtime directory holding the link.
pub const RUNTIME_DIR_NAME: &str = "wallarium";
/// File name of the socket in the state directory and of the link.
pub const SOCKET_FILE_NAME: &str = "manager.sock";

/// [`RUNTIME_DIR_ENV`] for an OS name as in [`std::env::consts::OS`]: macOS
/// has no `XDG_RUNTIME_DIR`, its per-user private directory is `$TMPDIR`.
const fn runtime_dir_env_for(os: &str) -> &'static str {
    match os.as_bytes() {
        b"macos" => "TMPDIR",
        _ => "XDG_RUNTIME_DIR",
    }
}

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// Where an endpoint came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    /// Explicit state directory.
    StateDir,
    /// `$WLR_CONTROL_SOCKET`.
    Environment,
    /// The link under the runtime directory ([`RUNTIME_DIR_ENV`]).
    RuntimeLink,
}

/// A discovered socket path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    path: PathBuf,
    source: Source,
}

impl Endpoint {
    /// The socket path to connect to (possibly a symlink).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Which source produced it.
    pub fn source(&self) -> Source {
        self.source
    }

    /// Consumes the endpoint, returning the path.
    pub fn into_path(self) -> PathBuf {
        self.path
    }
}

/// Why the socket could not be located or the link could not be published.
#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    /// No source is configured.
    #[error(
        "cannot tell where the manager socket is: ${RUNTIME_DIR_ENV} is not set. Set it, or name the manager with --state-dir or ${SOCKET_ENV}"
    )]
    NotConfigured,
    /// A configured path is relative.
    #[error("{what} must be an absolute path: {path:?}")]
    NotAbsolute {
        /// Which setting.
        what: &'static str,
        /// The value.
        path: PathBuf,
    },
    /// A directory is not a private, user-owned directory.
    #[error("{path:?} must be a directory owned by this user without group or other access")]
    NotPrivate {
        /// The directory.
        path: PathBuf,
    },
    /// A filesystem operation failed.
    #[error("{action} {path:?}")]
    Io {
        /// What was attempted.
        action: &'static str,
        /// On which path.
        path: PathBuf,
        /// The cause.
        #[source]
        source: io::Error,
    },
    /// Private directories and the link are not implemented on this platform.
    #[error("the manager socket directory is not supported on {os}")]
    Unsupported {
        /// The platform (`std::env::consts::OS`).
        os: &'static str,
    },
}

/// Locates the socket using the process environment.
///
/// # Errors
///
/// See [`discover_from`].
pub fn discover(state_dir: Option<&Path>) -> Result<Endpoint, DiscoveryError> {
    discover_from(
        state_dir,
        std::env::var_os(SOCKET_ENV),
        std::env::var_os(RUNTIME_DIR_ENV),
    )
}

/// Locates the socket from explicit inputs; empty environment values count as unset.
///
/// The state directory and the link directory must be private and owned by
/// this user once they exist; before the manager's first start they need not.
/// The socket itself is not opened.
///
/// # Errors
///
/// [`DiscoveryError::NotConfigured`] when no source is set,
/// [`DiscoveryError::NotAbsolute`] for a relative path, and
/// [`DiscoveryError::NotPrivate`] or [`DiscoveryError::Io`] when the check of
/// an existing directory fails.
pub fn discover_from(
    state_dir: Option<&Path>,
    socket_env: Option<OsString>,
    runtime_dir: Option<OsString>,
) -> Result<Endpoint, DiscoveryError> {
    if let Some(directory) = state_dir {
        absolute("--state-dir", directory)?;
        check_private_dir_if_present(directory)?;
        return Ok(Endpoint {
            path: directory.join(SOCKET_FILE_NAME),
            source: Source::StateDir,
        });
    }
    if let Some(socket) = socket_env.filter(|value| !value.is_empty()) {
        let path = PathBuf::from(socket);
        absolute(SOCKET_ENV, &path)?;
        return Ok(Endpoint {
            path,
            source: Source::Environment,
        });
    }
    if let Some(runtime) = runtime_dir.filter(|value| !value.is_empty()) {
        let runtime = PathBuf::from(runtime);
        absolute(RUNTIME_DIR_ENV, &runtime)?;
        let directory = runtime.join(RUNTIME_DIR_NAME);
        check_private_dir_if_present(&directory)?;
        return Ok(Endpoint {
            path: directory.join(SOCKET_FILE_NAME),
            source: Source::RuntimeLink,
        });
    }
    Err(DiscoveryError::NotConfigured)
}

/// Path of the stable link for a runtime directory.
pub fn runtime_link(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join(RUNTIME_DIR_NAME).join(SOCKET_FILE_NAME)
}

/// A link published by [`publish_runtime_link`].
///
/// Dropping it leaves the link in place; call [`PublishedLink::remove`] on
/// orderly shutdown.
#[derive(Debug)]
pub struct PublishedLink {
    link: PathBuf,
    target: PathBuf,
}

impl PublishedLink {
    /// The link path.
    pub fn path(&self) -> &Path {
        &self.link
    }

    /// The socket it points to.
    pub fn target(&self) -> &Path {
        &self.target
    }

    /// Removes the link only if it still points to this target.
    ///
    /// Returns whether it was removed. A link already replaced by another
    /// manager or removed is left alone.
    ///
    /// # Errors
    ///
    /// [`DiscoveryError::Io`] if reading or removing the link fails.
    pub fn remove(self) -> Result<bool, DiscoveryError> {
        match fs::read_link(&self.link) {
            Ok(current) if current == self.target => {
                fs::remove_file(&self.link).map_err(|source| DiscoveryError::Io {
                    action: "removing manager link",
                    path: self.link.clone(),
                    source,
                })?;
                Ok(true)
            }
            Ok(_) => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(source) => Err(DiscoveryError::Io {
                action: "reading manager link",
                path: self.link,
                source,
            }),
        }
    }
}

/// Atomically points `$runtime_dir/wallarium/manager.sock` at `target`.
///
/// Creates the link directory with mode 0700 if missing and refuses one that
/// is not private and user-owned. The link is created under a temporary name
/// and renamed over the old one, so clients never see a missing link while
/// it is replaced.
///
/// # Errors
///
/// [`DiscoveryError::NotAbsolute`] for relative paths,
/// [`DiscoveryError::NotPrivate`] for an unsafe directory, and
/// [`DiscoveryError::Io`] if creating the link fails.
pub fn publish_runtime_link(
    runtime_dir: &Path,
    target: &Path,
) -> Result<PublishedLink, DiscoveryError> {
    absolute(RUNTIME_DIR_ENV, runtime_dir)?;
    absolute("manager socket", target)?;
    let directory = runtime_dir.join(RUNTIME_DIR_NAME);
    match platform::create_private_dir(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(source) => {
            return Err(DiscoveryError::Io {
                action: "creating manager link directory",
                path: directory,
                source,
            });
        }
    }
    check_private_dir(&directory)?;
    let link = directory.join(SOCKET_FILE_NAME);
    let serial = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let temporary = directory.join(format!(
        ".{SOCKET_FILE_NAME}.{}.{serial}.tmp",
        std::process::id()
    ));
    platform::symlink(target, &temporary).map_err(|source| DiscoveryError::Io {
        action: "creating temporary manager link",
        path: temporary.clone(),
        source,
    })?;
    if let Err(source) = fs::rename(&temporary, &link) {
        // Best effort: the temporary link is ours and useless after a failed rename.
        let _ = fs::remove_file(&temporary);
        return Err(DiscoveryError::Io {
            action: "replacing manager link",
            path: link,
            source,
        });
    }
    Ok(PublishedLink {
        link,
        target: target.to_owned(),
    })
}

fn absolute(what: &'static str, path: &Path) -> Result<(), DiscoveryError> {
    if path.is_absolute() {
        Ok(())
    } else {
        Err(DiscoveryError::NotAbsolute {
            what,
            path: path.to_owned(),
        })
    }
}

/// [`check_private_dir`] for a client: the manager creates the directory, so a
/// missing one only means that none has started yet.
fn check_private_dir_if_present(path: &Path) -> Result<(), DiscoveryError> {
    match check_private_dir(path) {
        Err(DiscoveryError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            Ok(())
        }
        checked => checked,
    }
}

/// The directory itself (not a symlink to it) is owned by the effective user
/// and has no group or other permissions.
fn check_private_dir(path: &Path) -> Result<(), DiscoveryError> {
    let metadata = fs::symlink_metadata(path).map_err(|source| DiscoveryError::Io {
        action: "checking manager directory",
        path: path.to_owned(),
        source,
    })?;
    if platform::is_private_dir(&metadata)? {
        Ok(())
    } else {
        Err(DiscoveryError::NotPrivate {
            path: path.to_owned(),
        })
    }
}

#[cfg(unix)]
mod platform {
    use std::{
        fs, io,
        os::unix::fs::{DirBuilderExt, MetadataExt},
        path::Path,
    };

    use super::DiscoveryError;

    pub(super) fn is_private_dir(metadata: &fs::Metadata) -> Result<bool, DiscoveryError> {
        Ok(metadata.is_dir()
            && metadata.uid() == rustix::process::geteuid().as_raw()
            && metadata.mode() & 0o077 == 0)
    }

    pub(super) fn create_private_dir(path: &Path) -> io::Result<()> {
        fs::DirBuilder::new().mode(0o700).create(path)
    }

    pub(super) fn symlink(target: &Path, link: &Path) -> io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }
}

/// No owner/mode model is wired up: refuse instead of treating any directory
/// as private.
#[cfg(not(unix))]
mod platform {
    use std::{fs, io, path::Path};

    use super::DiscoveryError;

    pub(super) fn is_private_dir(_metadata: &fs::Metadata) -> Result<bool, DiscoveryError> {
        Err(DiscoveryError::Unsupported {
            os: std::env::consts::OS,
        })
    }

    pub(super) fn create_private_dir(_path: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn symlink(_target: &Path, _link: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{RUNTIME_DIR_ENV, runtime_dir_env_for, runtime_link};

    #[test]
    fn runtime_dir_variable_per_platform() {
        assert_eq!(runtime_dir_env_for("linux"), "XDG_RUNTIME_DIR");
        assert_eq!(runtime_dir_env_for("freebsd"), "XDG_RUNTIME_DIR");
        assert_eq!(runtime_dir_env_for("macos"), "TMPDIR");
        assert_eq!(RUNTIME_DIR_ENV, runtime_dir_env_for(std::env::consts::OS));
    }

    /// macOS sets `$TMPDIR` with a trailing slash.
    #[test]
    fn macos_tmpdir_with_trailing_slash_gives_the_same_link_layout() {
        assert_eq!(
            runtime_link(Path::new("/var/folders/ab/c0d1/T/")),
            Path::new("/var/folders/ab/c0d1/T/wallarium/manager.sock"),
        );
    }
}
