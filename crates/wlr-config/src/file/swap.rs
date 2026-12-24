//! Changing places of two files in one directory, each in one step.

use std::{ffi::OsStr, os::fd::BorrowedFd};

use rustix::{
    fs::{AtFlags, RenameFlags, linkat, renameat, renameat_with, unlinkat},
    io::Errno,
};

/// What a step did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Swapped {
    /// The new file is in place, the old one under the name of the new.
    Exchanged,
    /// The new file is in place, and nothing came out.
    Created,
    /// Nothing: the file in place came or went, or has another text.
    Moved,
}

/// `fresh` and `name` change places.
pub(super) fn exchange(
    directory: BorrowedFd<'_>,
    fresh: &OsStr,
    name: &OsStr,
) -> Result<Swapped, Errno> {
    match renameat_with(directory, fresh, directory, name, RenameFlags::EXCHANGE) {
        Ok(()) => Ok(Swapped::Exchanged),
        Err(Errno::NOENT) => Ok(Swapped::Moved),
        Err(error) => Err(error),
    }
}

/// `fresh` becomes `name`, which must not exist.
pub(super) fn create(
    directory: BorrowedFd<'_>,
    fresh: &OsStr,
    name: &OsStr,
) -> Result<Swapped, Errno> {
    let mut done = renameat_with(directory, fresh, directory, name, RenameFlags::NOREPLACE);
    if done.is_err_and(is_unsupported) {
        done = linkat(directory, fresh, directory, name, AtFlags::empty())
            .and_then(|()| unlinkat(directory, fresh, AtFlags::empty()));
    }
    match done {
        Ok(()) => Ok(Swapped::Created),
        Err(Errno::EXIST) => Ok(Swapped::Moved),
        Err(error) => Err(error),
    }
}

/// `fresh` becomes `name` and what was there is gone.
pub(super) fn replace(
    directory: BorrowedFd<'_>,
    fresh: &OsStr,
    name: &OsStr,
) -> Result<Swapped, Errno> {
    renameat(directory, fresh, directory, name).map(|()| Swapped::Created)
}

/// The file system or the kernel does not know the step. On Linux
/// `EOPNOTSUPP` is the same number as `ENOTSUP`.
pub(super) fn is_unsupported(error: Errno) -> bool {
    [Errno::INVAL, Errno::NOSYS, Errno::NOTSUP, Errno::OPNOTSUPP].contains(&error)
}
