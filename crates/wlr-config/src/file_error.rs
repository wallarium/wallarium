//! Why the settings file could not be read or written.

use std::io;

use crate::{MAX_BYTES, Problem};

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
    /// Others kept it busy for as long as the caller waits. Nothing is wrong
    /// with the file: ask again.
    #[error("{0}")]
    Busy(Busy),
    /// The wait for others was ended by the [`Waker`](wlr_control::socket_watch::Waker).
    #[error("interrupted while the file was busy")]
    Interrupted,
    /// Everything else.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Who keeps the settings file busy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Busy {
    /// A program has it open for writing.
    #[error("another program is writing into the file")]
    Written,
    /// The other program of ours is at it.
    #[error("the other program of Wallarium is writing the file")]
    Turn,
    /// Somebody saves it again and again.
    #[error("the file is saved again and again")]
    Saved,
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
