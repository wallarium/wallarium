//! Waits for a change at a path without looking at it again and again: every
//! directory and symbolic link on the way is watched ([`DirectoryWatch`]), so a
//! new target of a link counts as much as a new file. Where that is impossible
//! the path is looked at on a period.

use std::{
    collections::VecDeque,
    ffi::OsString,
    fs::{File, Metadata},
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

/// Ends a wait from another thread. A wake-up between two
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

    /// Waits for nothing but a wake-up, at most for `limit`; whether it came.
    pub fn wait(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if self.poll([], Some(left)) {
                return true;
            }
            if left.is_zero() {
                return false;
            }
        }
    }

    /// Whether a wake-up arrived before one of `others` reported something or
    /// `limit` passed; takes it.
    fn poll<'a>(
        &'a self,
        others: impl IntoIterator<Item = PollFd<'a>>,
        limit: Option<Duration>,
    ) -> bool {
        // A limit out of range is no limit.
        let limit = limit.and_then(|limit| Timespec::try_from(limit).ok());
        let mut fds = vec![PollFd::new(&self.woken, PollFlags::IN)];
        fds.extend(others);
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
    /// The path leads to something else, or the file changed.
    Changed,
    /// [`Waker::wake`] was called.
    Woken,
    /// The limit passed.
    Elapsed,
}

/// What counts as a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sight {
    /// Another file or link at the path.
    Entry,
    /// Also new contents or permissions of the same file, and a file system
    /// mounted on the way.
    Contents,
}

/// Watches what is at a path. Made **before** the path is read, it does not
/// miss a change that comes during the reading.
#[derive(Debug)]
pub struct PathWatch {
    path: PathBuf,
    sight: Sight,
    seen: Found,
    /// `None`: the way cannot be watched here.
    watch: Option<DirectoryWatch>,
    /// Mounts of this process: a mount over a directory changes no entry of it.
    mounts: Option<File>,
}

/// Where a path leads.
#[derive(Debug, Default, PartialEq, Eq)]
struct Found {
    /// The name the path ends in, links followed as far as they lead.
    name: Option<OsString>,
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

impl PathWatch {
    /// Watches for another file at `path`; neither it nor its directory need exist.
    pub fn of_entry(path: &Path) -> Self {
        Self::new(path, Sight::Entry)
    }

    /// Watches the contents of the file at `path`, whichever file that is.
    ///
    /// A file written in place is reported once its writer closes it. An
    /// earlier report is possible, so the reader makes sure itself that the
    /// file is finished.
    pub fn of_contents(path: &Path) -> Self {
        Self::new(path, Sight::Contents)
    }

    fn new(path: &Path, sight: Sight) -> Self {
        let mounts = (sight == Sight::Contents)
            .then(|| File::open("/proc/self/mountinfo").ok())
            .flatten();
        let (watch, seen) = look(path, sight);
        Self {
            path: path.to_owned(),
            sight,
            seen,
            watch,
            mounts,
        }
    }

    /// Whether the path led to a file when last looked at.
    pub fn found_file(&self) -> bool {
        self.seen.file.is_some()
    }

    /// Waits for a change since the watch was made or last reported one, for a
    /// wake-up, or for `limit`.
    pub fn wait(&mut self, limit: Option<Duration>, waker: &Waker) -> Waited {
        let deadline = limit.map(|limit| Instant::now() + limit);
        let mut look_again = self.watch.is_none();
        loop {
            if look_again {
                // The change time does not tell apart two saves within one tick
                // of the kernel's clock; the event itself does.
                let saved = self.sight == Sight::Contents
                    && self
                        .watch
                        .as_ref()
                        .zip(self.seen.name.as_deref())
                        .is_some_and(|(watch, name)| watch.drain_about(name));
                let (watch, found) = look(&self.path, self.sight);
                self.watch = watch;
                if saved || found != self.seen {
                    self.seen = found;
                    return Waited::Changed;
                }
            }
            let left = deadline.map(|at| at.saturating_duration_since(Instant::now()));
            if left.is_some_and(|left| left.is_zero()) {
                return Waited::Elapsed;
            }
            let pause = match self.watch {
                Some(_) => left,
                None => Some(left.unwrap_or(UNWATCHED_PERIOD).min(UNWATCHED_PERIOD)),
            };
            let mut mounts = self
                .mounts
                .as_ref()
                .map(|mounts| PollFd::new(mounts, PollFlags::PRI));
            let watched = self
                .watch
                .as_ref()
                .map(|watch| PollFd::new(watch, PollFlags::IN));
            if waker.poll(watched.into_iter().chain(mounts.take()), pause) {
                return Waited::Woken;
            }
            // Cheap enough to do after a mount and after a pause alike.
            look_again = true;
        }
    }
}

/// Waits until somebody who writes to an open file closes it, whatever name the
/// file has by then.
#[derive(Debug)]
pub struct CloseWatch(DirectoryWatch);

impl CloseWatch {
    /// Watches `file`. A close that comes after this call is not missed.
    ///
    /// # Errors
    ///
    /// The kernel refused the watch; always so off Linux.
    pub fn new(file: &File) -> io::Result<Self> {
        let watch = DirectoryWatch::empty()?;
        watch.add_open_file(file)?;
        Ok(Self(watch))
    }

    /// Waits for the next close ([`Waited::Changed`]), a wake-up, or `limit`.
    ///
    /// The kernel reports a close a moment before the file stops counting as
    /// open for writing. Whoever asks for the latter has to ask again after a
    /// while even without another report.
    pub fn wait(&self, limit: Duration, waker: &Waker) -> Waited {
        let deadline = Instant::now() + limit;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if waker.poll([PollFd::new(&self.0, PollFlags::IN)], Some(left)) {
                return Waited::Woken;
            }
            if self.0.drain().changed {
                return Waited::Changed;
            }
            if left.is_zero() {
                return Waited::Elapsed;
            }
        }
    }
}

/// Follows `path` as the kernel does and watches the way: each directory for
/// being renamed or removed, and the entries of those where something is
/// missing, a link can be replaced or the file itself appears. No watch when
/// the way cannot be watched.
fn look(path: &Path, sight: Sight) -> (Option<DirectoryWatch>, Found) {
    while let Ok(watch) = DirectoryWatch::empty() {
        match follow(path, Some((&watch, sight))) {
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
fn follow(path: &Path, watch: Option<(&DirectoryWatch, Sight)>) -> io::Result<Found> {
    let mut found = Found::default();
    let mut directory = PathBuf::from("/");
    let mut rest: VecDeque<OsString> = names(&std::path::absolute(path)?).collect();
    while let Some(name) = rest.pop_front() {
        let at = directory.join(&name);
        let last = rest.is_empty();
        found.name = last.then(|| name.clone());
        let mut info = std::fs::symlink_metadata(&at);
        if last || !info.as_ref().is_ok_and(Metadata::is_dir) {
            match watch {
                Some((watch, Sight::Entry)) => watch.add_entries(&directory)?,
                Some((watch, Sight::Contents)) => watch.add_contents(&directory)?,
                None => {}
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
            match watch.map(|(watch, _)| watch.add_place(&at)) {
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
