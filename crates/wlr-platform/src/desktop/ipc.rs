//! Socket plumbing shared by the compositor IPC adapters: an owned-socket
//! connect and a poll that the monitor's stop pair always interrupts.
use std::{
    fs, io,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::Path,
    time::Duration,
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

/// Waits until `stream` is readable, `timeout` passes or `stop` is shut
/// down. False only when stopped.
pub(crate) fn wait(
    stop: &UnixStream,
    stream: Option<&UnixStream>,
    timeout: Option<Duration>,
) -> Result<bool, DesktopError> {
    let mut fds = vec![PollFd::new(stop, PollFlags::IN)];
    if let Some(stream) = stream {
        fds.push(PollFd::new(stream, PollFlags::IN));
    }
    let timeout = timeout.map(Timespec::try_from).transpose()?;
    match rustix::event::poll(&mut fds, timeout.as_ref()) {
        Err(rustix::io::Errno::INTR) => return Ok(true),
        other => {
            other?;
        }
    }
    Ok(fds[0].revents().is_empty())
}
