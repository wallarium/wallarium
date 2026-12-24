//! File leases (`fcntl(2)`, `F_SETLEASE`): the kernel's word that nobody has a
//! file open for writing, and that nobody can open it so while the lease is held.
#![allow(
    unsafe_code,
    reason = "one fcntl request without a safe wrapper in rustix"
)]

use std::{fs::File, os::fd::AsRawFd};

/// `fcntl(2)`: which signal tells about a broken lease. The same on every Linux;
/// libc names it for one architecture only.
const F_SETSIG: libc::c_int = 10;

/// What the kernel said.
pub(super) enum Lease<'a> {
    /// Nobody writes.
    Taken(Held<'a>),
    /// Somebody has the file open for writing.
    Writing,
    /// No leases on this file system, or on a file of another owner.
    Unsupported,
}

/// A lease until it is dropped. Hold it only while reading: whoever opens the
/// file for writing waits for its end.
pub(super) struct Held<'a>(&'a File);

pub(super) fn take(file: &File) -> Lease<'_> {
    // The kernel tells the holder about a waiting writer with a signal. The
    // usual one, SIGIO, would end the process; SIGURG is ignored unless asked
    // for. The lease is given back in a moment in any case.
    if set(file, F_SETSIG, libc::SIGURG).is_err() {
        return Lease::Unsupported;
    }
    match set(file, libc::F_SETLEASE, libc::F_RDLCK) {
        Ok(()) => Lease::Taken(Held(file)),
        Err(libc::EAGAIN) => Lease::Writing,
        Err(_) => Lease::Unsupported,
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        // It cannot fail for a held lease, and closing the file ends it too.
        let _ = set(self.0, libc::F_SETLEASE, libc::F_UNLCK);
    }
}

fn set(file: &File, request: libc::c_int, value: libc::c_int) -> Result<(), libc::c_int> {
    // SAFETY: both requests take one integer and no pointer, and the
    // descriptor is open for as long as `file` is borrowed.
    let done = unsafe { libc::fcntl(file.as_raw_fd(), request, value) };
    if done == -1 {
        Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))
    } else {
        Ok(())
    }
}
