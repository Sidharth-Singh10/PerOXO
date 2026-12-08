//! Isolated SQLite WAL admission journal for PerOXO.
//!
//! This crate is an **evaluation core**: it is not connected to production
//! messaging, no Tokio actor depends on it, and no production-quality or
//! Phase D claim is made. The owner must call it from a dedicated blocking
//! thread with one writer connection. The data directory is expected to be
//! operator-owned and restricted (for example 0700, owned by the service
//! user); this crate does not implement a general secure-filesystem engine.
//!
//! `initialize` is an explicit administrative/test-only operation; `open` and
//! `open_existing` never create a database. Publication is a synthetic,
//! stream-local evaluation proof (`simulate_publish_*`), not proof of a
//! Scylla-confirmed production mirror or projection. Payload reclamation
//! requires that proof and the published stream watermark.

pub mod checkpoint;
pub mod config;
pub mod journal;
pub mod schema;
pub mod storage;
pub mod workload;
