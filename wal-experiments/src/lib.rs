//! Isolated Stage 0.5 storage evaluation harness.
//!
//! Not a production storage abstraction: no service depends on this crate, it
//! has no workspace membership, and it is not installed in any image.

pub mod engine;
pub mod format;
pub mod journal;
pub mod sqlite_engine;
pub mod workload;
