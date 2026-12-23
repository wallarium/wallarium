//! Waits for a directory to change without looking at it again and again:
//! the manager notices its socket path replaced, a client that a manager
//! came up. Linux has inotify; elsewhere [`DirectoryWatch::new`] refuses and
//! the caller looks on a period of its own.

use std::{
    io,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    path::Path,
};

/// Entries created in, renamed into, out of or removed from a directory, and
/// the end of the directory itself.
#[derive(Debug)]
pub struct DirectoryWatch(OwnedFd);

/// What [`DirectoryWatch::drain`] read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Drained {
    /// Something happened in the directory since the last drain.
    pub changed: bool,
    /// The directory is gone or the watch failed: it reports nothing more.
    pub lost: bool,
}

#[cfg(target_os = "linux")]
impl DirectoryWatch {
    /// Watches `directory`, which must exist.
    ///
    /// # Errors
    /// The kernel refused the watch.
    pub fn new(directory: &Path) -> io::Result<Self> {
        use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
        inotify::add_watch(
            &fd,
            directory,
            WatchFlags::CREATE
                | WatchFlags::DELETE
                | WatchFlags::MOVED_FROM
                | WatchFlags::MOVED_TO
                | WatchFlags::DELETE_SELF
                | WatchFlags::MOVE_SELF
                | WatchFlags::ONLYDIR,
        )?;
        Ok(Self(fd))
    }

    /// Reads every queued event. Never blocks.
    pub fn drain(&self) -> Drained {
        use rustix::fs::inotify::{ReadFlags, Reader};
        let mut buffer = [std::mem::MaybeUninit::<u8>::uninit(); 1024];
        let mut reader = Reader::new(&self.0, &mut buffer);
        let mut drained = Drained {
            changed: false,
            lost: false,
        };
        loop {
            match reader.next() {
                Ok(event) => {
                    drained.changed = true;
                    drained.lost |= event.events().intersects(
                        ReadFlags::IGNORED | ReadFlags::DELETE_SELF | ReadFlags::MOVE_SELF,
                    );
                }
                Err(rustix::io::Errno::INTR) => {}
                Err(rustix::io::Errno::AGAIN) => return drained,
                Err(_) => {
                    return Drained {
                        changed: true,
                        lost: true,
                    };
                }
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl DirectoryWatch {
    /// No directory watch on this platform.
    ///
    /// # Errors
    /// Always [`io::ErrorKind::Unsupported`].
    pub fn new(directory: &Path) -> io::Result<Self> {
        let _ = directory;
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Never reached: [`Self::new`] refuses.
    pub fn drain(&self) -> Drained {
        Drained {
            changed: true,
            lost: true,
        }
    }
}

impl AsFd for DirectoryWatch {
    /// Readable once the directory changed, until the next [`Self::drain`].
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
