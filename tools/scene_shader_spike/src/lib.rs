//! Isolated authored shader compiler spike; no production engine integration.

pub mod compiler;
pub mod frontend;
#[cfg(feature = "gpu")]
pub mod gpu;
pub mod input;
pub mod model;
pub mod oracle;
pub mod worker;
