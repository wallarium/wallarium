use std::{convert::Infallible, task::Waker};

use super::{DesktopError, PlasmaEndpoint};
use crate::DesktopStacking;

/// There is no Plasma desktop to hold on this operating system.
pub struct PlasmaDesktop {
    never: Infallible,
}

impl PlasmaDesktop {
    /// There is no Plasma desktop to hold on this operating system.
    ///
    /// # Errors
    /// Always returns [`DesktopError::Unsupported`].
    pub fn start(_endpoint: PlasmaEndpoint, _wake: Waker) -> Result<Self, DesktopError> {
        Err(DesktopError::Unsupported)
    }

    /// Where the wallpaper of `output` stands.
    pub fn stacking(&self, _output: &str) -> Option<DesktopStacking> {
        match self.never {}
    }
}
