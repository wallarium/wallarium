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
//! between, and the edit is made again on that text, forward, until what comes
//! out is our own. Symbolic links stay, and so do mode, group and access list
//! (decision `architecture/settings-edits-cut-into-text`).

use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::{ffi::OsStrExt, fs::DirBuilderExt},
    },
    path::{Path, PathBuf},
};

use rustix::{
    fs::{AtFlags, FlockOperation, Mode, OFlags, Stat},
    io::Errno,
};
use wlr_control::path_watch::{CloseWatch, Waker};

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
    Swap,
    /// The files have changed places; what came out is not read yet.
    Check,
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
        let place = Place::find(&self.path)?;
        let file = place.open()?.ok_or(ReadError::Missing)?;
        finished_text(&file, waker)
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
    /// See [`UpdateError`]. The person's text is in the file in every case but
    /// one: after [`ReadError::Interrupted`] it lies beside, and the next update
    /// puts it back.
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
        loop {
            let place = Place::find_or_create(&self.path)?;
            let done = place.update(last_good, changes, waker, at)?;
            // A link was put elsewhere meanwhile: the edit belongs there.
            if let Some(result) = done
                && place.is_at(&self.path)
            {
                return result;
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

/// The directory and the name the path leads to, links followed.
struct Place {
    directory: OwnedFd,
    name: OsString,
}

impl Place {
    /// [`SettingsFile::update`] at this place. `None`: a link was put here
    /// meanwhile, and nothing is written.
    fn update(
        &self,
        last_good: &str,
        changes: &[Change],
        waker: &Waker,
        at: &mut dyn FnMut(Step),
    ) -> Result<Option<Result<String, UpdateError>>, UpdateError> {
        // The service and the window take turns. A file system without locks
        // leaves them to the swap below, which loses nothing either.
        let _turn = self.lock();
        self.recover(waker)?;

        at(Step::Read);
        let mut base = last_good.as_bytes().to_vec();
        // What the swap should bring out: the text the edit was made for.
        let mut expected = self.read_text(waker)?;
        if let Some(text) = &expected {
            base.clone_from(text);
        }
        let mut written = false;
        loop {
            let (text, problems) = match changed(&base, changes) {
                Ok(text) => (text.into_bytes(), None),
                // The person has saved a text with errors over ours: it is put
                // back as it is. Before the first swap there is nothing to undo.
                Err(problems) if written => (base.clone(), Some(problems)),
                Err(problems) => return Err(UpdateError::Invalid(problems)),
            };
            if expected.as_deref().unwrap_or_default() != text {
                let fresh = self.prepare(&text, expected.as_deref().unwrap_or_default())?;
                at(Step::Swap);
                let swapped = if self.exists() {
                    self.exchange(&fresh, expected.as_deref(), waker)?
                } else {
                    self.create(&fresh)?
                };
                match swapped {
                    Swapped::Created => {}
                    Swapped::Moved => {
                        // The file came or went meanwhile. If it went, the
                        // text at hand is still the latest one.
                        self.discard(&fresh)?;
                        expected = self.read_text(waker)?;
                        if let Some(text) = &expected {
                            base.clone_from(text);
                        }
                        continue;
                    }
                    Swapped::Exchanged => {
                        if self.is_link(&fresh) {
                            // Not a text of anybody: the link goes back.
                            self.exchange(&fresh, None, waker)?;
                            self.discard(&fresh)?;
                            return Ok(None);
                        }
                        written = true;
                        at(Step::Check);
                        let out = match self.displaced(&fresh, waker) {
                            Ok(out) => out,
                            Err(error) => {
                                if !matches!(error, UpdateError::Read(ReadError::Interrupted)) {
                                    self.put_back(&fresh, &text, waker)?;
                                }
                                return Err(error);
                            }
                        };
                        self.discard(&fresh)?;
                        if !out.is_empty() && Some(&out) != expected.as_ref() {
                            expected = Some(text);
                            base = out;
                            continue;
                        }
                    }
                }
                self.sync();
            }
            return Ok(Some(match problems {
                Some(problems) => Err(UpdateError::Invalid(problems)),
                None => Ok(String::from_utf8(text).expect("an edit of a text is a text")),
            }));
        }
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

    fn lock(&self) -> Option<OwnedFd> {
        let lock = self.directory.try_clone().ok()?;
        loop {
            match rustix::fs::flock(&lock, FlockOperation::LockExclusive) {
                Ok(()) => return Some(lock),
                Err(Errno::INTR) => {}
                Err(_) => return None,
            }
        }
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

    fn read_text(&self, waker: &Waker) -> Result<Option<Vec<u8>>, ReadError> {
        let Some(file) = self.open()? else {
            return Ok(None);
        };
        // An empty file is no text: a cut save, or a full disk.
        Ok(Some(finished_text(&file, waker)?).filter(|text| !text.is_empty()))
    }

    /// Whether `path` still leads here.
    fn is_at(&self, path: &Path) -> bool {
        let id = |directory: &OwnedFd| {
            let info = rustix::fs::fstat(directory).ok()?;
            Some((info.st_dev, info.st_ino))
        };
        Self::find(path)
            .is_ok_and(|now| now.name == self.name && id(&now.directory) == id(&self.directory))
    }

    fn is_link(&self, name: &OsStr) -> bool {
        rustix::fs::statat(&self.directory, name, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|info| rustix::fs::FileType::from_raw_mode(info.st_mode).is_symlink())
    }

    fn exists(&self) -> bool {
        rustix::fs::statat(&self.directory, &self.name, AtFlags::SYMLINK_NOFOLLOW).is_ok()
    }

    /// Writes `text` into a new file beside, with the mode, group and access
    /// list of the file it is to replace.
    fn prepare(&self, text: &[u8], replaced: &[u8]) -> Result<OsString, UpdateError> {
        let old = open_regular(&self.directory, &self.name)?;
        if let Some(old) = &old {
            let info = rustix::fs::fstat(old)
                .map_err(io::Error::from)
                .map_err(UpdateError::Io)?;
            // The owner's own mark counts too: a swap would go around it.
            if info.st_uid != rustix::process::geteuid().as_raw()
                || !Mode::from_raw_mode(info.st_mode).contains(Mode::WUSR)
            {
                return Err(UpdateError::ReadOnly);
            }
        }
        let name = self.fresh_name(text, replaced);
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        let fresh = rustix::fs::openat(&self.directory, &name, flags, Mode::RUSR | Mode::WUSR)
            .map_err(not_written)?;
        let mut fresh = File::from(fresh);
        let filled = (|| {
            fresh.write_all(text)?;
            if let Some(old) = &old {
                copy_access(old, &fresh)?;
            }
            fresh.sync_all()
        })();
        if let Err(error) = filled {
            self.discard(&name)?;
            return Err(UpdateError::Io(error));
        }
        Ok(name)
    }

    /// Swaps the prepared file with the one in place, which should hold
    /// `expected`.
    fn exchange(
        &self,
        fresh: &OsStr,
        expected: Option<&[u8]>,
        waker: &Waker,
    ) -> Result<Swapped, UpdateError> {
        let swapped = swap::exchange(self.directory.as_fd(), fresh, &self.name);
        let swapped = swapped.or_else(|error| {
            if !swap::is_unsupported(error) {
                return Err(error);
            }
            // The last moment to notice a save; what comes after it is lost.
            // A limit of file systems without the exchange (NFS, some FUSE).
            if self.read_text(waker).ok().flatten().as_deref() != expected {
                return Ok(Swapped::Moved);
            }
            swap::replace(self.directory.as_fd(), fresh, &self.name)
        });
        swapped.map_err(|error| self.gave_up(fresh, error))
    }

    fn create(&self, fresh: &OsStr) -> Result<Swapped, UpdateError> {
        swap::create(self.directory.as_fd(), fresh, &self.name)
            .map_err(|error| self.gave_up(fresh, error))
    }

    fn gave_up(&self, fresh: &OsStr, error: Errno) -> UpdateError {
        match self.discard(fresh) {
            Ok(()) => not_written(error),
            Err(error) => error,
        }
    }

    /// What the swap brought out, once nobody writes into it any more.
    fn displaced(&self, name: &OsStr, waker: &Waker) -> Result<Vec<u8>, UpdateError> {
        match open_regular(&self.directory, name)? {
            Some(file) => Ok(finished_text(&file, waker)?),
            // Taken away by somebody else: nothing to compare with.
            None => Ok(Vec::new()),
        }
    }

    /// Undoes a swap that brought out a file we cannot read: it is the person's.
    fn put_back(&self, fresh: &OsStr, ours: &[u8], waker: &Waker) -> Result<(), UpdateError> {
        self.exchange(fresh, Some(ours), waker)?;
        if self.displaced(fresh, waker).is_ok_and(|out| out == ours) {
            self.discard(fresh)?;
        }
        Ok(())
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
    fn recover(&self, waker: &Waker) -> Result<(), UpdateError> {
        let prefix = self.fresh_prefix();
        let entries = rustix::fs::Dir::read_from(&self.directory).map_err(not_written)?;
        for entry in entries {
            let entry = entry.map_err(not_written)?;
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            let Some((text, replaced)) = marks(name, &prefix) else {
                continue;
            };
            let left = mark(&self.displaced(name, waker)?);
            if left != text && left != replaced && left != mark(b"") {
                let current = self.read_text(waker)?.map(|text| mark(&text));
                // Still our text: nobody has saved since.
                if current == Some(text) {
                    swap::replace(self.directory.as_fd(), name, &self.name).map_err(not_written)?;
                    continue;
                }
            }
            self.discard(name)?;
        }
        Ok(())
    }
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

/// The whole text, once nobody writes into the file.
fn finished_text(file: &File, waker: &Waker) -> Result<Vec<u8>, ReadError> {
    loop {
        // Before the lease is asked for: a close in between is not missed.
        let closed = CloseWatch::new(file);
        match (lease::take(file), closed) {
            // Nobody writes, and nobody can begin to while the lease is held.
            (Lease::Taken(_lease), _) => return text(file),
            (Lease::Writing, Ok(closed)) => {
                if !closed.wait(waker) {
                    return Err(ReadError::Interrupted);
                }
            }
            // No leases here, or nothing to wait with: a text that did not
            // change while it was read is the best to be had.
            (Lease::Unsupported, _) | (Lease::Writing, Err(_)) => {
                let before = stamp(file)?;
                let text = text(file)?;
                if stamp(file)? == before {
                    return Ok(text);
                }
            }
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
