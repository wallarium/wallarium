//! `lease` where the system has none.

use std::{convert::Infallible, fs::File};

/// What the kernel said.
#[allow(dead_code, reason = "only Linux gives leases")]
pub(super) enum Lease {
    /// Never here.
    Taken(Infallible),
    /// Never here.
    Writing,
    /// No leases on this system.
    Unsupported,
}

pub(super) fn take(_file: &File) -> Lease {
    Lease::Unsupported
}
