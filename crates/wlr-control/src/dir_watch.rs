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
/// the end of the directory itself. One watch can cover several directories.
#[derive(Debug)]
pub struct DirectoryWatch(OwnedFd);

/// What [`DirectoryWatch::drain`] read, of all directories together.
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
        let watch = Self::empty()?;
        watch.add_entries(directory)?;
        Ok(watch)
    }

    /// A watch of no directory yet.
    pub(crate) fn empty() -> io::Result<Self> {
        use rustix::fs::inotify::{self, CreateFlags};
        Ok(Self(inotify::init(
            CreateFlags::CLOEXEC | CreateFlags::NONBLOCK,
        )?))
    }

    /// Watches the entries of `directory` too.
    pub(crate) fn add_entries(&self, directory: &Path) -> io::Result<()> {
        use rustix::fs::inotify::WatchFlags;
        self.add(
            directory,
            WatchFlags::CREATE | WatchFlags::DELETE | WatchFlags::MOVED_FROM | WatchFlags::MOVED_TO,
        )
    }

    /// Watches the entries of `directory`, the end of writing into one and
    /// its permissions.
    pub(crate) fn add_contents(&self, directory: &Path) -> io::Result<()> {
        use rustix::fs::inotify::WatchFlags;
        self.add_entries(directory)?;
        self.add(directory, WatchFlags::CLOSE_WRITE | WatchFlags::ATTRIB)
    }

    /// Watches only that `directory` itself is renamed or removed; what goes on
    /// in it does not wake anyone.
    pub(crate) fn add_place(&self, directory: &Path) -> io::Result<()> {
        self.add(directory, rustix::fs::inotify::WatchFlags::empty())
    }

    fn add(&self, directory: &Path, events: rustix::fs::inotify::WatchFlags) -> io::Result<()> {
        use rustix::fs::inotify::{self, WatchFlags};
        inotify::add_watch(
            &self.0,
            directory,
            events
                | WatchFlags::DELETE_SELF
                | WatchFlags::MOVE_SELF
                | WatchFlags::ONLYDIR
                // One directory may be asked for twice, for both reasons.
                | WatchFlags::MASK_ADD,
        )?;
        Ok(())
    }

    /// Watches the end of writing into one open file.
    pub(crate) fn add_open_file(&self, file: &std::fs::File) -> io::Result<()> {
        use rustix::fs::inotify::{self, WatchFlags};
        use std::os::fd::AsRawFd;
        // Not by its path: the file may have another one by now.
        let path = format!("/proc/self/fd/{}", file.as_raw_fd());
        inotify::add_watch(&self.0, path.as_str(), WatchFlags::CLOSE_WRITE)?;
        Ok(())
    }

    /// Reads every queued event. Never blocks.
    pub fn drain(&self) -> Drained {
        self.drain_each(|_| {})
    }

    /// Reads every queued event; whether one was about an entry called `name`.
    pub(crate) fn drain_about(&self, name: &std::ffi::OsStr) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let mut about = false;
        self.drain_each(|entry| about |= entry == Some(name.as_bytes()));
        about
    }

    /// [`Self::drain`] with the name of the entry of each event.
    fn drain_each(&self, mut each: impl FnMut(Option<&[u8]>)) -> Drained {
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
                    each(event.file_name().map(std::ffi::CStr::to_bytes));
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
        Self::empty()
    }

    pub(crate) fn empty() -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(crate) fn add_entries(&self, _directory: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(crate) fn add_contents(&self, _directory: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(crate) fn add_place(&self, _directory: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(crate) fn add_open_file(&self, _file: &std::fs::File) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(crate) fn drain_about(&self, _name: &std::ffi::OsStr) -> bool {
        true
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
