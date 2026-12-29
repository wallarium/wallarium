//! Socket plumbing shared by the compositor IPC adapters: an owned-socket
//! connect, one bounded request and a poll that the monitor's stop pair always interrupts.
use std::{
    fs,
    io::{self, ErrorKind, Read, Write},
    net::Shutdown,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::Path,
    time::{Duration, Instant},
};

use rustix::event::{PollFd, PollFlags, Timespec};

use super::DesktopError;

fn stream_socket() -> rustix::io::Result<OwnedFd> {
    rustix::net::socket_with(
        rustix::net::AddressFamily::UNIX,
        rustix::net::SocketType::STREAM,
        rustix::net::SocketFlags::NONBLOCK | rustix::net::SocketFlags::CLOEXEC,
        None,
    )
}

fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    Ok(rustix::net::sockopt::socket_peercred(stream)?.uid.as_raw())
}

/// Connects to the compositor socket at `path` (named by the variable
/// `what` in errors) without blocking: it must be an absolute path to a
/// socket owned by this user, and the peer must run as this user too.
pub(crate) fn connect_owned(path: &Path, what: &str) -> Result<UnixStream, DesktopError> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    if !path.is_absolute() || path.as_os_str().len() >= 104 {
        return Err(DesktopError::Message(format!("invalid {what} path").into()));
    }
    let metadata = fs::symlink_metadata(path)?;
    if !(metadata.file_type().is_socket() && metadata.uid() == rustix::process::geteuid().as_raw())
    {
        return Err(DesktopError::Message(
            format!("{what} is not an owned socket").into(),
        ));
    }
    let fd = stream_socket()?;
    // A full local backlog fails this bounded attempt, never blocks Stop.
    rustix::net::connect(&fd, &rustix::net::SocketAddrUnix::new(path)?)?;
    let stream = UnixStream::from(fd);
    if peer_uid(&stream)? != rustix::process::geteuid().as_raw() {
        return Err(DesktopError::Message(
            format!("{what} peer owner mismatch").into(),
        ));
    }
    Ok(stream)
}

/// Waits until one of `streams` is readable, `timeout` passes or `stop` is
/// shut down. `None` only when stopped, else which streams are readable.
pub(crate) fn wait_any<const N: usize>(
    stop: &UnixStream,
    streams: [Option<&UnixStream>; N],
    timeout: Option<Duration>,
) -> Result<Option<[bool; N]>, DesktopError> {
    let mut fds = vec![PollFd::new(stop, PollFlags::IN)];
    fds.extend(
        streams
            .iter()
            .flatten()
            .map(|stream| PollFd::new(*stream, PollFlags::IN)),
    );
    let timeout = timeout.map(Timespec::try_from).transpose()?;
    match rustix::event::poll(&mut fds, timeout.as_ref()) {
        Err(rustix::io::Errno::INTR) => return Ok(Some([false; N])),
        other => {
            other?;
        }
    }
    let mut readable = fds.iter().map(|fd| !fd.revents().is_empty());
    if readable.next() == Some(true) {
        return Ok(None);
    }
    Ok(Some(streams.map(|stream| {
        stream.is_some() && readable.next() == Some(true)
    })))
}

/// Waits until `stream` is readable, `timeout` passes or `stop` is shut
/// down. False only when stopped.
pub(crate) fn wait(
    stop: &UnixStream,
    stream: Option<&UnixStream>,
    timeout: Option<Duration>,
) -> Result<bool, DesktopError> {
    Ok(wait_any(stop, [stream], timeout)?.is_some())
}

/// Whether the client says that it asks nothing more. niri keeps a connection
/// open for further requests until then; Hyprland answers one and closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LastRequest {
    Announced,
    Implied,
}

/// One request may take this long before it fails.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

/// One request on a connection of its own to the socket at `path` (`what` in
/// errors): the reply up to the end of the connection, at most `limit` bytes;
/// `None` once `stop` is shut down.
pub(crate) fn request(
    path: &Path,
    what: &str,
    command: &[u8],
    last: LastRequest,
    limit: usize,
    stop: &UnixStream,
) -> Result<Option<Vec<u8>>, DesktopError> {
    let mut stream = connect_owned(path, what)?;
    stream.write_all(command)?;
    if last == LastRequest::Announced {
        stream.shutdown(Shutdown::Write)?;
    }
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let mut reply = Vec::new();
    let mut chunk = vec![0u8; 65536];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(DesktopError::Message(format!("{what} timed out").into()));
        }
        if !wait(stop, Some(&stream), Some(left))? {
            return Ok(None);
        }
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(Some(reply)),
            Ok(count) => {
                if reply.len() + count > limit {
                    return Err(DesktopError::Message(
                        format!("{what} reply exceeds {limit} bytes").into(),
                    ));
                }
                reply.extend_from_slice(&chunk[..count]);
            }
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

/// Event names are short ASCII words; a longer one is not a known event.
const MAX_EVENT_NAME: usize = 64;

/// Splits an event stream, one event a line, into event names. Only the name
/// before the `end` byte is kept (at most [`MAX_EVENT_NAME`] bytes); the data,
/// which can carry a window title of any length, is skipped without buffering.
pub(crate) struct EventNames {
    end: u8,
    pub(crate) name: Vec<u8>,
    skipping: bool,
    overlong: bool,
}

impl EventNames {
    pub(crate) fn until(end: u8) -> Self {
        Self {
            end,
            name: Vec::new(),
            skipping: false,
            overlong: false,
        }
    }

    pub(crate) fn feed(&mut self, bytes: &[u8], mut sink: impl FnMut(&[u8])) {
        for &byte in bytes {
            match byte {
                b'\n' => {
                    sink(if self.overlong { b"" } else { &self.name });
                    self.name.clear();
                    self.skipping = false;
                    self.overlong = false;
                }
                _ if self.skipping => {}
                _ if byte == self.end => self.skipping = true,
                _ if self.name.len() == MAX_EVENT_NAME => {
                    self.overlong = true;
                    self.skipping = true;
                }
                _ => self.name.push(byte),
            }
        }
    }
}
