//! Shared, deliberately small interface for the two Stage 0.5 prototypes.
//!
//! This is an experiment interface, not a production storage abstraction. It
//! exists only so both engines execute the same logical workload and can be
//! audited by the same oracle.

use std::fmt;

pub const FLAG_SETTLED: u8 = 0b0000_0011; // MIRRORED | PERSISTED

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StreamKey(pub [u8; 32]);

#[derive(Debug, Clone)]
pub struct AdmissionRequest {
    pub project_id: String,
    pub sender_id: String,
    pub destination_id: String,
    pub kind: u8,
    pub client_message_id: [u8; 16],
    pub tick_100ns: u64,
    pub received_at_ms: i64,
    pub content: Vec<u8>,
    pub payload_fingerprint: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admission {
    pub admission_seq: i64,
    pub stream_seq: i64,
    pub server_message_id: [u8; 16],
    pub payload_fingerprint: [u8; 32],
    pub stream_key: StreamKey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmitOutcome {
    /// A new logical message was assigned canonical coordinates.
    Accepted(Admission),
    /// The same client key and same payload already exist: no new assignment.
    Duplicate(Admission),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineError {
    /// Same client key, different payload or scope. Never overwritten.
    Conflict { client_message_id: [u8; 16] },
    /// The append/commit contract failed; the engine refuses further work.
    Halted(String),
    /// A completion targeted a binding that does not exist or does not match.
    UnknownCompletion { admission_seq: i64 },
    Io(String),
    Corrupt(String),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for EngineError {}

pub type EngineResult<T> = Result<T, EngineError>;

#[derive(Debug, Clone, Default)]
pub struct RecoveryReport {
    pub segments: usize,
    pub frames: u64,
    pub admits: u64,
    pub completes: u64,
    pub duplicate_admits: u64,
    pub torn_tail_bytes: u64,
    pub safe_offset: u64,
    pub elapsed_ns: u128,
}

#[derive(Debug, Clone, Default)]
pub struct EngineStats {
    pub admits: u64,
    pub duplicates: u64,
    pub conflicts: u64,
    pub completed: u64,
    pub recovery: Option<RecoveryReport>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lookup {
    pub admission_seq: i64,
    pub stream_seq: i64,
    pub server_message_id: [u8; 16],
    pub payload_fingerprint: [u8; 32],
    pub flags: u8,
}

pub trait Engine {
    fn admit(&mut self, request: AdmissionRequest) -> EngineResult<AdmitOutcome>;

    /// Applies one completion batch. Both engines use the same trigger.
    fn complete(&mut self, targets: &[(i64, [u8; 16], [u8; 32])], flags: u8)
        -> EngineResult<()>;

    fn lookup_client(&self, stream_key: &[u8; 32], client_message_id: &[u8; 16])
        -> Option<Lookup>;

    fn lookup_admission(&self, admission_seq: i64) -> Option<Lookup>;

    fn stats(&self) -> &EngineStats;

    fn recovery(&self) -> Option<&RecoveryReport>;

    fn durable_frame_count(&self) -> u64;

    fn data_bytes(&self) -> u64;

    fn flush(&mut self) -> EngineResult<()>;

    fn name(&self) -> &'static str;
}
