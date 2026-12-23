//! Waits for a manager's socket to appear without connecting again and again:
//! the directory it appears in is watched ([`DirectoryWatch`]). Where that is
//! impossible the path is looked at on a period.

use std::{
    io::{self, Read, Write},
    os::unix::{fs::MetadataExt, net::UnixStream},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use rustix::event::{PollFd, PollFlags, Timespec, poll};

use crate::dir_watch::DirectoryWatch;

/// How often to look at the path where its directory cannot be watched: no
/// inotify off Linux, a directory without read permission, no watches left.
/// macOS could wait with `kqueue`; an event source nobody has tried on a Mac
/// could leave a client waiting for good, this cannot.
const UNWATCHED_PERIOD: Duration = Duration::from_secs(5);

/// Ends a [`SocketWatch::wait`] from another thread. A wake-up between two
/// waits is kept for the next one.
#[derive(Debug)]
pub struct Waker {
    wake: UnixStream,
    woken: UnixStream,
}

impl Waker {
    /// # Errors
    ///
    /// No descriptors are left.
    pub fn new() -> io::Result<Self> {
        let (wake, woken) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        woken.set_nonblocking(true)?;
        Ok(Self { wake, woken })
    }

    /// Ends the current wait or the next one.
    pub fn wake(&self) {
        // A full buffer is a wake-up already on its way.
        let _ = (&self.wake).write(&[0]);
    }

    /// Waits without a socket to wait for: until a wake-up or for `limit`.
    pub fn wait(&self, limit: Duration) -> Waited {
        let deadline = Instant::now() + limit;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if self.poll(None, Some(left)) {
                return Waited::Woken;
            }
            if left.is_zero() {
                return Waited::Elapsed;
            }
        }
    }

    /// Whether a wake-up arrived before `watch` reported something or `limit`
    /// passed; takes it.
    fn poll(&self, watch: Option<&DirectoryWatch>, limit: Option<Duration>) -> bool {
        // A limit out of range is no limit.
        let limit = limit.and_then(|limit| Timespec::try_from(limit).ok());
        let mut fds = vec![PollFd::new(&self.woken, PollFlags::IN)];
        fds.extend(watch.map(|watch| PollFd::new(watch, PollFlags::IN)));
        // An interrupted wait only makes the caller look once more.
        let _ = poll(&mut fds, limit.as_ref());
        let mut woken = false;
        while matches!((&self.woken).read(&mut [0; 64]), Ok(1..)) {
            woken = true;
        }
        woken
    }
}

/// Why a wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waited {
    /// Another entry is at the socket's path. Its listener follows at once, if
    /// it is not there yet.
    Appeared,
    /// [`Waker::wake`] was called.
    Woken,
    /// The limit passed.
    Elapsed,
}

/// Watches for a new entry at a socket's path. Made **before** an attempt to
/// connect, it does not miss a socket that appears during the attempt.
///
/// The path itself is observed, not where a symbolic link at it leads: the
/// manager publishes its link anew at every start.
#[derive(Debug)]
pub struct SocketWatch {
    socket: PathBuf,
    /// The entry the attempt sees.
    seen: Option<Entry>,
    /// `None`: directories cannot be watched here.
    watch: Option<DirectoryWatch>,
}

/// Which file is at a path. The change time tells apart files that got the
/// same inode number one after another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    dev: u64,
    ino: u64,
    changed: (i64, i64),
}

impl Entry {
    fn at(path: &Path) -> Option<Self> {
        let info = std::fs::symlink_metadata(path).ok()?;
        Some(Self {
            dev: info.dev(),
            ino: info.ino(),
            changed: (info.ctime(), info.ctime_nsec()),
        })
    }
}

impl SocketWatch {
    /// Watches where `socket` appears; neither it nor its directory need exist.
    pub fn new(socket: &Path) -> Self {
        Self {
            // First the watch: what comes after this look is reported by it.
            watch: nearest_directory(socket),
            seen: Entry::at(socket),
            socket: socket.to_owned(),
        }
    }

    /// Waits for another entry at the path, a wake-up, or `limit`.
    pub fn wait(mut self, limit: Option<Duration>, waker: &Waker) -> Waited {
        let deadline = limit.map(|limit| Instant::now() + limit);
        loop {
            let entry = Entry::at(&self.socket);
            if entry.is_some() && entry != self.seen {
                return Waited::Appeared;
            }
            let left = deadline.map(|at| at.saturating_duration_since(Instant::now()));
            if left.is_some_and(|left| left.is_zero()) {
                return Waited::Elapsed;
            }
            let pause = match self.watch {
                Some(_) => left,
                None => Some(left.unwrap_or(UNWATCHED_PERIOD).min(UNWATCHED_PERIOD)),
            };
            if waker.poll(self.watch.as_ref(), pause) {
                return Waited::Woken;
            }
            // The directory on the way may exist by now or be another one.
            if self
                .watch
                .as_ref()
                .is_none_or(|watch| watch.drain().changed)
            {
                self.watch = nearest_directory(&self.socket);
            }
        }
    }
}

/// Watches the directory of `socket` or, while that is missing, the nearest
/// one above it. `None` when it cannot be watched.
fn nearest_directory(socket: &Path) -> Option<DirectoryWatch> {
    loop {
        let mut below = None;
        let mut watch = None;
        for directory in socket.ancestors().skip(1) {
            match DirectoryWatch::new(directory) {
                Ok(found) => {
                    watch = Some(found);
                    break;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    below = Some(directory);
                }
                Err(_) => return None,
            }
        }
        // Created before the watch stood: that one is to be watched.
        if !below.is_some_and(Path::is_dir) {
            return watch;
        }
    }
}
