//! Connecting to the manager socket and checking the peer, per platform.
//!
//! One implementation per OS behind the same crate-internal API:
//!
//! * Unix — a Unix stream socket. The peer UID comes from `SO_PEERCRED` on Linux
//!   and `getpeereid` on macOS; the peer PID (for `quiesce`'s exit watch) from
//!   `SO_PEERCRED` and `LOCAL_PEERPID`.
//! * Windows — not implemented yet (a named pipe with a SID check is in the
//!   backlog). [`connect`] fails with [`ClientError::Unsupported`]; nothing is
//!   weakened silently.

#[cfg(unix)]
pub use imp::peer_pid;
#[cfg(unix)]
pub use imp::peer_uid;
pub(crate) use imp::{Stream, check_peer, connect};

#[cfg(unix)]
mod imp {
    use std::{io, os::unix::net::UnixStream, path::Path};

    use crate::{
        client::{Attempt, ClientError},
        framing::FrameError,
    };

    pub(crate) type Stream = UnixStream;

    /// Connects without blocking on a full backlog. A missing socket and a
    /// socket without a listener ([`ClientError::NotRunning`]) and a full
    /// backlog are retryable: nothing was sent. Errors name `socket`, which
    /// `path` leads to.
    pub(crate) fn connect(path: &Path, socket: &Path) -> Result<Attempt<Stream>, ClientError> {
        let failed = |source: io::Error| ClientError::Connect {
            path: socket.to_owned(),
            source,
        };
        let address =
            rustix::net::SocketAddrUnix::new(path).map_err(|errno| failed(errno.into()))?;
        let fd = stream_socket().map_err(|errno| failed(errno.into()))?;
        match rustix::net::connect(&fd, &address) {
            Ok(()) => {}
            Err(errno @ (rustix::io::Errno::NOENT | rustix::io::Errno::CONNREFUSED)) => {
                return Ok(Attempt::Retry(ClientError::NotRunning {
                    path: socket.to_owned(),
                    source: errno.into(),
                }));
            }
            Err(errno @ (rustix::io::Errno::AGAIN | rustix::io::Errno::INTR)) => {
                return Ok(Attempt::Retry(failed(errno.into())));
            }
            Err(errno) => return Err(failed(errno.into())),
        }
        let stream = UnixStream::from(fd);
        stream.set_nonblocking(false).map_err(failed)?;
        Ok(Attempt::Done(stream))
    }

    /// A non-blocking, close-on-exec stream socket, created atomically.
    #[cfg(not(target_vendor = "apple"))]
    fn stream_socket() -> rustix::io::Result<rustix::fd::OwnedFd> {
        rustix::net::socket_with(
            rustix::net::AddressFamily::UNIX,
            rustix::net::SocketType::STREAM,
            rustix::net::SocketFlags::NONBLOCK | rustix::net::SocketFlags::CLOEXEC,
            None,
        )
    }

    /// A non-blocking, close-on-exec stream socket. Apple has no socket flags,
    /// so they are set right after creation; `SO_NOSIGPIPE` turns a write to a
    /// closed peer into `EPIPE` instead of a signal, as std does.
    #[cfg(target_vendor = "apple")]
    fn stream_socket() -> rustix::io::Result<rustix::fd::OwnedFd> {
        let fd = rustix::net::socket(
            rustix::net::AddressFamily::UNIX,
            rustix::net::SocketType::STREAM,
            None,
        )?;
        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
        rustix::io::ioctl_fionbio(&fd, true)?;
        rustix::net::sockopt::set_socket_nosigpipe(&fd, true)?;
        Ok(fd)
    }

    /// The peer runs as this process's effective user.
    pub(crate) fn check_peer(stream: &Stream) -> Result<(), ClientError> {
        let uid = peer_uid(stream).map_err(|error| ClientError::Frame(FrameError::Io(error)))?;
        if uid == rustix::process::geteuid().as_raw() {
            Ok(())
        } else {
            Err(ClientError::ForeignPeer { uid })
        }
    }

    /// UID of the process at the other end of a connected Unix stream socket:
    /// `SO_PEERCRED` on Linux, `getpeereid` on macOS.
    ///
    /// # Errors
    ///
    /// The OS call fails, or this Unix has no peer-credential source wired up
    /// ([`io::ErrorKind::Unsupported`]): callers refuse the peer then.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
        Ok(peer_credentials(stream)?.uid)
    }

    /// See the Linux variant.
    ///
    /// # Errors
    ///
    /// `getpeereid` fails.
    #[cfg(target_vendor = "apple")]
    pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
        use std::os::fd::AsRawFd;

        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        // SAFETY: `stream` owns an open socket descriptor for the whole call, and
        // both out-pointers point to live, writable locals of the right type;
        // `getpeereid` writes only through them.
        #[allow(unsafe_code)]
        let status = unsafe { libc::getpeereid(stream.as_raw_fd(), &raw mut uid, &raw mut gid) };
        if status == 0 {
            Ok(uid)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// PID of the process at the other end of a connected Unix stream socket
    /// (the listener, for a client; the client, for the manager):
    /// `SO_PEERCRED` on Linux.
    ///
    /// # Errors
    ///
    /// The OS call fails, or the peer has no PID here because it lives outside
    /// this PID namespace ([`io::ErrorKind::InvalidData`]).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub fn peer_pid(stream: &UnixStream) -> io::Result<rustix::process::Pid> {
        pid(peer_credentials(stream)?.pid)
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn peer_credentials(stream: &UnixStream) -> io::Result<libc::ucred> {
        use std::os::fd::AsRawFd;

        let mut peer = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = libc::socklen_t::try_from(std::mem::size_of::<libc::ucred>())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: `stream` owns an open socket descriptor for the whole call;
        // `peer` is a live, writable `ucred`, valid for any bytes, and `len`
        // holds its exact size, so `getsockopt` writes at most `len` bytes
        // through the pointer.
        #[allow(unsafe_code)]
        let status = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut peer).cast(),
                &raw mut len,
            )
        };
        if status == 0 {
            Ok(peer)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    fn pid(raw: libc::pid_t) -> io::Result<rustix::process::Pid> {
        rustix::process::Pid::from_raw(raw)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "peer has no PID"))
    }

    /// See the Linux variant: `LOCAL_PEERPID` on macOS (the PID at connect
    /// time).
    ///
    /// # Errors
    ///
    /// `getsockopt` fails or reports no PID.
    #[cfg(target_vendor = "apple")]
    pub fn peer_pid(stream: &UnixStream) -> io::Result<rustix::process::Pid> {
        use std::os::fd::AsRawFd;

        let mut peer: libc::pid_t = 0;
        let mut len = libc::socklen_t::try_from(std::mem::size_of::<libc::pid_t>())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: `stream` owns an open socket descriptor for the whole call;
        // `peer` is a live, writable `pid_t` and `len` holds its exact size, so
        // `getsockopt` writes at most `len` bytes through the pointer.
        #[allow(unsafe_code)]
        let status = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&raw mut peer).cast(),
                &raw mut len,
            )
        };
        if status != 0 {
            return Err(io::Error::last_os_error());
        }
        pid(peer)
    }

    /// Other Unix systems: no peer PID source is wired up.
    ///
    /// # Errors
    ///
    /// Always [`io::ErrorKind::Unsupported`].
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    pub fn peer_pid(_stream: &UnixStream) -> io::Result<rustix::process::Pid> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Other Unix systems: no peer-credential source is wired up, so refuse
    /// rather than skip the check.
    ///
    /// # Errors
    ///
    /// Always [`io::ErrorKind::Unsupported`].
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    pub fn peer_uid(_stream: &UnixStream) -> io::Result<u32> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(not(unix))]
mod imp {
    use std::{
        io::{self, Read, Write},
        net::Shutdown,
        path::Path,
        time::Duration,
    };

    use crate::client::{Attempt, ClientError};

    /// No stream can exist: [`connect`] never succeeds on this platform.
    #[derive(Debug)]
    pub(crate) enum Stream {}

    impl Stream {
        pub(crate) fn set_read_timeout(&self, _: Option<Duration>) -> io::Result<()> {
            match *self {}
        }

        pub(crate) fn set_write_timeout(&self, _: Option<Duration>) -> io::Result<()> {
            match *self {}
        }

        pub(crate) fn try_clone(&self) -> io::Result<Self> {
            match *self {}
        }

        pub(crate) fn shutdown(&self, _: Shutdown) -> io::Result<()> {
            match *self {}
        }
    }

    impl Read for Stream {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            match *self {}
        }
    }

    impl Write for Stream {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            match *self {}
        }

        fn flush(&mut self) -> io::Result<()> {
            match *self {}
        }
    }

    pub(crate) fn connect(_path: &Path, _socket: &Path) -> Result<Attempt<Stream>, ClientError> {
        Err(ClientError::Unsupported {
            os: std::env::consts::OS,
        })
    }

    pub(crate) fn check_peer(stream: &Stream) -> Result<(), ClientError> {
        match *stream {}
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::os::unix::net::UnixStream;

    #[test]
    fn the_peer_of_a_socket_pair_is_this_process() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let pid = super::peer_pid(&stream).unwrap();
        assert_eq!(pid, rustix::process::getpid());
        let uid = super::peer_uid(&stream).unwrap();
        assert_eq!(uid, rustix::process::getuid().as_raw());
    }
}
