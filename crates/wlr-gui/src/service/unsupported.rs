//! Other operating systems: no service adapter; [`super::capability`] answers
//! unavailable, so a [`super::Service`] is never made.

use std::{convert::Infallible, time::Duration};

use super::{Action, Outcome, ServiceError};

/// Never constructed: a [`super::Service`] cannot exist here.
///
/// A struct with a private uninhabited field, not an empty enum: outside this
/// module it is not visibly uninhabited, so the shared `Service` code does not
/// turn into "unreachable" warnings on these systems.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Never(Infallible);

impl Never {
    pub(super) fn unit(&self) -> &str {
        match self.0 {}
    }

    pub(super) fn run(&self, _action: Action, _timeout: Duration) -> Result<Outcome, ServiceError> {
        match self.0 {}
    }
}
