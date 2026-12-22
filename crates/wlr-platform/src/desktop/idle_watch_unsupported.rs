use std::{convert::Infallible, task::Waker, time::Duration};

use super::{DesktopError, IdleSource};
use crate::IdleSnapshot;

/// No desktop idle source is available on this operating system.
pub struct IdleWatch {
    never: Infallible,
}

impl IdleWatch {
    /// No desktop idle source is available on this operating system.
    ///
    /// # Errors
    /// Always returns [`DesktopError::Unsupported`].
    pub fn start(
        _source: IdleSource,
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
