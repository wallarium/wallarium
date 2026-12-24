//! The settings file on disk. Two people write it, the person and the program
//! (as two processes, the service and the window), and neither may lose what
//! the other saved.
//!
//! **Reading** waits until an editor that writes in place has closed the file,
//! so half a file is never taken for a whole one: cut TOML is often valid.
//!
//! **Writing** never touches the file itself. The new text goes into a
//! temporary file beside it and the two swap places. What comes out is looked
//! at: if it is not the text the edit was made for, the person has saved in
//! between. Then that very file goes back at once, and the edit is made again
//! on what is in it. So our text without the person's last save is in place for
//! two system calls, not for a write to the disk: whoever read it there and
//! saved would undo the save. Symbolic links stay, and so do mode, group and access
//! list (decision `architecture/settings-edits-cut-into-text`).

use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::{ffi::OsStrExt, fs::DirBuilderExt},
    },
    path::{Path, PathBuf},
    time::Duration,
};

use rustix::{
    fs::{AtFlags, FlockOperation, Mode, OFlags, Stat},
    io::Errno,
};
use wlr_control::path_watch::{CloseWatch, Waited, Waker};

use crate::{Change, Problem, edit, read};

#[cfg(target_os = "linux")]
mod lease;
#[cfg(not(target_os = "linux"))]
#[path = "file/lease_unsupported.rs"]
mod lease;
mod swap;

use lease::Lease;
use swap::Swapped;

/// Largest file that is read, in bytes.
const MAX_BYTES: u64 = read::MAX_BYTES;

/// Why the text of the file cannot be had.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    /// There is no file, and nothing says there should be one.
    #[error("there is no such file")]
    Missing,
    /// A symbolic link on the way leads nowhere: a disk that is not mounted, or
    /// dotfiles that are not there yet.
    #[error("a link on the way leads nowhere")]
    BrokenLink,
    /// A directory, a FIFO, a device.
    #[error("not a regular file")]
    NotAFile,
    /// More than [`MAX_BYTES`](crate::MAX_BYTES).
    #[error("larger than {MAX_BYTES} bytes")]
    TooLarge,
    /// The file belongs to another user who is not root.
    #[error("the file belongs to another user")]
    ForeignOwner,
    /// Every user of the machine may write into it.
    #[error("every user may write into the file")]
    WritableByAll,
    /// The wait for an editor was ended by the [`Waker`].
    #[error("interrupted while an editor writes the file")]
    Interrupted,
    /// Everything else.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Why nothing was written, or not what was asked for.
#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    /// The text in the file has errors; the program does not write into it.
    #[error("the settings file has errors")]
    Invalid(Vec<Problem>),
    /// The file is not for this program to change: a read-only file or file
    /// system, another owner, a file mounted by itself.
    #[error("the settings file is read-only")]
    ReadOnly,
    /// It could not be read first.
    #[error(transparent)]
    Read(#[from] ReadError),
    /// It could not be written, for example on a full disk.
    #[error("the settings file cannot be written: {0}")]
    Io(io::Error),
}

/// The settings file at a path.
#[derive(Debug, Clone)]
pub struct SettingsFile {
    path: PathBuf,
}

/// Moments of an update, for tests that let the person act at each of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Step {
    /// Before the current text is read.
    Read,
    /// The new text is ready beside the file.
    Prepared,
    /// The file has just been found unchanged.
    Swap,
    /// The files have changed places; what came out is not looked at yet.
    Check,
    /// The person's file is about to go back.
    PutBack,
}

impl SettingsFile {
    /// The file at `path`, which need not exist.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The path as given.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The bytes of the file. While an editor writes it in place, waits for the
    /// end of that; `waker` ends the wait.
    ///
    /// # Errors
    ///
    /// See [`ReadError`].
    pub fn read(&self, waker: &Waker) -> Result<Vec<u8>, ReadError> {
        let mut patience = Patience::default();
        loop {
            let place = Place::find(&self.path)?;
            // Not in the middle of an update: for two system calls our text can
            // be in place without the person's last save.
            place.lock(FlockOperation::LockShared);
            let file = place.open()?.ok_or(ReadError::Missing)?;
            match finished_text(&file)? {
                Finished::Text(text) => return Ok(text),
                Finished::NotYet(busy) => {
                    drop(place);
                    patience.wait(&busy, waker)?;
                }
            }
        }
    }

    /// Makes `changes` in the file, keeping whatever the person saves
    /// meanwhile, and returns the text it has written. The person may have saved another
    /// one by the time this returns: the watch on the file tells.
    ///
    /// If there is no text (no file, or an empty one), the changes are made in
    /// `last_good` and the file is created.
    ///
    /// Only an editor that keeps the old text open and saves it later undoes
    /// the changes: its text is newer, and it is the person's.
    ///
    /// # Errors
    ///
    /// See [`UpdateError`]. The person's text is in the file in every case.
    pub fn update(
        &self,
        last_good: &str,
        changes: &[Change],
        waker: &Waker,
    ) -> Result<String, UpdateError> {
        self.update_in_steps(last_good, changes, waker, &mut |_| {})
    }

    pub(crate) fn update_in_steps(
        &self,
        last_good: &str,
        changes: &[Change],
        waker: &Waker,
        at: &mut dyn FnMut(Step),
    ) -> Result<String, UpdateError> {
        let mut patience = Patience::default();
        loop {
            let place = Place::find_or_create(&self.path)?;
            match place.update(last_good, changes, at)? {
                Attempt::Done(text) if place.is_at(&self.path) => return Ok(text),
                // A link was put elsewhere meanwhile: the edit belongs there.
                Attempt::Done(_) | Attempt::Saved => {}
                Attempt::NotYet(busy) => {
                    drop(place);
                    patience.wait(&busy, waker)?;
                }
            }
        }
    }
}

/// `base` with the changes, or its problems.
fn changed(base: &[u8], changes: &[Change]) -> Result<String, Vec<Problem>> {
    match std::str::from_utf8(base) {
        Ok(text) => edit(text, changes),
        Err(_) => Err(crate::read(base).problems),
    }
}

/// How one attempt of an update ended.
enum Attempt {
    /// The text is in the file.
    Done(String),
    /// The person has saved meanwhile, and the file is as they left it.
    Saved,
    /// An editor is writing into the file. Nothing has been done.
    NotYet(Busy),
}

/// The directory and the name the path leads to, links followed.
struct Place {
    directory: OwnedFd,
    name: OsString,
}

impl Place {
    /// One attempt of [`SettingsFile::update`] at this place.
    fn update(
        &self,
        last_good: &str,
        changes: &[Change],
        at: &mut dyn FnMut(Step),
    ) -> Result<Attempt, UpdateError> {
        // The service and the window take turns. A file system without locks
        // leaves them to the swap below, which loses nothing either.
        self.lock(FlockOperation::LockExclusive);
        self.recover()?;

        at(Step::Read);
        let current = match self.open()? {
            Some(file) => match finished_text(&file)? {
                Finished::Text(text) => Some(Current { file, text }),
                Finished::NotYet(busy) => return Ok(Attempt::NotYet(busy)),
            },
            None => None,
        };
        // An empty file is no text: a cut save, or a full disk.
        let base = match &current {
            Some(current) if !current.text.is_empty() => &current.text[..],
            _ => last_good.as_bytes(),
        };
        let text = changed(base, changes).map_err(UpdateError::Invalid)?;
        if current.as_ref().map_or(&[][..], |current| &current.text) == text.as_bytes() {
            return Ok(Attempt::Done(text));
        }

        let fresh = self.prepare(text.as_bytes(), current.as_ref())?;
        at(Step::Prepared);
        // Writing to the disk takes its time; most saves are noticed here,
        // before anything has moved.
        if !self.holds(current.as_ref()) {
            self.discard(&fresh.name)?;
            return Ok(Attempt::Saved);
        }
        at(Step::Swap);
        let swapped = match &current {
            Some(_) => self.exchange(&fresh.name),
            None => swap::create(self.directory.as_fd(), &fresh.name, &self.name),
        };
        match swapped {
            Ok(Swapped::Created) => {}
            Ok(Swapped::Moved) => {
                self.discard(&fresh.name)?;
                return Ok(Attempt::Saved);
            }
            Ok(Swapped::Exchanged) => {
                at(Step::Check);
                if !self.is_unchanged(&fresh.name, current.as_ref()) {
                    self.put_back(&fresh, at)?;
                    return Ok(Attempt::Saved);
                }
                self.discard(&fresh.name)?;
            }
            Err(error) => {
                self.discard(&fresh.name)?;
                return Err(not_written(error));
            }
        }
        self.sync();
        Ok(Attempt::Done(text))
    }

    fn find(path: &Path) -> Result<Self, ReadError> {
        let real = match path.canonicalize() {
            Ok(real) => real,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if path.ancestors().any(|at| at.is_symlink() && !at.exists()) {
                    return Err(ReadError::BrokenLink);
                }
                let parent = parent(path);
                let parent = parent.canonicalize().map_err(|error| match error.kind() {
                    io::ErrorKind::NotFound => ReadError::Missing,
                    _ => error.into(),
                })?;
                parent.join(path.file_name().ok_or(ReadError::NotAFile)?)
            }
            Err(error) => return Err(error.into()),
        };
        let name = real.file_name().ok_or(ReadError::NotAFile)?.to_owned();
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let directory = rustix::fs::open(parent(&real), flags, Mode::empty())
            .map_err(|error| ReadError::Io(error.into()))?;
        Ok(Self { directory, name })
    }

    /// [`Self::find`] for a file that is to be created with its directories.
    fn find_or_create(path: &Path) -> Result<Self, UpdateError> {
        match Self::find(path) {
            Err(ReadError::Missing) => {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent(path))
                    .map_err(|error| refused(&error).unwrap_or(UpdateError::Io(error)))?;
                Ok(Self::find(path)?)
            }
            found => Ok(found?),
        }
    }

    /// Takes the turn of this program until `self` is dropped. The directory
    /// carries the lock, so that no file of ours stays beside the person's.
    ///
    /// Nobody waits for an editor with the turn taken: this wait has no
    /// [`Waker`], and the other program could not even stop.
    fn lock(&self, kind: FlockOperation) {
        // Any other refusal: a file system without locks.
        while rustix::fs::flock(&self.directory, kind) == Err(Errno::INTR) {}
    }

    /// The file for reading; `None` when there is none.
    fn open(&self) -> Result<Option<File>, ReadError> {
        let Some(file) = open_regular(&self.directory, &self.name)? else {
            return Ok(None);
        };
        let info = rustix::fs::fstat(&file).map_err(io::Error::from)?;
        if info.st_uid != 0 && info.st_uid != rustix::process::geteuid().as_raw() {
            return Err(ReadError::ForeignOwner);
        }
        if Mode::from_raw_mode(info.st_mode).contains(Mode::WOTH) {
            return Err(ReadError::WritableByAll);
        }
        Ok(Some(file))
    }

    /// Whether `path` still leads here.
    fn is_at(&self, path: &Path) -> bool {
        let id = |directory: &OwnedFd| {
            let info = rustix::fs::fstat(directory).ok()?;
            Some(identity_of(&info))
        };
        Self::find(path)
            .is_ok_and(|now| now.name == self.name && id(&now.directory) == id(&self.directory))
    }

    /// Whether the file in place is the one that was read (`None`: there was
    /// none), and nobody has written into it since or does so now.
    fn holds(&self, read: Option<&Current>) -> bool {
        match read {
            Some(_) => self.is_unchanged(&self.name, read),
            None => identity(&self.directory, &self.name).is_none(),
        }
    }

    /// [`Self::holds`] for the file under another name.
    fn is_unchanged(&self, name: &OsStr, read: Option<&Current>) -> bool {
        read.is_some_and(|read| {
            identity(&self.directory, name) == Some(read.identity())
                && !matches!(lease::take(&read.file), Lease::Writing)
                && text(&read.file).is_ok_and(|text| text == read.text)
        })
    }

    /// Writes `text` into a new file beside, with the mode, group and access
    /// list of the file it is to replace.
    fn prepare(&self, text: &[u8], replaced: Option<&Current>) -> Result<Fresh, UpdateError> {
        if let Some(old) = replaced {
            let info = rustix::fs::fstat(&old.file)
                .map_err(io::Error::from)
                .map_err(UpdateError::Io)?;
            // The owner's own mark counts too: a swap would go around it.
            if info.st_uid != rustix::process::geteuid().as_raw()
                || !Mode::from_raw_mode(info.st_mode).contains(Mode::WUSR)
            {
                return Err(UpdateError::ReadOnly);
            }
        }
        let name = self.fresh_name(text, replaced.map_or(&[], |old| &old.text));
        let flags = OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        let file = rustix::fs::openat(&self.directory, &name, flags, Mode::RUSR | Mode::WUSR)
            .map_err(not_written)?;
        let mut file = File::from(file);
        let filled = (|| {
            file.write_all(text)?;
            if let Some(old) = replaced {
                copy_access(&old.file, &file)?;
            }
            file.sync_all()?;
            // Open for reading only from here on: our own writing would look
            // like the person's.
            open_regular(&self.directory, &name).map_err(io::Error::other)
        })();
        match filled {
            Ok(Some(file)) => Ok(Fresh {
                name,
                current: Current {
                    file,
                    text: text.to_vec(),
                },
            }),
            Ok(None) => Err(UpdateError::Io(io::ErrorKind::NotFound.into())),
            Err(error) => {
                self.discard(&name)?;
                Err(UpdateError::Io(error))
            }
        }
    }

    /// Swaps the prepared file with the one in place, just found unchanged.
    fn exchange(&self, fresh: &OsStr) -> Result<Swapped, Errno> {
        match swap::exchange(self.directory.as_fd(), fresh, &self.name) {
            // A save from here to the next line is lost. A limit of file
            // systems without the exchange (NFS, some FUSE).
            Err(error) if swap::is_unsupported(error) => {
                swap::replace(self.directory.as_fd(), fresh, &self.name)
            }
            swapped => swapped,
        }
    }

    /// Puts the file that came out back into place. It is the person's: another
    /// file, a link, or one that is written right now. If what comes out this
    /// time is not our own text either, the person has saved once more, and that
    /// file is the one to put back.
    fn put_back(&self, fresh: &Fresh, at: &mut dyn FnMut(Step)) -> Result<(), UpdateError> {
        let name = &fresh.name;
        // What is in place now; it should come out.
        let mut placed = Placed::Ours;
        loop {
            at(Step::PutBack);
            let incoming = identity(&self.directory, name);
            match swap::exchange(self.directory.as_fd(), name, &self.name) {
                Ok(Swapped::Exchanged) => {}
                // Moved aside by an editor that is about to write a new one.
                Ok(_) => match swap::create(self.directory.as_fd(), name, &self.name) {
                    Ok(Swapped::Created) => return Ok(()),
                    Ok(_) => continue,
                    Err(error) => return Err(not_written(error)),
                },
                Err(error) => return Err(not_written(error)),
            }
            let came_out = match placed {
                Placed::Ours => self.is_unchanged(name, Some(&fresh.current)),
                // An older save of the person, which the newer one replaces.
                Placed::Theirs(older) => identity(&self.directory, name) == older,
            };
            if came_out {
                return self.discard(name);
            }
            placed = Placed::Theirs(incoming);
        }
    }

    fn discard(&self, name: &OsStr) -> Result<(), UpdateError> {
        match rustix::fs::unlinkat(&self.directory, name, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(error) => Err(not_written(error)),
        }
    }

    /// The new name has to survive a power cut like the text. A file system
    /// that cannot sync a directory has written all it can.
    fn sync(&self) {
        let _ = rustix::fs::fsync(&self.directory);
    }

    /// `.config.toml.<new text>-<replaced text>.wallarium`: marks of both
    /// texts, so that [`Self::recover`] can tell whose text is inside.
    fn fresh_name(&self, text: &[u8], replaced: &[u8]) -> OsString {
        let mut name = self.fresh_prefix();
        name.push(format!(
            "{:016x}-{:016x}{FRESH_SUFFIX}",
            mark(text),
            mark(replaced)
        ));
        name
    }

    fn fresh_prefix(&self) -> OsString {
        let mut prefix = OsString::from(".");
        prefix.push(&self.name);
        prefix.push(".");
        prefix
    }

    /// Cleans up after a program that ended in the middle of an update. Its
    /// file holds our own text, or the replaced one, or, if the person saved at
    /// that very moment, theirs: that one goes back into place.
    fn recover(&self) -> Result<(), UpdateError> {
        let prefix = self.fresh_prefix();
        let entries = rustix::fs::Dir::read_from(&self.directory).map_err(not_written)?;
        for entry in entries {
            let entry = entry.map_err(not_written)?;
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            let Some((ours, replaced)) = marks(name, &prefix) else {
                continue;
            };
            let mark_of = |name| {
                let file = open_regular(&self.directory, name).ok().flatten()?;
                Some(mark(&text(&file).ok()?))
            };
            let left = mark_of(name);
            let known = [ours, replaced, mark(b"")].map(Some).contains(&left);
            // Still our text in place: nobody has saved since.
            if !known && mark_of(&self.name) == Some(ours) {
                swap::replace(self.directory.as_fd(), name, &self.name).map_err(not_written)?;
            } else {
                self.discard(name)?;
            }
        }
        Ok(())
    }
}

/// A file and the text that was read from it.
struct Current {
    file: File,
    text: Vec<u8>,
}

impl Current {
    fn identity(&self) -> Identity {
        let info = rustix::fs::fstat(&self.file).expect("an open file has a state");
        identity_of(&info)
    }
}

/// Our new text under its temporary name.
struct Fresh {
    name: OsString,
    current: Current,
}

/// Whose file a swap has put into place.
enum Placed {
    Ours,
    Theirs(Option<Identity>),
}

/// Tells files apart as long as one of them is open.
type Identity = (u64, u64);

fn identity_of(info: &Stat) -> Identity {
    // The width of the fields differs between systems.
    fn wide(number: impl TryInto<u64>) -> u64 {
        number.try_into().unwrap_or(u64::MAX)
    }
    (wide(info.st_dev), wide(info.st_ino))
}

/// The entry `name` itself, a link not followed.
fn identity(directory: &OwnedFd, name: &OsStr) -> Option<Identity> {
    let info = rustix::fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
    Some(identity_of(&info))
}

const FRESH_SUFFIX: &str = ".wallarium";

/// The marks in a name of [`Place::fresh_name`].
fn marks(name: &OsStr, prefix: &OsStr) -> Option<(u64, u64)> {
    let marks = name.as_bytes().strip_prefix(prefix.as_bytes())?;
    let marks = marks.strip_suffix(FRESH_SUFFIX.as_bytes())?;
    let (text, replaced) = std::str::from_utf8(marks).ok()?.split_once('-')?;
    let mark = |hex| u64::from_str_radix(hex, 16).ok();
    Some((mark(text)?, mark(replaced)?))
}

/// FNV-1a. It only tells apart texts of one file, and must mean the same in the
/// next release of the program.
fn mark(text: &[u8]) -> u64 {
    text.iter().fold(0xcbf2_9ce4_8422_2325, |mark, byte| {
        (mark ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn parent(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Opens a regular file without waiting on a FIFO or a device.
fn open_regular(directory: &OwnedFd, name: &OsStr) -> Result<Option<File>, ReadError> {
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let file = match rustix::fs::openat(directory, name, flags, Mode::empty()) {
        Ok(file) => File::from(file),
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(io::Error::from(error).into()),
    };
    if file.metadata()?.is_file() {
        Ok(Some(file))
    } else {
        Err(ReadError::NotAFile)
    }
}

/// What [`finished_text`] found.
enum Finished {
    Text(Vec<u8>),
    /// Somebody is writing into the file.
    NotYet(Busy),
}

/// A file somebody writes into, with the report of its close, if there can be one.
struct Busy(Option<CloseWatch>);

/// The whole text, unless somebody writes into the file.
fn finished_text(file: &File) -> Result<Finished, ReadError> {
    // Before the lease is asked for: a close in between is not missed.
    let closed = CloseWatch::new(file).ok();
    match lease::take(file) {
        // Nobody writes, and nobody can begin to while the lease is held.
        Lease::Taken(_lease) => text(file).map(Finished::Text),
        Lease::Writing => Ok(Finished::NotYet(Busy(closed))),
        // A text that did not change while it was read is the best to be had.
        Lease::Unsupported => {
            let before = stamp(file)?;
            let text = text(file)?;
            Ok(if stamp(file)? == before {
                Finished::Text(text)
            } else {
                Finished::NotYet(Busy(None))
            })
        }
    }
}

/// How long to wait before the next look at a busy file. A report of its close
/// ends the wait, but comes a moment before the file is free, so it can pass
/// between two looks. Only while an editor has the file open.
struct Patience(Duration);

impl Default for Patience {
    fn default() -> Self {
        Self(Duration::from_millis(1))
    }
}

impl Patience {
    const LONGEST: Duration = Duration::from_secs(1);

    fn wait(&mut self, busy: &Busy, waker: &Waker) -> Result<(), ReadError> {
        let woken = match &busy.0 {
            Some(closed) => closed.wait(self.0, waker) == Waited::Woken,
            None => waker.wait(self.0),
        };
        self.0 = (self.0 * 2).min(Self::LONGEST);
        if woken {
            Err(ReadError::Interrupted)
        } else {
            Ok(())
        }
    }
}

fn text(mut file: &File) -> Result<Vec<u8>, ReadError> {
    use std::io::Seek;
    file.rewind()?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(ReadError::TooLarge);
    }
    Ok(bytes)
}

fn stamp(file: &File) -> io::Result<(i64, i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    let info = file.metadata()?;
    Ok((info.size().cast_signed(), info.mtime(), info.mtime_nsec()))
}

/// Gives `fresh` the mode, group and access list of `old`.
fn copy_access(old: &File, fresh: &File) -> io::Result<()> {
    let info: Stat = rustix::fs::fstat(old)?;
    let group = rustix::process::Gid::from_raw(info.st_gid);
    // A group the user is not in cannot be kept; then it gets no access either.
    let kept = rustix::fs::fchown(fresh, None, Some(group)).is_ok();
    let mut mode = Mode::from_raw_mode(info.st_mode);
    if !kept {
        mode.remove(Mode::RWXG);
    }
    rustix::fs::fchmod(fresh, mode)?;
    #[cfg(target_os = "linux")]
    if kept {
        const ACCESS_LIST: &str = "system.posix_acl_access";
        let mut list = [0_u8; 4096];
        if let Ok(length @ 1..) = rustix::fs::fgetxattr(old, ACCESS_LIST, &mut list) {
            let flags = rustix::fs::XattrFlags::empty();
            rustix::fs::fsetxattr(fresh, ACCESS_LIST, &list[..length], flags)?;
        }
    }
    Ok(())
}

/// The refusals that mean the file is not for us to change.
fn refused(error: &io::Error) -> Option<UpdateError> {
    let refusal = [
        Errno::ACCESS,
        Errno::PERM,
        Errno::ROFS,
        // The file itself is a mount point: it cannot change places.
        Errno::BUSY,
    ];
    let code = error.raw_os_error()?;
    refusal
        .iter()
        .any(|refusal| refusal.raw_os_error() == code)
        .then_some(UpdateError::ReadOnly)
}

fn not_written(error: Errno) -> UpdateError {
    let error = io::Error::from(error);
    refused(&error).unwrap_or(UpdateError::Io(error))
}

#[cfg(test)]
#[path = "tests/file.rs"]
mod tests;
