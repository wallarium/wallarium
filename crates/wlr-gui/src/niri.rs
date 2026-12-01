//! Focuses a picker window through the niri 26.04 IPC socket.

use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::UnixStream,
    },
    path::Path,
    time::{Duration, Instant},
};

use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Environment variable containing the niri IPC socket path.
pub const SOCKET_ENV: &str = "NIRI_SOCKET";

// Bound reads and writes on the UI thread, including replies arriving in chunks.
const IO_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_REPLY_BYTES: usize = 4 * 1024 * 1024;

#[derive(Serialize)]
enum Request {
    Windows,
    Action(Action),
}

#[derive(Serialize)]
enum Action {
    FocusWindow { id: u64 },
}

type Reply = Result<Response, String>;

#[derive(Deserialize)]
enum Response {
    Windows(Vec<Window>),
    Handled,
}

#[derive(Deserialize)]
struct Window {
    id: u64,
    pid: Option<i32>,
    app_id: Option<String>,
}

/// Failure to focus a window through niri IPC.
#[derive(Debug, Error)]
pub enum NiriError {
    /// The socket path was relative.
    #[error("{SOCKET_ENV} must be an absolute path")]
    RelativeSocketPath,
    /// The path was not a socket or was owned by another user.
    #[error("{SOCKET_ENV} must point to a socket owned by the effective user")]
    UnownedSocket,
    /// The connected peer runs as a different user.
    #[error("niri IPC peer is owned by another user")]
    ForeignPeer,
    /// A socket operation failed.
    #[error("niri IPC {operation}: {source}")]
    Io {
        operation: &'static str,
        source: io::Error,
    },
    /// A request or reply exceeded the socket I/O deadline.
    #[error("niri IPC timed out {0}")]
    Timeout(&'static str),
    /// The reply ended before the line terminator.
    #[error("niri IPC closed before sending a complete reply line")]
    TruncatedReply,
    /// The reply exceeded the size limit.
    #[error("niri IPC reply exceeds {MAX_REPLY_BYTES} bytes")]
    ReplyTooLong,
    /// The request could not be serialized.
    #[error("encoding niri IPC request: {0}")]
    Encode(#[source] serde_json::Error),
    /// The reply could not be decoded as a supported niri IPC reply.
    #[error("decoding niri IPC reply: {0}")]
    Decode(#[source] serde_json::Error),
    /// Niri rejected the request.
    #[error("niri IPC rejected the request: {0}")]
    Rejected(String),
    /// The reply contained a different response variant than expected.
    #[error("unexpected niri IPC response, expected {0}")]
    UnexpectedResponse(&'static str),
    /// Niri listed no window for the given PID.
    #[error("niri window for PID {0} not found")]
    WindowNotFound(u32),
}

/// Focuses a window of the given process and returns its niri window ID.
///
/// If several windows share the PID, a matching application ID takes priority.
///
/// # Errors
///
/// Returns an error if the socket cannot be used, a request fails, or no window
/// belongs to `pid`.
pub fn focus_own_window(socket: &Path, pid: u32, app_id: &str) -> Result<u64, NiriError> {
    let niri_pid = i32::try_from(pid).map_err(|_| NiriError::WindowNotFound(pid))?;
    let Response::Windows(windows) = send(socket, Request::Windows)? else {
        return Err(NiriError::UnexpectedResponse("Windows"));
    };
    let window = windows
        .iter()
        .filter(|window| window.pid == Some(niri_pid))
        .min_by_key(|window| window.app_id.as_deref() != Some(app_id))
        .ok_or(NiriError::WindowNotFound(pid))?;

    let id = window.id;
    match send(socket, Request::Action(Action::FocusWindow { id }))? {
        Response::Handled => Ok(id),
        Response::Windows(_) => Err(NiriError::UnexpectedResponse("Handled")),
    }
}

fn connect_owned(path: &Path) -> Result<UnixStream, NiriError> {
    if !path.is_absolute() {
        return Err(NiriError::RelativeSocketPath);
    }
    let metadata = fs::symlink_metadata(path).map_err(|source| NiriError::Io {
        operation: "checking socket path",
        source,
    })?;
    let uid = rustix::process::geteuid().as_raw();
    if !metadata.file_type().is_socket() || metadata.uid() != uid {
        return Err(NiriError::UnownedSocket);
    }

    let connect_error = |error: rustix::io::Errno| NiriError::Io {
        operation: "connecting to socket",
        source: error.into(),
    };
    let address = SocketAddrUnix::new(path).map_err(connect_error)?;
    // A full Unix socket backlog can block connect before I/O timeouts apply.
    let fd = net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    )
    .map_err(connect_error)?;
    net::connect(&fd, &address).map_err(connect_error)?;
    let stream = UnixStream::from(fd);
    let peer_uid = wlr_control::peer_uid(&stream).map_err(|source| NiriError::Io {
        operation: "checking socket peer",
        source,
    })?;
    if peer_uid != uid {
        return Err(NiriError::ForeignPeer);
    }
    stream
        .set_nonblocking(false)
        .and_then(|()| stream.set_write_timeout(Some(IO_TIMEOUT)))
        .map_err(|source| NiriError::Io {
            operation: "configuring socket",
            source,
        })?;
    Ok(stream)
}

fn send(path: &Path, request: Request) -> Result<Response, NiriError> {
    let mut bytes = serde_json::to_vec(&request).map_err(NiriError::Encode)?;
    bytes.push(b'\n');
    let mut stream = connect_owned(path)?;
    stream
        .write_all(&bytes)
        .map_err(|error| transfer_error("writing request", error))?;

    let reader = ReplyReader {
        stream,
        deadline: Instant::now() + IO_TIMEOUT,
    };
    let mut line = String::new();
    let len = BufReader::new(reader.take((MAX_REPLY_BYTES + 1) as u64))
        .read_line(&mut line)
        .map_err(|error| transfer_error("reading reply", error))?;
    if len > MAX_REPLY_BYTES {
        return Err(NiriError::ReplyTooLong);
    }
    if !line.ends_with('\n') {
        return Err(NiriError::TruncatedReply);
    }
    let reply: Reply = serde_json::from_str(&line).map_err(NiriError::Decode)?;
    reply.map_err(NiriError::Rejected)
}

fn transfer_error(operation: &'static str, source: io::Error) -> NiriError {
    match source.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => NiriError::Timeout(operation),
        _ => NiriError::Io { operation, source },
    }
}

struct ReplyReader {
    stream: UnixStream,
    deadline: Instant,
}

impl Read for ReplyReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(remaining))?;
        self.stream.read(buffer)
    }
}

#[cfg(test)]
mod tests {
    use std::{os::unix::net::UnixListener, thread};

    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use serde_json::{Value, json};

    use super::*;
    use crate::{APP_ID, test_support::TempDir};

    const PID: u32 = 1234;

    fn fake_niri<const N: usize>(exchanges: [(Value, Value); N]) -> Result<u64, NiriError> {
        let dir = TempDir::new();
        let path = dir.path().join("niri.sock");
        let listener = UnixListener::bind(&path).expect("bind fake niri socket");
        listener.set_nonblocking(true).expect("configure listener");
        let server = thread::spawn(move || {
            for (request, reply) in exchanges {
                let mut ready = [PollFd::new(&listener, PollFlags::IN)];
                let timeout = Timespec {
                    tv_sec: 5,
                    tv_nsec: 0,
                };
                assert_eq!(poll(&mut ready, Some(&timeout)).expect("poll listener"), 1);
                let (mut stream, _) = listener.accept().expect("accept a new IPC connection");
                stream
                    .set_read_timeout(Some(IO_TIMEOUT))
                    .expect("set fake read timeout");
                stream
                    .set_write_timeout(Some(IO_TIMEOUT))
                    .expect("set fake write timeout");
                let mut line = String::new();
                BufReader::new(&stream)
                    .read_line(&mut line)
                    .expect("read request line");
                assert!(line.ends_with('\n'), "request needs a newline: {line:?}");
                let actual: Value = serde_json::from_str(&line).expect("parse request JSON");
                assert_eq!(actual, request);
                writeln!(stream, "{reply}").expect("write reply line");
            }
            listener
        });

        let result = focus_own_window(&path, PID, APP_ID);
        let listener = server.join().expect("fake niri handled all requests");
        assert!(matches!(listener.accept(), Err(err) if err.kind() == io::ErrorKind::WouldBlock));
        result
    }

    #[test]
    fn picks_the_matching_app_id_among_own_windows() {
        let result = fake_niri([
            (
                json!("Windows"),
                json!({"Ok": {"Windows": [
                    {"id": 22, "pid": PID + 1, "app_id": APP_ID},
                    {"id": 23, "pid": PID, "app_id": "another-app"},
                    {"id": 24, "pid": PID, "app_id": APP_ID, "title": "Wallarium"}
                ]}}),
            ),
            (
                json!({"Action": {"FocusWindow": {"id": 24}}}),
                json!({"Ok": "Handled"}),
            ),
        ]);
        assert_eq!(result.expect("focus requested"), 24);
    }

    #[test]
    fn picks_its_window_without_an_app_id() {
        let result = fake_niri([
            (
                json!("Windows"),
                json!({"Ok": {"Windows": [{"id": 24, "pid": PID}]}}),
            ),
            (
                json!({"Action": {"FocusWindow": {"id": 24}}}),
                json!({"Ok": "Handled"}),
            ),
        ]);
        assert_eq!(result.expect("focus requested"), 24);
    }

    #[test]
    fn never_focuses_a_window_without_a_matching_pid() {
        let result = fake_niri([(
            json!("Windows"),
            json!({"Ok": {"Windows": [
                {"id": 22, "pid": PID + 1, "app_id": APP_ID},
                {"id": 23, "pid": null, "app_id": APP_ID}
            ]}}),
        )]);
        assert!(matches!(result, Err(NiriError::WindowNotFound(PID))));
    }

    #[test]
    fn reports_the_compositors_focus_error() {
        let error = fake_niri([
            (
                json!("Windows"),
                json!({"Ok": {"Windows": [{"id": 24, "pid": PID}]}}),
            ),
            (
                json!({"Action": {"FocusWindow": {"id": 24}}}),
                json!({"Err": "boom"}),
            ),
        ])
        .expect_err("niri refused focus");
        assert!(matches!(&error, NiriError::Rejected(message) if message == "boom"));
        assert!(error.to_string().contains("boom"));
    }

    #[test]
    fn rejects_unexpected_response_variants() {
        let result = fake_niri([(json!("Windows"), json!({"Ok": "Handled"}))]);
        assert!(matches!(
            result,
            Err(NiriError::UnexpectedResponse("Windows"))
        ));
    }

    #[test]
    fn rejects_relative_paths_and_non_sockets() {
        let dir = TempDir::new();
        let file = dir.path().join("plain-file");
        fs::write(&file, "not a socket").expect("write non-socket file");
        assert!(matches!(
            focus_own_window(&file, PID, APP_ID),
            Err(NiriError::UnownedSocket)
        ));
        assert!(matches!(
            focus_own_window(Path::new("relative.sock"), PID, APP_ID),
            Err(NiriError::RelativeSocketPath)
        ));
    }
}
