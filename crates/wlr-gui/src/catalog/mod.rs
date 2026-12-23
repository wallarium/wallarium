//! The wallpaper catalog: Steam libraries, user folders, parsing, caches and queries.
//!
//! The engine never scans libraries (`docs/product.md`); this module is where the
//! picker finds projects and hands their absolute paths to the manager.

pub mod cache;
pub mod compat;
pub mod library;
pub mod project;
pub mod query;
pub mod scan;
pub mod search;
pub mod steam;
