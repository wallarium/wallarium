use std::{convert::Infallible, task::Waker, time::Duration};

use super::DesktopError;
use crate::IdleSnapshot;

/// No X11 idle source is available on this operating system.
pub struct Monitor {
    never: Infallible,
}

impl Monitor {
    /// No X11 idle source is available on this operating system.
    ///
    /// # Errors
    /// Always returns [`DesktopError::Unsupported`].
    pub fn start(
        _display: String,
        _timeout: Duration,
        _wake: Option<Waker>,
    ) -> Result<Self, DesktopError> {
        Err(DesktopError::Unsupported)
    }

    /// The latest observation.
    pub fn snapshot(&self) -> IdleSnapshot {
        match self.never {}
    }
}
