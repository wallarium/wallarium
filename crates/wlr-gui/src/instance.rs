//! Single-instance activation of the picker window.
//!
//! The first GUI process takes an exclusive lock on `gui.lock` and listens on
//! `gui.sock` in the private runtime directory
//! (`$XDG_RUNTIME_DIR/wallarium/`, `$TMPDIR/…` on macOS, as the
//! manager link: [`wlr_control::discovery::RUNTIME_DIR_ENV`]). A later launch
//! finds the lock taken, sends one JSON line with its [`Launch`] (page,
//! `--select`, `--all-monitors`, `--apply` and the activation token if it fits)
//! and exits. A forwarding failure also ends the second launch.
//! The lock identifies the primary even if a stale socket remains after a crash.
//! Both sides check that the peer runs as the same user (`SO_PEERCRED` on
//! Linux, `getpeereid` on macOS, through [`wlr_control::peer_uid`]).
//!
//! Unix only. On Windows (no named-pipe variant yet) [`acquire`] returns
//! [`AcquireError::Unavailable`] with [`io::ErrorKind::Unsupported`]. The
//! window runs without single-instance activation and logs the reason.

#[cfg(not(unix))]
use std::path::Path;
use std::{io, path::PathBuf};

use serde::{Deserialize, Serialize};

/// Lock file name inside the runtime directory.
pub const LOCK_FILE: &str = "gui.lock";
/// Socket file name inside the runtime directory.
pub const SOCKET_FILE: &str = "gui.sock";
/// Longest activation message in bytes, including the terminating newline.
#[cfg(unix)]
const MAX_MESSAGE_BYTES: u64 = 4096;

/// Which page a launch asks for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Page {
    /// Wallpaper catalog.
    #[default]
    Catalog,
    /// Per-monitor settings.
    Monitors,
    /// Application settings.
    Settings,
}

impl Page {
    /// Wire and command-line spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Catalog => "catalog",
            Self::Monitors => "monitors",
            Self::Settings => "settings",
        }
    }
}

impl std::str::FromStr for Page {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "catalog" => Ok(Self::Catalog),
            "monitors" => Ok(Self::Monitors),
            "settings" => Ok(Self::Settings),
            other => Err(format!(
                "unknown page {other:?} (expected catalog, monitors or settings)"
            )),
        }
    }
}

/// What a launch asks the window to do. A second launch forwards the request to
/// the running window, omitting its token if needed to fit the message limit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Launch {
    /// Page to show (`--page`).
    pub page: Page,
    /// Select the first wallpaper whose title contains this text (`--select`).
    pub select: Option<String>,
    /// Target every connected monitor (`--all-monitors`).
    pub all_monitors: bool,
    /// Apply the selected wallpaper once the engine has checked it (`--apply`).
    pub apply: bool,
    /// The second launch's xdg-activation token, used by the first instance to raise its window.
    // Require the field on the wire even when the sender has no token.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub activation_token: Option<String>,
}

/// The private runtime directory shared with the manager link.
pub fn runtime_dir() -> Option<PathBuf> {
    std::env::var_os(wlr_control::discovery::RUNTIME_DIR_ENV)
        .filter(|dir| !dir.is_empty())
        .map(|dir| PathBuf::from(dir).join(wlr_control::discovery::RUNTIME_DIR_NAME))
}

/// Outcome of [`acquire`].
#[derive(Debug)]
pub enum Instance {
    /// This process is the first: it owns the lock and the listener.
    Primary(Primary),
    /// Another instance was asked to show the page; this process should exit.
    Forwarded,
}

/// Failure to acquire single-instance activation.
#[derive(Debug, thiserror::Error)]
pub enum AcquireError {
    /// Single-instance activation is unavailable, so the picker can open a window.
    #[error(transparent)]
    Unavailable(#[from] io::Error),
    /// Another instance holds the lock, so this launch must exit.
    #[error("could not forward the launch to the running picker")]
    ForwardFailed(#[source] io::Error),
}

#[cfg(unix)]
pub use unix::{Primary, acquire};

#[cfg(unix)]
mod unix {
    use std::{
        fs::{self, DirBuilder, File, OpenOptions},
        io::{self, BufRead, BufReader, Read, Write},
        os::unix::{
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
        path::Path,
        thread,
        time::{Duration, Instant},
    };

    use rustix::fs::{FlockOperation, flock};

    use super::{AcquireError, Instance, LOCK_FILE, Launch, MAX_MESSAGE_BYTES, SOCKET_FILE};

    /// How long a second launch waits for the first one to start listening.
    const FORWARD_WAIT: Duration = Duration::from_secs(3);

    /// The first instance: holds the lock for its lifetime.
    #[derive(Debug)]
    pub struct Primary {
        _lock: File,
        listener: UnixListener,
    }

    impl Primary {
        /// Serves activation requests on a background thread, calling
        /// `on_launch` for each valid request from this user.
        ///
        /// # Errors
        ///
        /// If the thread cannot be spawned.
        pub fn serve(self, on_launch: impl Fn(Launch) + Send + 'static) -> io::Result<()> {
            let Self { _lock, listener } = self;
            thread::Builder::new()
                .name("wlr-gui-instance".into())
                .spawn(move || {
                    let _lock = _lock;
                    for stream in listener.incoming().flatten() {
                        if let Some(launch) = read_request(&stream) {
                            on_launch(launch);
                        }
                    }
                })?;
            Ok(())
        }
    }

    /// The peer runs as this user; an unknown peer UID counts as foreign.
    fn same_user(stream: &UnixStream) -> bool {
        wlr_control::peer_uid(stream).is_ok_and(|uid| uid == rustix::process::geteuid().as_raw())
    }

    fn read_request(stream: &UnixStream) -> Option<Launch> {
        if !same_user(stream) {
            return None;
        }
        stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
        let mut line = String::new();
        BufReader::new(stream.take(MAX_MESSAGE_BYTES))
            .read_line(&mut line)
            .ok()?;
        serde_json::from_str(line.trim_end()).ok()
    }

    /// Becomes the primary instance or forwards `launch` to the running one.
    ///
    /// `dir` is created private (0700) if missing; an existing directory must
    /// belong to this user and not be accessible to others.
    ///
    /// # Errors
    ///
    /// Returns [`AcquireError::Unavailable`] if the directory is unsafe or the
    /// primary cannot be established, or [`AcquireError::ForwardFailed`] if
    /// another instance holds the lock and forwarding fails.
    pub fn acquire(dir: &Path, launch: &Launch) -> Result<Instance, AcquireError> {
        ensure_private_dir(dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(dir.join(LOCK_FILE))?;
        let socket = dir.join(SOCKET_FILE);
        match flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {
                match fs::remove_file(&socket) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => {
                        return Err(AcquireError::Unavailable(error));
                    }
                    _ => {}
                }
                let listener = UnixListener::bind(&socket)?;
                fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
                Ok(Instance::Primary(Primary {
                    _lock: lock,
                    listener,
                }))
            }
            Err(rustix::io::Errno::WOULDBLOCK) => {
                forward(&socket, launch).map_err(AcquireError::ForwardFailed)?;
                Ok(Instance::Forwarded)
            }
            Err(errno) => Err(AcquireError::Unavailable(errno.into())),
        }
    }

    /// Sends `launch` as one JSON line to the primary, waiting for it to
    /// start listening.
    fn forward(socket: &Path, launch: &Launch) -> io::Result<()> {
        let mut message = serde_json::to_vec(launch).map_err(io::Error::other)?;
        // Reserve one byte for the newline.
        if message.len() as u64 >= MAX_MESSAGE_BYTES
            && let Some(token) = &launch.activation_token
        {
            eprintln!(
                "wallarium-picker: dropped {}-byte activation token because the launch request exceeds {MAX_MESSAGE_BYTES} bytes",
                token.len()
            );
            message = serde_json::to_vec(&Launch {
                activation_token: None,
                ..launch.clone()
            })
            .map_err(io::Error::other)?;
        }
        if message.len() as u64 >= MAX_MESSAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("the launch request is longer than {MAX_MESSAGE_BYTES} bytes"),
            ));
        }
        message.push(b'\n');
        let deadline = Instant::now() + FORWARD_WAIT;
        loop {
            match UnixStream::connect(socket) {
                Ok(mut stream) => {
                    if !same_user(&stream) {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "the GUI socket belongs to another user",
                        ));
                    }
                    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
                    return stream.write_all(&message);
                }
                Err(error) if Instant::now() >= deadline => return Err(error),
                Err(_) => thread::sleep(Duration::from_millis(50)),
            }
        }
    }

    fn ensure_private_dir(dir: &Path) -> io::Result<()> {
        match DirBuilder::new().recursive(true).mode(0o700).create(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let metadata = fs::symlink_metadata(dir)?;
        if !metadata.is_dir()
            || metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.mode() & 0o077 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "runtime directory {} must be a directory owned by this user with mode 0700",
                    dir.display()
                ),
            ));
        }
        Ok(())
    }
}

/// Never constructed on this platform: [`acquire`] has no primary to return.
#[cfg(not(unix))]
#[derive(Debug)]
pub enum Primary {}

#[cfg(not(unix))]
impl Primary {
    /// Unreachable: no value of this type exists.
    ///
    /// # Errors
    ///
    /// Never.
    pub fn serve(self, _on_launch: impl Fn(Launch) + Send + 'static) -> std::io::Result<()> {
        match self {}
    }
}

/// Single-instance activation needs a named pipe with a SID check on Windows.
///
/// # Errors
///
/// Always [`AcquireError::Unavailable`] with [`io::ErrorKind::Unsupported`].
#[cfg(not(unix))]
pub fn acquire(_dir: &Path, _launch: &Launch) -> Result<Instance, AcquireError> {
    Err(AcquireError::Unavailable(io::Error::new(
        io::ErrorKind::Unsupported,
        UNSUPPORTED_REASON,
    )))
}

/// Why [`acquire`] refuses on this platform.
#[cfg(not(unix))]
pub const UNSUPPORTED_REASON: &str = "single-instance activation is implemented for Linux and macOS \
     (lock + Unix socket); on this OS every launch opens its own window";

#[cfg(all(test, unix))]
mod tests {
    use std::{os::unix::fs::PermissionsExt, path::Path, sync::mpsc, time::Duration};

    use super::*;
    use crate::test_support::TempDir;

    fn serve_primary(dir: &Path) -> mpsc::Receiver<Launch> {
        let Instance::Primary(primary) = acquire(dir, &Launch::default()).expect("first") else {
            panic!("first launch must be primary");
        };
        let (tx, rx) = mpsc::channel();
        primary
            .serve(move |launch| tx.send(launch).expect("send"))
            .expect("serve");
        rx
    }

    #[test]
    fn second_launch_forwards_the_whole_request() {
        let root = TempDir::new();
        let dir = root.path().join("rt");
        let Instance::Primary(primary) = acquire(&dir, &Launch::default()).expect("first") else {
            panic!("first launch must be primary");
        };
        let (tx, rx) = mpsc::channel();
        primary
            .serve(move |launch| tx.send(launch).expect("send"))
            .expect("serve");
        // Live report: `--select` and `--all-monitors` of a second launch were lost.
        let launch = Launch {
            page: Page::Monitors,
            select: Some("Forest «snow»\nline two".into()),
            all_monitors: true,
            apply: true,
            activation_token: Some("launcher-token".into()),
        };
        assert!(matches!(
            acquire(&dir, &launch).expect("second"),
            Instance::Forwarded
        ));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).expect("launch"),
            launch
        );
        let page_only = Launch {
            page: Page::Settings,
            ..Launch::default()
        };
        assert!(matches!(
            acquire(&dir, &page_only).expect("third"),
            Instance::Forwarded
        ));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).expect("launch"),
            page_only
        );
        let mode = std::fs::metadata(&dir).expect("dir").permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    fn assert_forwards_without_token(launch: Launch) {
        let root = TempDir::new();
        let dir = root.path().join("rt");
        let rx = serve_primary(&dir);
        assert!(matches!(
            acquire(&dir, &launch).expect("second"),
            Instance::Forwarded
        ));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).expect("launch"),
            Launch {
                activation_token: None,
                ..launch
            }
        );
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
    }

    #[test]
    fn second_launch_with_an_oversized_token_still_forwards_settings() {
        assert_forwards_without_token(Launch {
            page: Page::Settings,
            activation_token: Some("t".repeat(5000)),
            ..Launch::default()
        });
    }

    #[test]
    fn second_launch_drops_a_token_to_fit_a_long_selection() {
        let mut launch = Launch {
            select: Some(String::new()),
            ..Launch::default()
        };
        // Fill the entire message budget, including the newline, with no token.
        let overhead = serde_json::to_vec(&launch).expect("json").len() + 1;
        launch.select = Some("s".repeat(MAX_MESSAGE_BYTES as usize - overhead));
        launch.activation_token = Some("t".repeat(500));
        assert_forwards_without_token(launch);
    }

    #[test]
    fn launch_wire_format_is_one_json_line() {
        let wire = serde_json::to_string(&Launch {
            page: Page::Monitors,
            select: Some("Aurora".into()),
            ..Launch::default()
        })
        .expect("json");
        assert_eq!(
            wire,
            r#"{"page":"monitors","select":"Aurora","all_monitors":false,"apply":false,"activation_token":null}"#
        );
        // A newer picker can add fields to its activation message.
        let expanded: Launch = serde_json::from_str(
            r#"{"page":"settings","select":null,"all_monitors":false,"apply":false,"activation_token":null,"future":1}"#,
        )
        .expect("activation with unknown field");
        assert_eq!(expanded.page, Page::Settings);
        assert_eq!(expanded.select, None);
    }

    #[test]
    fn launch_wire_format_requires_the_activation_token_field() {
        let error = serde_json::from_str::<Launch>(
            r#"{"page":"settings","select":null,"all_monitors":false,"apply":false}"#,
        )
        .expect_err("the activation token field must be present even if null");
        assert!(
            error
                .to_string()
                .contains("missing field `activation_token`")
        );
    }

    #[test]
    fn an_oversized_request_is_refused_before_sending() {
        let root = TempDir::new();
        let dir = root.path().join("rt");
        let rx = serve_primary(&dir);
        let huge = Launch {
            select: Some("x".repeat(5000)),
            ..Launch::default()
        };
        assert!(matches!(
            acquire(&dir, &huge),
            Err(AcquireError::ForwardFailed(error)) if error.kind() == io::ErrorKind::InvalidInput
        ));
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
    }

    #[test]
    fn stale_socket_does_not_block_a_new_primary() {
        let root = TempDir::new();
        let dir = root.path().join("rt");
        std::fs::create_dir(&dir).expect("mkdir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        std::fs::write(dir.join(SOCKET_FILE), b"stale").expect("stale file");
        assert!(matches!(
            acquire(&dir, &Launch::default()).expect("primary"),
            Instance::Primary(_)
        ));
    }

    #[test]
    fn refuses_a_shared_directory() {
        let root = TempDir::new();
        let dir = root.path().join("open");
        std::fs::create_dir(&dir).expect("mkdir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert!(matches!(
            acquire(&dir, &Launch::default()),
            Err(AcquireError::Unavailable(error)) if error.kind() == io::ErrorKind::PermissionDenied
        ));
    }

    #[test]
    fn pages_parse() {
        assert_eq!("settings".parse::<Page>(), Ok(Page::Settings));
        assert_eq!("catalog".parse::<Page>(), Ok(Page::Catalog));
        assert!("nope".parse::<Page>().is_err());
    }
}
