//! Bounded authored-source normalization and CPU compiler leaf.

pub mod compiler;
mod equivalence;
pub mod frontend;
pub(crate) mod input;
pub mod model;
pub(crate) mod native;
pub(crate) mod pass;
pub(crate) mod prefetch;
pub(crate) mod sampling;
pub mod worker;

#[doc(hidden)]
pub use prefetch::{with_scene_shader_prefetch_budget, with_scene_shader_prefetch_threads};
