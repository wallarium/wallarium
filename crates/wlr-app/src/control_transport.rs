//! ControlTransport seam: local stream sockets of the manager endpoint, the
//! user-systemd peer check and the compositor IPC adapters.
//!
//! Linux creates the socket nonblocking and close-on-exec in one call and
//! authenticates a peer with `SO_PEERCRED` (uid and pid). macOS reads the
//! peer with `getpeereid` and `LOCAL_PEERPID` (`wlr_control::peer_uid`,
//! `wlr_control::peer_pid`; decision `platform/macos-manager`). Socket creation
//! is available only on Linux, where the legacy client and compositor IPC
//! use it. Peer authentication outside Linux and macOS returns `ENOTSUP`
//! (decision `platform/wlr-app-non-linux-seams`).
use std::os::fd::AsFd;
#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;

use rustix::net::SendFlags;

/// Flags of one nonblocking send that never raises `SIGPIPE`: a closed peer is
/// `EPIPE`. Off Linux there is no `MSG_NOSIGNAL`; the Rust runtime ignores
/// `SIGPIPE` for the whole process before `main`, which gives the same `EPIPE`.
#[cfg(target_os = "linux")]
pub(crate) const SEND_NOW: SendFlags = SendFlags::DONTWAIT.union(SendFlags::NOSIGNAL);
#[cfg(not(target_os = "linux"))]
pub(crate) const SEND_NOW: SendFlags = SendFlags::DONTWAIT;

/// Peer process and user of a connected local socket.
#[cfg(target_os = "linux")]
pub(crate) type PeerCred = rustix::net::UCred;
/// Peer process and user of a connected local socket.
#[cfg(not(target_os = "linux"))]
#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "peer credentials are refused on this OS")
)]
pub(crate) struct PeerCred {
    pub(crate) pid: rustix::process::Pid,
    pub(crate) uid: rustix::process::Uid,
}

/// A new `AF_UNIX` stream socket, nonblocking and close-on-exec.
#[cfg(target_os = "linux")]
pub(crate) fn stream_socket() -> rustix::io::Result<OwnedFd> {
    rustix::net::socket_with(
        rustix::net::AddressFamily::UNIX,
        rustix::net::SocketType::STREAM,
        rustix::net::SocketFlags::NONBLOCK | rustix::net::SocketFlags::CLOEXEC,
        None,
    )
}

/// Credentials of the peer of the connected socket `socket`.
pub(crate) fn peer_credentials(socket: impl AsFd) -> rustix::io::Result<PeerCred> {
    #[cfg(target_os = "linux")]
    {
        rustix::net::sockopt::socket_peercred(socket)
    }
    #[cfg(target_os = "macos")]
    {
        // The wlr-control readers take a stream; a duplicate of the
        // descriptor names the same socket.
        let errno = |error: std::io::Error| {
            rustix::io::Errno::from_io_error(&error).unwrap_or(rustix::io::Errno::IO)
        };
        let stream = std::os::unix::net::UnixStream::from(
            socket.as_fd().try_clone_to_owned().map_err(errno)?,
        );
        Ok(PeerCred {
            pid: wlr_control::peer_pid(&stream).map_err(errno)?,
            uid: rustix::process::Uid::from_raw(wlr_control::peer_uid(&stream).map_err(errno)?),
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = socket.as_fd();
        Err(rustix::io::Errno::NOTSUP)
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "control_transport_tests.rs"]
mod tests;
