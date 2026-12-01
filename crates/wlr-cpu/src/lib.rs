//! Worker CPU selection, shared frame execution, and frame budgeting.

pub mod budget;
pub mod frame_pool;
mod worker_set;

pub use worker_set::{WorkerSet, worker_set};
