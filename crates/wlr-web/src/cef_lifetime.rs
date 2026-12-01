use std::time::Duration;

/// Process lifetime policy; continuous sessions retain independent liveness deadlines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CefLifetime {
    /// Automatically close after the explicitly bounded trial duration.
    Bounded(Duration),
    /// Run until stopped, while enforcing startup, heartbeat and shutdown deadlines.
    Continuous,
}
