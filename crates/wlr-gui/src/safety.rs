//! Guards for development tools that stand in for the manager.
//!
//! A test server must never take the place of the user's live manager: its
//! socket lives in a temporary directory, never in the private runtime
//! directory the real manager and its discovery link use (decision `gui/binary-names-pid-stop`).

use std::path::{Component, Path, PathBuf};

use wlr_control::discovery::{RUNTIME_DIR_NAME, SOCKET_FILE_NAME};

/// Why a socket path is refused for a stand-in server.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UnsafeSocket {
    /// Relative paths depend on the working directory.
    #[error("socket path {0:?} must be absolute")]
    NotAbsolute(PathBuf),
    /// The path is the live manager's discovery link or inside its directory.
    #[error(
        "socket path {0:?} is in the live manager's runtime directory; use a temporary directory"
    )]
    LiveRuntimeDir(PathBuf),
}

/// Checks that `socket` is safe for a stand-in manager, given `$XDG_RUNTIME_DIR`.
///
/// # Errors
///
/// [`UnsafeSocket`] for a relative path or a path inside
/// `$XDG_RUNTIME_DIR/wallarium/` (which holds `manager.sock`).
pub fn check_stand_in_socket(
    socket: &Path,
    runtime_dir: Option<&Path>,
) -> Result<(), UnsafeSocket> {
    if !socket.is_absolute() {
        return Err(UnsafeSocket::NotAbsolute(socket.to_owned()));
    }
    let normal = normalize(socket);
    let live_name = normal
        .file_name()
        .is_some_and(|name| name == SOCKET_FILE_NAME)
        && normal
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|dir| dir == RUNTIME_DIR_NAME);
    let in_runtime = runtime_dir
        .map(|dir| normalize(&dir.join(RUNTIME_DIR_NAME)))
        .is_some_and(|live| normal.starts_with(&live));
    if live_name || in_runtime {
        return Err(UnsafeSocket::LiveRuntimeDir(socket.to_owned()));
    }
    Ok(())
}

/// Removes `.` and resolves `..` lexically (the socket may not exist yet).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_the_live_manager_paths() {
        let runtime = Path::new("/run/user/1000");
        for bad in [
            "/run/user/1000/wallarium/manager.sock",
            "/run/user/1000/wallarium/other.sock",
            "/run/user/1000/x/../wallarium/manager.sock",
            "/elsewhere/wallarium/manager.sock",
        ] {
            assert!(
                matches!(
                    check_stand_in_socket(Path::new(bad), Some(runtime)),
                    Err(UnsafeSocket::LiveRuntimeDir(_))
                ),
                "{bad}"
            );
        }
        assert!(matches!(
            check_stand_in_socket(Path::new("manager.sock"), Some(runtime)),
            Err(UnsafeSocket::NotAbsolute(_))
        ));
    }

    #[test]
    fn accepts_temporary_sockets() {
        let runtime = Path::new("/run/user/1000");
        for good in [
            "/tmp/wlr-gui-demo/manager.sock",
            "/run/user/1000/wlr-test/manager.sock",
        ] {
            assert_eq!(
                check_stand_in_socket(Path::new(good), Some(runtime)),
                Ok(()),
                "{good}"
            );
        }
        assert_eq!(
            check_stand_in_socket(Path::new("/tmp/x.sock"), None),
            Ok(())
        );
    }
}
