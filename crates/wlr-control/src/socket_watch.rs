//! Waits for a manager's socket to appear without connecting again and again:
//! the way to it is watched ([`DirectoryWatch`]). Where that is impossible the
//! path is looked at on a period.

use std::{
    collections::VecDeque,
    ffi::OsString,
    fs::Metadata,
    io::{self, Read, Write},
    os::unix::{fs::MetadataExt, net::UnixStream},
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

use rustix::event::{PollFd, PollFlags, Timespec, poll};

use crate::dir_watch::DirectoryWatch;

/// How often to look at the path where its directory cannot be watched: no
/// inotify off Linux, a directory without read permission, no watches left.
/// macOS could wait with `kqueue`; an event source nobody has tried on a Mac
/// could leave a client waiting for good, this cannot.
const UNWATCHED_PERIOD: Duration = Duration::from_secs(5);

/// Links the kernel follows in one path before it gives up.
const MAX_LINKS: usize = 40;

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
    /// Another socket is at the path. Its listener follows at once, if it is
    /// not there yet.
    Appeared,
    /// [`Waker::wake`] was called.
    Woken,
    /// The limit passed.
    Elapsed,
}

/// Watches for a new socket at a path. Made **before** an attempt to connect,
/// it does not miss a socket that appears during the attempt.
///
/// Symbolic links on the way are followed: a new target counts as much as a
/// new link.
#[derive(Debug)]
pub struct SocketWatch {
    socket: PathBuf,
    /// What the attempt sees.
    seen: Found,
    /// `None`: the way cannot be watched here.
    watch: Option<DirectoryWatch>,
}

/// Where a path leads.
#[derive(Debug, Default, PartialEq, Eq)]
struct Found {
    /// The symbolic links on the way.
    links: Vec<Entry>,
    /// The file at the end; `None`: something is missing.
    file: Option<Entry>,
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
    fn of(info: &Metadata) -> Self {
        Self {
            dev: info.dev(),
            ino: info.ino(),
            changed: (info.ctime(), info.ctime_nsec()),
        }
    }
}

impl SocketWatch {
    /// Watches where `socket` appears; neither it nor its directory need exist.
    pub fn new(socket: &Path) -> Self {
        let (watch, seen) = look(socket);
        Self {
            socket: socket.to_owned(),
            seen,
            watch,
        }
    }

    /// Waits for another socket at the path, a wake-up, or `limit`.
    pub fn wait(mut self, limit: Option<Duration>, waker: &Waker) -> Waited {
        let deadline = limit.map(|limit| Instant::now() + limit);
        // The watch made before the attempt reports what came since.
        let mut look_again = self.watch.is_none();
        loop {
            if look_again {
                let (watch, found) = look(&self.socket);
                if found.file.is_some() && found != self.seen {
                    return Waited::Appeared;
                }
                self.watch = watch;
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
            look_again = self
                .watch
                .as_ref()
                .is_none_or(|watch| watch.drain().changed);
        }
    }
}

/// Follows `path` as the kernel does and watches the way: each directory for
/// being renamed or removed, and the entries of those where something is
/// missing, a link can be replaced or the file itself appears. No watch when
/// the way cannot be watched.
fn look(path: &Path) -> (Option<DirectoryWatch>, Found) {
    while let Ok(watch) = DirectoryWatch::empty() {
        match follow(path, Some(&watch)) {
            Ok(found) => return (Some(watch), found),
            // Something on the way was taken away meanwhile: it leads elsewhere now.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            Err(_) => break,
        }
    }
    // Looking works without watching.
    (None, follow(path, None).unwrap_or_default())
}

/// [`look`] with the watch to add to.
///
/// # Errors
///
/// A directory cannot be watched.
fn follow(path: &Path, watch: Option<&DirectoryWatch>) -> io::Result<Found> {
    let mut found = Found::default();
    let mut directory = PathBuf::from("/");
    let mut rest: VecDeque<OsString> = names(&std::path::absolute(path)?).collect();
    while let Some(name) = rest.pop_front() {
        let at = directory.join(&name);
        let last = rest.is_empty();
        let mut info = std::fs::symlink_metadata(&at);
        if last || !info.as_ref().is_ok_and(Metadata::is_dir) {
            if let Some(watch) = watch {
                watch.add_entries(&directory)?;
            }
            // Once more under the watch: a change from here on is reported.
            info = std::fs::symlink_metadata(&at);
        }
        let Ok(info) = info else {
            return Ok(found);
        };
        if info.is_symlink() {
            found.links.push(Entry::of(&info));
            let Ok(target) = std::fs::read_link(&at) else {
                return Ok(found);
            };
            if found.links.len() > MAX_LINKS {
                return Ok(found);
            }
            if target.is_absolute() {
                directory = PathBuf::from("/");
            }
            for name in names(&target).collect::<Vec<_>>().into_iter().rev() {
                rest.push_front(name);
            }
        } else if last {
            found.file = Some(Entry::of(&info));
        } else if !info.is_dir() {
            return Ok(found);
        } else {
            match watch.map(|watch| watch.add_place(&at)) {
                // A directory closed to this user is not this user's to move.
                Some(Err(error)) if error.kind() != io::ErrorKind::PermissionDenied => {
                    return Err(error);
                }
                _ => directory = at,
            }
        }
    }
    Ok(found)
}

/// The names a path leads through, `..` included.
fn names(path: &Path) -> impl Iterator<Item = OsString> + '_ {
    path.components()
        .filter(|part| matches!(part, Component::Normal(_) | Component::ParentDir))
        .map(|part| part.as_os_str().to_owned())
}
