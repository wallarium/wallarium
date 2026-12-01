use std::fmt;

/// Finite double-precision vector; construction validates every component.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Vec3([f64; 3]);

impl Vec3 {
    /// Rejects NaN and infinity without coercion or clamping.
    pub fn new(x: f64, y: f64, z: f64) -> Result<Self, ScriptError> {
        let components = [x, y, z];
        if components.iter().all(|n| n.is_finite()) {
            Ok(Self(components))
        } else {
            Err(ScriptError::InvalidResult)
        }
    }

    #[must_use]
    pub fn components(self) -> [f64; 3] {
        self.0
    }

    /// Checked conversion for the existing renderer's f32 uniform boundary.
    pub fn to_f32(self) -> Result<[f32; 3], ScriptError> {
        if self.0.iter().any(|n| n.abs() > f64::from(f32::MAX)) {
            return Err(ScriptError::InvalidResult);
        }
        Ok(self.0.map(|n| n as f32))
    }
}

/// Integer milliseconds representable exactly by JavaScript numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockSnapshot(u64);
impl ClockSnapshot {
    pub fn new(milliseconds: u64) -> Result<Self, ScriptError> {
        if milliseconds < (1_u64 << 53) {
            Ok(Self(milliseconds))
        } else {
            Err(ScriptError::InvalidClock)
        }
    }
    #[must_use]
    pub fn milliseconds(self) -> u64 {
        self.0
    }
}

/// Authored property coordinates. The host binds these to a typed target;
/// they never identify a raw GPU pass or grant mutation authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PropertyId {
    pub object: u64,
    pub effect: u64,
    pub pass: u64,
}

/// Echoed unchanged across an in-flight transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransactionId {
    pub generation: u64,
    pub sequence: u64,
    pub base_revision: u64,
    pub property: PropertyId,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TickInput {
    pub transaction: TransactionId,
    pub value: Vec3,
    pub clock: ClockSnapshot,
}

/// Fixed-size candidate. The VM never mutates the scene itself.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Assignment {
    pub transaction: TransactionId,
    pub value: Vec3,
}

/// Bounded error codes; hostile exception messages never cross the boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScriptError {
    SourceLimit,
    InvalidClock,
    InvalidLimits,
    InvalidResult,
    UnsupportedAsync,
    Engine,
    MemoryLimit,
    BudgetExceeded,
    BudgetClockUnavailable,
    Stopped,
    Busy,
    Faulted,
    StaleTransaction,
}
impl fmt::Display for ScriptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::SourceLimit => "script source exceeds limit",
            Self::InvalidClock => "script clock is outside exact integer range",
            Self::InvalidLimits => "script limits are invalid",
            Self::InvalidResult => "script result has invalid type, shape or numeric range",
            Self::UnsupportedAsync => "asynchronous scripts are unsupported",
            Self::Engine => "script compilation or execution failed",
            Self::MemoryLimit => "script allocation failed",
            Self::BudgetExceeded => "script execution budget exceeded",
            Self::BudgetClockUnavailable => "script execution budget clock unavailable",
            Self::Stopped => "script instance stopped",
            Self::Busy => "script transaction awaits commit",
            Self::Faulted => "script instance faulted",
            Self::StaleTransaction => "script transaction identity is stale",
        })
    }
}
impl std::error::Error for ScriptError {}
