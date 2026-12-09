//! Local admission journal on SQLite WAL.
//!
//! One writer connection owns every admission, settlement, quarantine and
//! reclamation transaction. A separate connection performs bounded background
//! checkpoints. Nothing in this module is connected to a production actor or
//! the network. The core is an evaluation build until the acceptance campaign
//! and deployment wiring are separately approved.
//!
//! Contract:
//! * an explicit `initialize` creates a new authority; `open`/`open_existing`
//!   never create one;
//! * one admission transaction atomically arbitrates the exact scoped identity,
//!   allocates global/dense/stream/clock positions, and stores the immutable
//!   envelope;
//! * only a successful `COMMIT` returns acceptance; a commit-time I/O error is
//!   ambiguous, because SQLite WAL NORMAL can append the commit frame before
//!   failing to publish it to the shared WAL index;
//! * an ambiguous commit is classified by reading the exact identity key; the
//!   read is never an acceptance acknowledgement, and `None` on the same
//!   connection is not proof that the commit rolled back;
//! * completion transitions are explicit and monotonic;
//! * payload reclamation requires a stream-local contiguous publication proof;
//! * storage pressure fails closed and rejects new admissions without
//!   discarding accepted work.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use sha2::{Digest, Sha256};

use crate::checkpoint::{
    CheckpointStats, CheckpointStopReport, CheckpointWorker, FinalCheckpointReport, ResetHandoff,
};
use crate::config::{
    APPLICATION_ID, ConfigError, JournalConfig, RuntimeInfo, apply_pragmas_with,
    check_runtime_version, pragma_i64, pragma_text, verify_directory,
};
use crate::schema::{
    self, ClockState, Meta, STATE_ADMITTED, STATE_PERSISTED, STATE_PUBLISHED, STATE_QUARANTINED,
    SchemaError,
};
use crate::storage::{
    free_disk_bytes, sidecar_path, total_storage_bytes, try_file_size, try_required_file_size,
};

pub const KIND_DIRECT: u8 = 1;
pub const KIND_ROOM: u8 = 2;
pub const MAX_ID_LEN: usize = 128;
pub const MAX_CONTENT_BYTES: usize = 16_000;
/// Production gateway limit: Unicode scalar values, not UTF-8 bytes.
pub const MAX_CONTENT_CHARS: usize = 4_000;
pub const GREGORIAN_OFFSET_100NS: u64 = 0x01B2_1DD2_1381_4000;
pub const MAX_TICK_100NS: u64 = (1u64 << 60) - 1;
pub const MAX_SETTLE_BATCH: usize = 1_024;
pub const MAX_PENDING_PAGE: usize = 1_024;
pub const MAX_RECLAIM_BATCH: usize = 4_096;
/// Conservative fixed cost per retained record: row/index metadata, identity
/// locator, WAL/SHM entry and one page-granular write amplification unit.
pub const ADMISSION_RECORD_FIXED_BYTES: u64 = 2_048;
const UPDATE_IDENTITY_STATUS_BY_ADMISSION_SQL: &str =
    "UPDATE identities SET status = max(status, ?1) WHERE admission_seq = ?2";
const PUBLISH_IDENTITY_STATUS_SQL: &str = "UPDATE identities SET status = 3
     WHERE status < 3 AND admission_seq IN (
         SELECT admission_seq FROM pending INDEXED BY pending_stream
         WHERE project_id = ?1 AND kind = ?2 AND party_a = ?3 AND party_b = ?4
           AND stream_seq > ?5 AND stream_seq <= ?6 AND state = 3
     )";
/// Newly covered publication interval `(published, through]`. Every statement
/// below filters on both bounds; the read statements bind the lower then upper
/// bound as (?5, ?6), and the UPDATE binds them as (?7, ?8) after its SET
/// values. Replay never rescans the immutable published prefix.
const PUBLISH_OFFENDING_SQL: &str = "SELECT admission_seq FROM pending
     WHERE project_id = ?1 AND kind = ?2 AND party_a = ?3 AND party_b = ?4
       AND stream_seq > ?5 AND stream_seq <= ?6 AND state NOT IN (?7, ?8)
     ORDER BY stream_seq LIMIT 1";
const PUBLISH_INTERVAL_COUNT_SQL: &str = "SELECT COUNT(*) FROM pending
     WHERE project_id = ?1 AND kind = ?2 AND party_a = ?3 AND party_b = ?4
       AND stream_seq > ?5 AND stream_seq <= ?6";
const PUBLISH_INTERVAL_CHARGE_SQL: &str = "SELECT COALESCE(SUM(resource_charge_bytes), 0), COUNT(*)
     FROM pending INDEXED BY pending_stream
     WHERE project_id = ?1 AND kind = ?2 AND party_a = ?3 AND party_b = ?4
       AND stream_seq > ?5 AND stream_seq <= ?6 AND state = ?7";
const PUBLISH_INTERVAL_UPDATE_SQL: &str = "UPDATE pending INDEXED BY pending_stream
     SET state = ?1, settled_at_ms = COALESCE(settled_at_ms, ?2)
     WHERE project_id = ?3 AND kind = ?4 AND party_a = ?5 AND party_b = ?6
       AND stream_seq > ?7 AND stream_seq <= ?8 AND state = ?9";
const RECLAIM_SELECT_SQL: &str = "SELECT p.admission_seq, p.payload_bytes FROM pending p      INDEXED BY pending_published_eligible      JOIN streams s ON s.project_id = p.project_id AND s.kind = p.kind        AND s.party_a = p.party_a AND s.party_b = p.party_b      WHERE p.state = 3 AND p.envelope IS NOT NULL        AND p.stream_seq <= s.published_through_seq      ORDER BY p.admission_seq LIMIT ?1";

#[derive(Debug, Clone)]
pub struct AdmissionRequest {
    pub project_id: String,
    pub sender_id: String,
    pub destination_id: String,
    pub kind: u8,
    pub client_message_id: [u8; 16],
    /// Compatibility fixture field, **ignored** for canonical identity and
    /// timestamp. The TimeUUID tick is allocated from the durable clock; a
    /// harness must not treat this value as canonical. It remains only so
    /// existing fixtures compile while they migrate.
    pub tick_100ns: u64,
    /// Compatibility fixture field, advisory only; ignored for identity.
    pub received_at_ms: i64,
    pub content: Vec<u8>,
    /// Optional caller-provided fingerprint. If present it must match the
    /// production-compatible fingerprint derived from scope and content.
    pub payload_fingerprint: Option<[u8; 32]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admission {
    pub admission_seq: i64,
    pub stream_seq: i64,
    pub server_message_id: [u8; 16],
    pub payload_fingerprint: [u8; 32],
    pub canonical_timestamp_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmitOutcome {
    Accepted(Admission),
    Duplicate(Admission),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lookup {
    pub admission_seq: i64,
    pub stream_seq: i64,
    pub server_message_id: [u8; 16],
    pub payload_fingerprint: [u8; 32],
    pub canonical_timestamp_ms: i64,
    pub status: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingEnvelope {
    pub admission_seq: i64,
    pub project_id: String,
    pub sender_id: String,
    pub kind: u8,
    pub destination_id: String,
    pub party_a: String,
    pub party_b: String,
    pub stream_seq: i64,
    pub client_message_id: [u8; 16],
    pub server_message_id: [u8; 16],
    pub canonical_timestamp_ms: i64,
    pub payload_fingerprint: [u8; 32],
    pub envelope: Option<Vec<u8>>,
    pub payload_bytes: i64,
    pub state: i64,
    pub admitted_at_ms: i64,
    pub settled_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResourceState {
    pub retained_envelope_bytes: u64,
    pub retained_envelope_records: i64,
    pub unsettled_charge_bytes: u64,
    pub unsettled_records: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPage {
    pub rows: Vec<PendingEnvelope>,
    /// Pass this value as `after_seq` to fetch the next page. `None` means the
    /// page was short and the scan is complete for the selected filter.
    pub next_after_seq: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct StreamPublication {
    pub project_id: String,
    pub kind: u8,
    pub party_a: String,
    pub party_b: String,
    pub through_stream_seq: i64,
}

/// Caller-supplied proof that a trusted chat-service P2 RPC verified the
/// contiguous remote projection head for one exact typed stream.
///
/// The journal does not perform or re-verify the remote RPC. The caller must
/// construct this only from a successful authenticated publication/read-back
/// whose returned head is `remote_stream.through_stream_seq` for exactly
/// `remote_stream`'s typed key. Local admission or persistence alone is **not**
/// remote proof and must never be supplied here.
///
/// The MVP contract is one exact admission binding, the P2 dataset epoch, and
/// one typed stream/head per operation. The core verifies the binding, the
/// epoch and typed stream match, and that the verified head covers the binding.
/// The head is corroborating evidence only: the exact row's `stream_seq` is
/// the sole local watermark advance, and it must be the next unpublished local
/// position or already covered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePublicationConfirmation {
    /// Exact local binding: `(admission_seq, server_message_id, payload_fingerprint)`.
    pub binding: SettleBinding,
    /// Dataset epoch presented to and verified by the P2 RPC.
    pub dataset_epoch: u64,
    /// Exact typed stream and the remote-verified contiguous head.
    pub remote_stream: StreamPublication,
}

#[derive(Debug, Clone, Default)]
pub struct PublicationReport {
    pub streams: usize,
    pub published_rows: usize,
    pub identity_status_ns: u128,
}

/// Result of an explicit persistence or quarantine settlement transition.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SettlementReport {
    pub transitioned: usize,
    pub already_settled: usize,
    pub identity_status_ns: u128,
}

#[derive(Debug, Clone, Default)]
pub struct JournalStats {
    pub admits: u64,
    pub duplicates: u64,
    pub conflicts: u64,
    pub settled_persisted: u64,
    pub settled_published: u64,
    pub quarantined: u64,
    pub reclaimed: u64,
    pub reclaim_runs: u64,
    pub identity_status_synced: u64,
    pub identity_status_ns: u128,
    pub resource_cap: u64,
    pub last_maintenance_ns: u128,
    pub maintenance_runs: u64,
    pub maintenance_total_ns: u128,
    pub maintenance_max_ns: u128,
    pub maintenance_reclaim_ns: u128,
    pub maintenance_vacuum_ns: u128,
    pub maintenance_vacuum_runs: u64,
    pub busy: u64,
    pub storage_pressure: u64,
    pub storage_cap: u64,
    pub backlog_pressure: u64,
    pub wal_pressure: u64,
    pub physical_soft_alarms: u64,
    pub physical_hard_alarms: u64,
    pub stat_failures: u64,
    pub identity_cap: u64,
    pub last_db_bytes: u64,
    pub last_wal_bytes: u64,
    pub last_shm_bytes: u64,
    pub last_free_bytes: u64,
    pub max_wal_bytes: u64,
    pub ambiguous_commits: u64,
    pub publication_runs: u64,
    pub publication_stalled: u64,
    pub invalid_transitions: u64,
}

#[derive(Debug, Clone, Default)]
pub struct OpenReport {
    pub open_ns: u128,
    pub sqlite_setup_ns: u128,
    pub counted_ns: u128,
    pub created: bool,
    /// Exact retained identity count, derived in O(1) from the dense
    /// `next_admission_seq`; no historical identity scan is performed.
    pub identities: i64,
    pub pending_total: i64,
    pub pending_incomplete: i64,
    pub pending_quarantined: i64,
    pub corrupt_pending: i64,
    pub wal_bytes: u64,
    pub db_bytes: u64,
    pub runtime: Option<RuntimeInfo>,
}

/// Per-call maintenance timings. This is O(1) state returned to the caller;
/// the journal keeps only aggregate counters, never an unbounded event log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaintenanceReport {
    pub reclaimed_rows: usize,
    pub reclaim_ns: u128,
    pub vacuum_ran: bool,
    pub vacuum_ns: u128,
    pub total_ns: u128,
}

/// Observed writer-close components.
///
/// Nesting and ownership:
/// * `shutdown_ns` is the whole `close_with_report` call.
/// * `checkpoint_join_ns` is disjoint from `connection_close_ns`; together they
///   account for the shutdown path (plus small bookkeeping), so each is nested
///   inside `shutdown_ns`.
/// * `final_checkpoint_ns` is nested inside `checkpoint_join_ns`: the worker's
///   final PASSIVE plus optional TRUNCATE pragma calls, excluding file-size and
///   free-space sampling. This interval includes any SQLite busy wait inside
///   those calls but does not isolate it.
/// * `final_checkpoint` is the shutdown outcome. Timing alone is not success.
///   Its `complete` means the **last actual** attempt was clean and complete;
///   when a TRUNCATE was attempted, that is the TRUNCATE sample, never a pair
///   synthesized from historical max counters. `stalled` and `backlog_*` are
///   `None` when the last attempt failed.
/// * `checkpoint.last_join_panic` is `Some` only when the worker thread joined
///   by unwinding. A clean join leaves it `None`.
/// * Admission/producer drain is **not** measured here. The isolated journal has
///   no admission mailbox; the harness owns that timing.
/// * `checkpoint_busy_wait_ns` stays `None`: SQLite does not expose how long its
///   own busy handler spent inside the shutdown checkpoint, and the core does
///   not guess. `None` means unknown, not zero, so M-15's busy-wait component
///   remains unestablished. The combined checkpoint timings still include that
///   wait.
///
/// A fallible `Connection::close()` returns `Err` and discards the report; the
/// observed components are only returned on a successful close.
#[derive(Debug, Clone, Default)]
pub struct CloseReport {
    pub checkpoint: CheckpointStats,
    pub shutdown_ns: u128,
    pub checkpoint_join_ns: u128,
    pub final_checkpoint_ns: Option<u128>,
    pub final_checkpoint: Option<FinalCheckpointReport>,
    pub connection_close_ns: u128,
    pub checkpoint_busy_wait_ns: Option<u128>,
}

#[derive(Debug, Clone, Default)]
pub struct IntegrityReport {
    pub meta_next_admission_seq: i64,
    pub identity_rows: i64,
    pub pending_rows: i64,
    pub incomplete_rows: i64,
    pub quarantined_rows: i64,
    pub published_rows: i64,
    pub published_beyond_watermark: i64,
    pub stream_rows: i64,
    pub stream_counter_mismatches: i64,
    pub meta_retained_envelope_bytes: u64,
    pub meta_retained_envelope_records: i64,
    pub meta_unsettled_charge_bytes: u64,
    pub meta_unsettled_records: i64,
    pub retained_envelope_bytes: u64,
    pub retained_envelope_records: i64,
    pub unsettled_charge_bytes: u64,
    pub unsettled_records: i64,
}

#[derive(Debug, Clone, Default)]
pub struct QueryPlans {
    pub reclaim: Vec<String>,
    pub identity_status: Vec<String>,
    pub publish_identity_status: Vec<String>,
    /// Dense interval read proving there is no hole in `(published, through]`.
    pub publish_interval_read: Vec<String>,
    /// Interval state transition; must use both range bounds rather than a
    /// state-wide index scan.
    pub publish_interval_update: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalError {
    Busy,
    StoragePressure {
        free_bytes: u64,
        reserve_bytes: u64,
        incoming_bytes: u64,
    },
    BacklogPressure {
        backlog_bytes: u64,
        hard_bytes: u64,
        resume_bytes: u64,
    },
    WalPressure {
        wal_bytes: u64,
        hard_bytes: u64,
    },
    BacklogUnknown {
        error: String,
    },
    StorageCap {
        used_bytes: u64,
        cap_bytes: u64,
        incoming_bytes: u64,
        completion_reserve_bytes: u64,
    },
    StorageStat {
        path: String,
        error: String,
    },
    DiskFull(String),
    StorageIo(String),
    IdentityCap {
        identities: u64,
        cap: u64,
    },
    Conflict {
        client_message_id: [u8; 16],
    },
    UnknownCompletion {
        admission_seq: i64,
    },
    BindingMismatch {
        admission_seq: i64,
    },
    InvalidTransition {
        admission_seq: i64,
        from: i64,
        to: i64,
    },
    ResourceCap {
        resource: &'static str,
        current_bytes: u64,
        cap_bytes: u64,
        incoming_bytes: u64,
    },
    Quarantined {
        admission_seq: i64,
    },
    NotPublished {
        admission_seq: i64,
        reason: String,
    },
    BatchTooLarge {
        len: usize,
        max: usize,
    },
    ClockLead {
        tick_ms: i64,
        now_ms: i64,
        max_lead_ms: i64,
    },
    NotInitialized(String),
    AlreadyInitialized(String),
    AuthorityBusy,
    AuthorityMismatch,
    DatasetMismatch,
    SchemaMismatch(String),
    UnsafePath(String),
    InvalidInput(&'static str),
    InvalidConfig(String),
    Closed,
    Corrupt(String),
    AmbiguousCommit(String),
    Io(String),
}

impl fmt::Display for JournalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for JournalError {}

impl JournalError {
    /// Whether retrying the same request can succeed without operator action.
    /// Capacity caps are not retryable for a **new** key, but a known key is
    /// resolved before the cap check and therefore still returns its duplicate.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            JournalError::Busy
                | JournalError::AmbiguousCommit(_)
                | JournalError::StoragePressure { .. }
                | JournalError::BacklogPressure { .. }
                | JournalError::StorageStat { .. }
                | JournalError::BacklogUnknown { .. }
                | JournalError::WalPressure { .. }
                | JournalError::DiskFull(_)
                | JournalError::StorageIo(_)
        )
    }

    pub fn is_capacity(&self) -> bool {
        matches!(
            self,
            JournalError::StorageCap { .. }
                | JournalError::IdentityCap { .. }
                | JournalError::ResourceCap { .. }
                | JournalError::DiskFull(_)
        )
    }
}

impl From<rusqlite::Error> for JournalError {
    fn from(value: rusqlite::Error) -> Self {
        match &value {
            rusqlite::Error::SqliteFailure(code, _)
                if matches!(
                    code.code,
                    ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
                ) =>
            {
                JournalError::Busy
            }
            rusqlite::Error::SqliteFailure(code, _) if matches!(code.code, ErrorCode::DiskFull) => {
                JournalError::DiskFull(value.to_string())
            }
            rusqlite::Error::SqliteFailure(code, _)
                if matches!(code.code, ErrorCode::SystemIoFailure) =>
            {
                JournalError::StorageIo(value.to_string())
            }
            rusqlite::Error::SqliteFailure(code, _)
                if matches!(
                    code.code,
                    ErrorCode::DatabaseCorrupt
                        | ErrorCode::NotADatabase
                        | ErrorCode::ConstraintViolation
                ) =>
            {
                JournalError::Corrupt(value.to_string())
            }
            _ => JournalError::Io(value.to_string()),
        }
    }
}

impl From<ConfigError> for JournalError {
    fn from(value: ConfigError) -> Self {
        match value {
            ConfigError::Version { found, required } => JournalError::SchemaMismatch(format!(
                "SQLite {found} is older than the required {required}"
            )),
            ConfigError::JournalMode(mode) => {
                JournalError::SchemaMismatch(format!("journal_mode is {mode}, expected wal"))
            }
            ConfigError::AuthorityMismatch => JournalError::AuthorityMismatch,
            ConfigError::DatasetMismatch => JournalError::DatasetMismatch,
            ConfigError::StrayWal(message) => JournalError::NotInitialized(message),
            ConfigError::Unbounded { field } => JournalError::InvalidConfig(format!(
                "{field} must be finite and non-zero; set unsafe_allow_unbounded only for a named evaluation cell"
            )),
            ConfigError::InvalidSetting(message) => {
                JournalError::InvalidConfig(message.to_string())
            }
            other => JournalError::Io(format!("config: {other}")),
        }
    }
}

impl From<SchemaError> for JournalError {
    fn from(value: SchemaError) -> Self {
        match value {
            SchemaError::AuthorityMismatch => JournalError::AuthorityMismatch,
            SchemaError::DatasetMismatch => JournalError::DatasetMismatch,
            SchemaError::Version { found, supported } => JournalError::SchemaMismatch(format!(
                "schema version {found} is not the supported version {supported}"
            )),
            SchemaError::ApplicationId { found, expected } => JournalError::NotInitialized(
                format!("application_id {found} is not this journal ({expected})"),
            ),
            SchemaError::MissingObject(name) => {
                JournalError::SchemaMismatch(format!("required object {name} is missing"))
            }
            SchemaError::ShortBlob { field, length } => {
                JournalError::Corrupt(format!("{field} has length {length}"))
            }
            other => JournalError::Corrupt(format!("schema: {other}")),
        }
    }
}

pub struct Journal {
    connection: Connection,
    path: PathBuf,
    config: JournalConfig,
    meta: Meta,
    checkpoint: Option<CheckpointWorker>,
    /// Present only while a checkpoint worker owns the reset handoff.
    reset_handoff: Option<Arc<ResetHandoff>>,
    stats: JournalStats,
    open_report: OpenReport,
    schema_cookie: i64,
    /// Stable advisory lock held for the lifetime of this writer. The
    /// checkpoint connection does not acquire it.
    _lock: File,
    admissions_since_storage_check: u64,
    storage_checked_once: bool,
    pressure_latched: bool,
    /// Hysteresis latch: admission stays paused until logical backlog falls to
    /// the configured resume threshold.
    backlog_paused: bool,
    reclaimed_since_vacuum: u64,
}

enum OpenMode {
    Initialize,
    Existing,
}

/// Which supplied evidence authorizes a publication interval.
///
/// `Bindings` is the evaluation harness path and derives the watermark from
/// the listed rows. `Remote` carries a caller-verified remote head and typed
/// stream; the journal still re-checks the exact local binding and confirms
/// only the exact row's position, never the remote head as a local watermark.
enum PublicationProof {
    Bindings,
    Remote {
        dataset_epoch: u64,
        stream: StreamPublication,
    },
}

impl Journal {
    /// Explicitly create a new authority database. Never called by `open`.
    pub fn initialize(config: JournalConfig) -> Result<Self, JournalError> {
        Self::open_with_mode(config, OpenMode::Initialize)
    }

    /// Open an existing authority database. Never creates a missing database.
    pub fn open_existing(config: JournalConfig) -> Result<Self, JournalError> {
        Self::open_with_mode(config, OpenMode::Existing)
    }

    /// Backwards-compatible safe default: existing databases only.
    pub fn open(config: JournalConfig) -> Result<Self, JournalError> {
        Self::open_existing(config)
    }

    fn open_with_mode(config: JournalConfig, mode: OpenMode) -> Result<Self, JournalError> {
        let started = Instant::now();
        config.validate_bounded()?;
        check_runtime_version()?;
        verify_directory(&config.path)?;
        validate_paths(&config.path, matches!(mode, OpenMode::Initialize))?;

        let existed = config.path.exists();
        if matches!(mode, OpenMode::Initialize) {
            if existed {
                return Err(JournalError::AlreadyInitialized(format!(
                    "{} already exists; use open_existing",
                    config.path.display()
                )));
            }
        } else {
            if !existed {
                return Err(JournalError::NotInitialized(format!(
                    "{} does not exist",
                    config.path.display()
                )));
            }
            if try_file_size(&config.path).map_err(|error| {
                JournalError::Io(format!("stat {}: {error}", config.path.display()))
            })? == 0
            {
                return Err(JournalError::NotInitialized(format!(
                    "{} is empty",
                    config.path.display()
                )));
            }
        }

        let lock = acquire_lock(&config.path)?;

        let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        if matches!(mode, OpenMode::Initialize) {
            flags |= OpenFlags::SQLITE_OPEN_CREATE;
        }
        let mut connection = Connection::open_with_flags(&config.path, flags).map_err(|error| {
            JournalError::Io(format!("open {}: {error}", config.path.display()))
        })?;
        let setup_started = Instant::now();
        let runtime = match mode {
            OpenMode::Initialize => apply_pragmas_with(
                &connection,
                &config,
                true,
                config.writer_busy_timeout_ms,
                true,
            )?,
            OpenMode::Existing => {
                // Verify persistent format markers before changing anything.
                let mode_text = pragma_text(&connection, "journal_mode")?;
                if !mode_text.eq_ignore_ascii_case("wal") {
                    return Err(JournalError::SchemaMismatch(format!(
                        "existing database is {mode_text}, expected wal"
                    )));
                }
                let app = pragma_i64(&connection, "application_id")?;
                if app != APPLICATION_ID {
                    return Err(JournalError::NotInitialized(format!(
                        "application_id {app} is not a PerOXO journal"
                    )));
                }
                let version = pragma_i64(&connection, "user_version")?;
                if version != schema::SCHEMA_VERSION {
                    return Err(JournalError::SchemaMismatch(format!(
                        "schema version {version} is not {}",
                        schema::SCHEMA_VERSION
                    )));
                }
                apply_pragmas_with(
                    &connection,
                    &config,
                    false,
                    config.writer_busy_timeout_ms,
                    false,
                )?
            }
        };
        let meta = match mode {
            OpenMode::Initialize => schema::initialize(&mut connection, &config)?,
            OpenMode::Existing => schema::open_validate(&connection, &config)?.0,
        };
        let sqlite_setup_ns = setup_started.elapsed().as_nanos();

        let counted_started = Instant::now();
        let pending_incomplete: i64 = connection.query_row(
            "SELECT COUNT(*) FROM pending WHERE state IN (?1, ?2)",
            params![STATE_ADMITTED, STATE_PERSISTED],
            |row| row.get(0),
        )?;
        let pending_quarantined: i64 = connection.query_row(
            "SELECT COUNT(*) FROM pending WHERE state = ?1",
            params![STATE_QUARANTINED],
            |row| row.get(0),
        )?;
        let corrupt_pending: i64 = connection.query_row(
            "SELECT COUNT(*) FROM pending
             WHERE state IN (?1, ?2, ?3) AND envelope IS NULL",
            params![STATE_ADMITTED, STATE_PERSISTED, STATE_QUARANTINED],
            |row| row.get(0),
        )?;
        let counted_ns = counted_started.elapsed().as_nanos();

        if corrupt_pending != 0 {
            return Err(JournalError::Corrupt(format!(
                "{corrupt_pending} un-published or quarantined pending rows lost their envelope"
            )));
        }

        let schema_cookie: i64 =
            connection.query_row("PRAGMA schema_version", [], |row| row.get(0))?;
        let identities = meta.next_admission_seq - 1;
        let open_report = OpenReport {
            open_ns: started.elapsed().as_nanos(),
            sqlite_setup_ns,
            counted_ns,
            created: !existed,
            identities,
            pending_total: identities,
            pending_incomplete,
            pending_quarantined,
            corrupt_pending,
            wal_bytes: try_file_size(&sidecar_path(&config.path, "-wal")).unwrap_or(0),
            db_bytes: try_file_size(&config.path).unwrap_or(0),
            runtime: Some(runtime),
        };

        let checkpoint = if config.start_checkpoint {
            Some(
                CheckpointWorker::start(&config)
                    .map_err(|error| JournalError::Io(format!("checkpoint: {error}")))?,
            )
        } else {
            None
        };
        let reset_handoff = checkpoint.as_ref().map(CheckpointWorker::reset_handoff);

        Ok(Self {
            connection,
            path: config.path.clone(),
            config,
            meta,
            checkpoint,
            reset_handoff,
            stats: JournalStats::default(),
            open_report,
            schema_cookie,
            _lock: lock,
            admissions_since_storage_check: 0,
            storage_checked_once: false,
            pressure_latched: false,
            backlog_paused: false,
            reclaimed_since_vacuum: 0,
        })
    }

    pub fn runtime(&self) -> Option<&RuntimeInfo> {
        self.open_report.runtime.as_ref()
    }

    pub fn open_report(&self) -> &OpenReport {
        &self.open_report
    }

    pub fn stats(&self) -> &JournalStats {
        &self.stats
    }

    pub fn checkpoint_stats(&self) -> CheckpointStats {
        self.checkpoint
            .as_ref()
            .map(CheckpointWorker::stats)
            .unwrap_or_default()
    }

    pub fn checkpoint_runtime(&self) -> Option<RuntimeInfo> {
        self.checkpoint.as_ref().and_then(CheckpointWorker::runtime)
    }

    pub fn checkpoint_events(&self) -> Vec<crate::checkpoint::CheckpointEvent> {
        self.checkpoint
            .as_ref()
            .map(CheckpointWorker::events)
            .unwrap_or_default()
    }

    /// Drain the bounded event ring without cloning it again.
    pub fn drain_checkpoint_events(&self) -> Vec<crate::checkpoint::CheckpointEvent> {
        self.checkpoint
            .as_ref()
            .map(CheckpointWorker::drain_events)
            .unwrap_or_default()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn meta(&self) -> &Meta {
        &self.meta
    }

    /// Current O(1) resource counters, read from the authority row. Unlike the
    /// advisory `meta()` snapshot, this is current.
    pub fn resource_state(&self) -> Result<ResourceState, JournalError> {
        Ok(self.connection.query_row(
            "SELECT retained_envelope_bytes, retained_envelope_records,
                    unsettled_charge_bytes, unsettled_records
             FROM journal_meta WHERE id = 1",
            [],
            |row| {
                Ok(ResourceState {
                    retained_envelope_bytes: row.get::<_, i64>(0)? as u64,
                    retained_envelope_records: row.get(1)?,
                    unsettled_charge_bytes: row.get::<_, i64>(2)? as u64,
                    unsettled_records: row.get(3)?,
                })
            },
        )?)
    }

    pub fn admit(&mut self, request: AdmissionRequest) -> Result<AdmitOutcome, JournalError> {
        self.ensure_schema_unchanged()?;
        self.check_input(&request)?;
        let scope = Scope::from(&request);
        let fingerprint = payload_fingerprint(
            &request.project_id,
            &request.sender_id,
            request.kind,
            &request.destination_id,
            &request.client_message_id,
            &request.content,
        );
        if let Some(given) = request.payload_fingerprint
            && given != fingerprint
        {
            return Err(JournalError::InvalidInput("fingerprint mismatch"));
        }

        // M13: a known key resolves (duplicate or conflict) before any
        // new-admission capacity check. A full disk or backlog pause must not
        // turn a retry into a typed rejection when the identity already exists.
        let prefetched = {
            let transaction = begin_read(&mut self.connection, &mut self.stats)?;
            let existing = select_identity(&transaction, &scope)?;
            match transaction.commit() {
                Ok(()) => {}
                Err(error) => {
                    let mapped = map_commit_error(error);
                    if matches!(mapped, JournalError::Busy) {
                        self.stats.busy = self.stats.busy.saturating_add(1);
                    } else if matches!(mapped, JournalError::AmbiguousCommit(_)) {
                        self.stats.ambiguous_commits =
                            self.stats.ambiguous_commits.saturating_add(1);
                    }
                    return Err(mapped);
                }
            }
            existing
        };
        if let Some(existing) = prefetched {
            if existing.payload_fingerprint != fingerprint {
                self.stats.conflicts += 1;
                return Err(JournalError::Conflict {
                    client_message_id: request.client_message_id,
                });
            }
            self.stats.duplicates += 1;
            return self.duplicate_result(existing);
        }

        // Only a genuinely new identity consumes capacity.
        let incoming = request_estimate(&request);
        self.check_storage(incoming)?;

        // No local write is in flight here: the prefetch read transaction is
        // committed and the write transaction has not started. Offer a starved
        // periodic RESTART exactly this gap. Duplicates returned above and
        // admissions rejected above never wait here.
        if let Some(handoff) = &self.reset_handoff {
            handoff.writer_gap();
        }

        let transaction = begin_immediate(&mut self.connection, &mut self.stats)?;

        // Re-check inside the write transaction. A single writer makes this
        // mostly defensive, but it keeps the exact-scope decision atomic with
        // the insert.
        if let Some(existing) = select_identity(&transaction, &scope)? {
            let pending = load_pending(&transaction, existing.admission_seq)?
                .ok_or_else(|| JournalError::Corrupt("identity has no pending row".into()))?;
            if existing.payload_fingerprint != fingerprint {
                self.stats.conflicts += 1;
                return Err(JournalError::Conflict {
                    client_message_id: request.client_message_id,
                });
            }
            match transaction.commit() {
                Ok(()) => {}
                Err(error) => {
                    let mapped = map_commit_error(error);
                    if matches!(mapped, JournalError::Busy) {
                        self.stats.busy = self.stats.busy.saturating_add(1);
                    } else if matches!(mapped, JournalError::AmbiguousCommit(_)) {
                        self.stats.ambiguous_commits =
                            self.stats.ambiguous_commits.saturating_add(1);
                    }
                    return Err(mapped);
                }
            }
            self.stats.duplicates += 1;
            return Ok(AdmitOutcome::Duplicate(Admission {
                admission_seq: existing.admission_seq,
                stream_seq: pending.stream_seq,
                server_message_id: existing.server_message_id,
                payload_fingerprint: existing.payload_fingerprint,
                canonical_timestamp_ms: existing.canonical_timestamp_ms,
            }));
        }

        let next_admission: i64 = transaction.query_row(
            "SELECT next_admission_seq FROM journal_meta WHERE id = 1",
            [],
            |row| row.get(0),
        )?;
        if self.config.max_identities != 0
            && (next_admission - 1) as u64 >= self.config.max_identities
        {
            self.stats.identity_cap += 1;
            return Err(JournalError::IdentityCap {
                identities: (next_admission - 1) as u64,
                cap: self.config.max_identities,
            });
        }

        let (retained_bytes, _retained_records, unsettled_charge, _unsettled_records): (
            i64,
            i64,
            i64,
            i64,
        ) = transaction.query_row(
            "SELECT retained_envelope_bytes, retained_envelope_records,
                    unsettled_charge_bytes, unsettled_records
             FROM journal_meta WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        let payload_len = request.content.len() as u64;
        let charge = admission_resource_charge(request.content.len());
        if self.config.max_retained_envelope_bytes != 0
            && (retained_bytes as u64).saturating_add(payload_len)
                > self.config.max_retained_envelope_bytes
        {
            self.stats.resource_cap += 1;
            return Err(JournalError::ResourceCap {
                resource: "retained_envelope",
                current_bytes: retained_bytes as u64,
                cap_bytes: self.config.max_retained_envelope_bytes,
                incoming_bytes: payload_len,
            });
        }
        if self.config.max_unsettled_charge_bytes != 0
            && (unsettled_charge as u64).saturating_add(charge)
                > self.config.max_unsettled_charge_bytes
        {
            self.stats.resource_cap += 1;
            return Err(JournalError::ResourceCap {
                resource: "unsettled_charge",
                current_bytes: unsettled_charge as u64,
                cap_bytes: self.config.max_unsettled_charge_bytes,
                incoming_bytes: charge,
            });
        }

        let (party_a, party_b) = parties(&request);
        let next_stream: i64 = transaction.query_row(
            "INSERT INTO streams
                (project_id, kind, party_a, party_b, next_stream_seq, published_through_seq)
             VALUES (?1, ?2, ?3, ?4, 2, 0)
             ON CONFLICT(project_id, kind, party_a, party_b)
             DO UPDATE SET next_stream_seq = next_stream_seq + 1
             RETURNING next_stream_seq",
            params![&request.project_id, request.kind as i64, &party_a, &party_b],
            |row| row.get(0),
        )?;
        let stream_seq = next_stream - 1;

        let next_admission: i64 = transaction.query_row(
            "UPDATE journal_meta SET next_admission_seq = next_admission_seq + 1
             WHERE id = 1 RETURNING next_admission_seq",
            [],
            |row| row.get(0),
        )?;
        let admission_seq = next_admission - 1;

        let (clock, tick, clock_seq) = allocate_clock_tx(&transaction, &self.config)?;
        let server_message_id = timeuuid_from_tick(tick, clock_seq, &clock.node_id);
        let canonical_timestamp_ms = tick_to_ms(tick)?;
        let now = schema::now_ms();

        transaction.execute(
            "INSERT INTO identities
                (project_id, sender_id, kind, destination_id, client_message_id,
                 admission_seq, server_message_id, canonical_timestamp_ms,
                 payload_fingerprint, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                &request.project_id,
                &request.sender_id,
                request.kind as i64,
                &request.destination_id,
                &request.client_message_id[..],
                admission_seq,
                &server_message_id[..],
                canonical_timestamp_ms,
                &fingerprint[..],
                STATE_ADMITTED,
            ],
        )?;
        transaction.execute(
            "INSERT INTO pending
                (admission_seq, project_id, sender_id, kind, destination_id,
                 party_a, party_b, stream_seq, client_message_id, server_message_id,
                 canonical_timestamp_ms, payload_fingerprint, envelope, payload_bytes,
                 resource_charge_bytes, state, admitted_at_ms, settled_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, NULL)",
            params![
                admission_seq,
                &request.project_id,
                &request.sender_id,
                request.kind as i64,
                &request.destination_id,
                &party_a,
                &party_b,
                stream_seq,
                &request.client_message_id[..],
                &server_message_id[..],
                canonical_timestamp_ms,
                &fingerprint[..],
                &request.content,
                request.content.len() as i64,
                charge as i64,
                STATE_ADMITTED,
                now,
            ],
        )?;

        transaction.execute(
            "UPDATE journal_meta SET
                retained_envelope_bytes = retained_envelope_bytes + ?1,
                retained_envelope_records = retained_envelope_records + 1,
                unsettled_charge_bytes = unsettled_charge_bytes + ?2,
                unsettled_records = unsettled_records + 1
             WHERE id = 1",
            params![payload_len as i64, charge as i64],
        )?;

        let admission = Admission {
            admission_seq,
            stream_seq,
            server_message_id,
            payload_fingerprint: fingerprint,
            canonical_timestamp_ms,
        };

        match transaction.commit() {
            Ok(()) => {}
            Err(error) => {
                let mapped = map_commit_error(error);
                match mapped {
                    JournalError::Busy => {
                        self.stats.busy = self.stats.busy.saturating_add(1);
                        return Err(JournalError::Busy);
                    }
                    JournalError::DiskFull(_)
                    | JournalError::StorageIo(_)
                    | JournalError::Corrupt(_) => return Err(mapped),
                    JournalError::AmbiguousCommit(_) => {}
                    other => return Err(other),
                }
                // A commit outcome that does not definitively reject the frame
                // (chiefly SQLITE_IOERR) is ambiguous. Resolve by reading the
                // exact identity row, but never authorize local acceptance from
                // that read: neither `Some` nor `None` is an acknowledgement.
                // The `None` case is observed on this same connection after the
                // failed commit, so it is not proof that the frame was rolled
                // back; an independent durable read is required for that. The
                // caller retries the exact scope, and only a later successful
                // commit/read returns a stable Duplicate. The advisory in-memory
                // `meta` counters and `stats.admits` are updated only after a
                // successful commit; this read-back never applies a counter
                // delta, so a retry cannot double-adjust retained or unsettled
                // counters.
                self.stats.ambiguous_commits += 1;
                return match self.resolve_commit(&scope, &fingerprint) {
                    Ok(Some(_)) => Err(JournalError::AmbiguousCommit(
                        "commit outcome was not acknowledged; retry the exact scope".into(),
                    )),
                    Ok(None) => Err(JournalError::AmbiguousCommit(
                        "commit outcome was not acknowledged".into(),
                    )),
                    Err(conflict @ JournalError::Conflict { .. }) => Err(conflict),
                    Err(resolve_error) => Err(JournalError::AmbiguousCommit(format!(
                        "commit failed and resolution failed ({resolve_error})"
                    ))),
                };
            }
        }

        self.meta.next_admission_seq = admission_seq + 1;
        self.meta.retained_envelope_bytes = self
            .meta
            .retained_envelope_bytes
            .saturating_add(payload_len);
        self.meta.retained_envelope_records += 1;
        self.meta.unsettled_charge_bytes = self.meta.unsettled_charge_bytes.saturating_add(charge);
        self.meta.unsettled_records += 1;
        self.stats.admits += 1;
        Ok(AdmitOutcome::Accepted(admission))
    }

    fn duplicate_result(&self, existing: IdentityRow) -> Result<AdmitOutcome, JournalError> {
        let pending = load_pending(&self.connection, existing.admission_seq)?
            .ok_or_else(|| JournalError::Corrupt("identity has no pending row".into()))?;
        Ok(AdmitOutcome::Duplicate(Admission {
            admission_seq: existing.admission_seq,
            stream_seq: pending.stream_seq,
            server_message_id: existing.server_message_id,
            payload_fingerprint: existing.payload_fingerprint,
            canonical_timestamp_ms: existing.canonical_timestamp_ms,
        }))
    }

    /// Classify an ambiguous commit by exact scope. The returned row is used
    /// only to distinguish a duplicate from a conflicting payload; it is never
    /// an acceptance acknowledgement. `Ok(None)` means this same connection
    /// could not see the identity after the failed commit, which is not proof
    /// of rollback and still yields `AmbiguousCommit` to the caller.
    fn resolve_commit(
        &self,
        scope: &Scope,
        fingerprint: &[u8; 32],
    ) -> Result<Option<Admission>, JournalError> {
        let Some(existing) = select_identity(&self.connection, scope)? else {
            return Ok(None);
        };
        if &existing.payload_fingerprint != fingerprint {
            return Err(JournalError::Conflict {
                client_message_id: scope.client_message_id,
            });
        }
        let pending = load_pending(&self.connection, existing.admission_seq)?
            .ok_or_else(|| JournalError::Corrupt("identity has no pending row".into()))?;
        Ok(Some(Admission {
            admission_seq: existing.admission_seq,
            stream_seq: pending.stream_seq,
            server_message_id: existing.server_message_id,
            payload_fingerprint: existing.payload_fingerprint,
            canonical_timestamp_ms: existing.canonical_timestamp_ms,
        }))
    }

    /// Explicit persisted transition (1 -> 2). Idempotent only at 2.
    pub fn mark_persisted(
        &mut self,
        targets: &[SettleBinding],
    ) -> Result<SettlementReport, JournalError> {
        self.ensure_schema_unchanged()?;
        let unique = validate_targets(targets)?;
        if unique.is_empty() {
            return Ok(SettlementReport::default());
        }
        let transaction = begin_immediate(&mut self.connection, &mut self.stats)?;
        let mut to_update = Vec::new();
        let mut already = 0usize;
        for (seq, (server, fingerprint)) in &unique {
            let row = load_pending(&transaction, *seq)?.ok_or(JournalError::UnknownCompletion {
                admission_seq: *seq,
            })?;
            if row.server_message_id != *server || row.payload_fingerprint != *fingerprint {
                return Err(JournalError::BindingMismatch {
                    admission_seq: *seq,
                });
            }
            match row.state {
                STATE_ADMITTED => to_update.push(*seq),
                STATE_PERSISTED => already += 1,
                STATE_PUBLISHED => {
                    self.stats.invalid_transitions += 1;
                    return Err(JournalError::InvalidTransition {
                        admission_seq: *seq,
                        from: STATE_PUBLISHED,
                        to: STATE_PERSISTED,
                    });
                }
                STATE_QUARANTINED => {
                    return Err(JournalError::Quarantined {
                        admission_seq: *seq,
                    });
                }
                other => {
                    return Err(JournalError::Corrupt(format!(
                        "pending {seq} has unknown state {other}"
                    )));
                }
            }
        }
        let now = schema::now_ms();
        for seq in &to_update {
            let changed = transaction.execute(
                "UPDATE pending SET state = ?1, settled_at_ms = COALESCE(settled_at_ms, ?2)
                 WHERE admission_seq = ?3 AND state = ?4",
                params![STATE_PERSISTED, now, seq, STATE_ADMITTED],
            )?;
            if changed != 1 {
                return Err(JournalError::Corrupt(format!(
                    "persisted transition for {seq} changed {changed} rows"
                )));
            }
        }
        let status_started = Instant::now();
        let mut status_rows = 0usize;
        for seq in &to_update {
            status_rows += transaction.execute(
                UPDATE_IDENTITY_STATUS_BY_ADMISSION_SQL,
                params![STATE_PERSISTED, seq],
            )?;
        }
        let status_ns = status_started.elapsed().as_nanos();
        match transaction.commit() {
            Ok(()) => {}
            Err(error) => {
                let mapped = map_commit_error(error);
                if matches!(mapped, JournalError::Busy) {
                    self.stats.busy = self.stats.busy.saturating_add(1);
                } else if matches!(mapped, JournalError::AmbiguousCommit(_)) {
                    self.stats.ambiguous_commits = self.stats.ambiguous_commits.saturating_add(1);
                }
                return Err(mapped);
            }
        }
        self.stats.identity_status_synced += status_rows as u64;
        self.stats.identity_status_ns = self.stats.identity_status_ns.saturating_add(status_ns);
        self.stats.settled_persisted += to_update.len() as u64;
        Ok(SettlementReport {
            transitioned: to_update.len(),
            already_settled: already,
            identity_status_ns: status_ns,
        })
    }

    /// Evaluation-only publication proof: advance each named stream to a
    /// contiguous persisted prefix. Production confirmation requires the
    /// caller-supplied remote contract in `confirm_remote_publication`.
    ///
    /// The lower bound is the previously committed stream watermark, which is
    /// immutable under this module's committed APIs. A journal restored or
    /// imported from outside those APIs must be separately verified before its
    /// watermark is trusted to skip that prefix.
    pub fn simulate_publish_streams(
        &mut self,
        publications: &[StreamPublication],
    ) -> Result<PublicationReport, JournalError> {
        self.ensure_schema_unchanged()?;
        if publications.len() > MAX_SETTLE_BATCH {
            return Err(JournalError::BatchTooLarge {
                len: publications.len(),
                max: MAX_SETTLE_BATCH,
            });
        }
        let transaction = begin_immediate(&mut self.connection, &mut self.stats)?;
        let mut published_rows = 0usize;
        let mut released_charge = 0u64;
        let mut released_records = 0usize;
        let mut identity_rows = 0usize;
        let mut identity_ns = 0u128;
        let mut seen = std::collections::BTreeSet::new();
        for publication in publications {
            if publication.through_stream_seq <= 0 {
                return Err(JournalError::InvalidInput("invalid publication watermark"));
            }
            if !seen.insert(publication.clone()) {
                continue;
            }
            let outcome = publish_stream_tx(
                &transaction,
                &StreamKey {
                    project_id: publication.project_id.clone(),
                    kind: publication.kind,
                    party_a: publication.party_a.clone(),
                    party_b: publication.party_b.clone(),
                },
                publication.through_stream_seq,
            )?;
            published_rows += outcome.published_rows;
            released_charge = released_charge.saturating_add(outcome.released_charge_bytes);
            released_records = released_records.saturating_add(outcome.released_records);
            identity_rows = identity_rows.saturating_add(outcome.identity_rows);
            identity_ns = identity_ns.saturating_add(outcome.identity_ns);
        }
        match transaction.commit() {
            Ok(()) => {}
            Err(error) => {
                let mapped = map_commit_error(error);
                if matches!(mapped, JournalError::Busy) {
                    self.stats.busy = self.stats.busy.saturating_add(1);
                } else if matches!(mapped, JournalError::AmbiguousCommit(_)) {
                    self.stats.ambiguous_commits = self.stats.ambiguous_commits.saturating_add(1);
                }
                return Err(mapped);
            }
        }
        self.meta.unsettled_charge_bytes = self
            .meta
            .unsettled_charge_bytes
            .saturating_sub(released_charge);
        self.meta.unsettled_records = self
            .meta
            .unsettled_records
            .saturating_sub(released_records as i64);
        self.stats.identity_status_synced = self
            .stats
            .identity_status_synced
            .saturating_add(identity_rows as u64);
        self.stats.identity_status_ns = self.stats.identity_status_ns.saturating_add(identity_ns);
        self.stats.settled_published += published_rows as u64;
        self.stats.publication_runs += 1;
        Ok(PublicationReport {
            streams: seen.len(),
            published_rows,
            identity_status_ns: identity_ns,
        })
    }

    /// Production remote publication confirmation for one exact admission.
    ///
    /// The caller supplies the result of a trusted chat-service P2 RPC that
    /// verified the contiguous remote projection head for `remote_stream`.
    /// This core does not perform or re-check that RPC; it verifies the exact
    /// local binding, the dataset epoch and typed stream match, and that the
    /// verified head covers the binding. It then applies the existing
    /// single-transaction interval validation, counters and idempotency.
    ///
    /// Only the exact verified row is confirmed. Its `stream_seq` must be the
    /// next local unpublished position for the typed stream, or already
    /// covered by the local watermark (idempotent replay). The verified remote
    /// head must cover the row but is never used as the local watermark, so
    /// intervening local rows are never implicitly published from one binding.
    ///
    /// Local admission or persistence alone is never remote proof; the caller's
    /// RPC result is the trust boundary. This is not a production sync cursor.
    pub fn confirm_remote_publication(
        &mut self,
        confirmation: &RemotePublicationConfirmation,
    ) -> Result<PublicationReport, JournalError> {
        self.publish_exact_bindings(
            std::slice::from_ref(&confirmation.binding),
            PublicationProof::Remote {
                dataset_epoch: confirmation.dataset_epoch,
                stream: confirmation.remote_stream.clone(),
            },
        )
    }

    /// Evaluation-only publication proof derived from exact pending bindings.
    /// The whole contiguous prefix per stream is published, not just the listed
    /// rows.
    ///
    /// This is a harness operation, not production remote proof. Use
    /// [`Self::confirm_remote_publication`] only after a trusted P2 RPC has
    /// verified the remote head and typed stream.
    pub fn simulate_publish_admissions(
        &mut self,
        targets: &[SettleBinding],
    ) -> Result<PublicationReport, JournalError> {
        self.publish_exact_bindings(targets, PublicationProof::Bindings)
    }

    fn publish_exact_bindings(
        &mut self,
        targets: &[SettleBinding],
        proof: PublicationProof,
    ) -> Result<PublicationReport, JournalError> {
        self.ensure_schema_unchanged()?;
        let unique = validate_targets(targets)?;
        if unique.is_empty() {
            return Ok(PublicationReport::default());
        }
        let transaction = begin_immediate(&mut self.connection, &mut self.stats)?;
        let mut through: BTreeMap<StreamKey, i64> = BTreeMap::new();
        for (seq, (server, fingerprint)) in &unique {
            let row = load_pending(&transaction, *seq)?.ok_or(JournalError::UnknownCompletion {
                admission_seq: *seq,
            })?;
            if row.server_message_id != *server || row.payload_fingerprint != *fingerprint {
                return Err(JournalError::BindingMismatch {
                    admission_seq: *seq,
                });
            }
            match row.state {
                STATE_PERSISTED | STATE_PUBLISHED => {}
                STATE_ADMITTED => {
                    self.stats.publication_stalled += 1;
                    return Err(JournalError::NotPublished {
                        admission_seq: *seq,
                        reason: "target is not persisted".into(),
                    });
                }
                STATE_QUARANTINED => {
                    return Err(JournalError::Quarantined {
                        admission_seq: *seq,
                    });
                }
                other => {
                    return Err(JournalError::Corrupt(format!(
                        "pending {seq} has unknown state {other}"
                    )));
                }
            }
            let key = StreamKey {
                project_id: row.project_id,
                kind: row.kind,
                party_a: row.party_a,
                party_b: row.party_b,
            };
            let entry = through.entry(key).or_insert(0);
            *entry = (*entry).max(row.stream_seq);
        }

        if let PublicationProof::Remote {
            dataset_epoch,
            stream: remote_stream,
        } = proof
        {
            // The remote stream identity includes the dataset epoch. A head
            // from another epoch never names this journal's typed stream.
            if dataset_epoch != self.config.dataset_epoch {
                return Err(JournalError::DatasetMismatch);
            }
            // MVP: one exact admission binding and one typed stream/head per
            // operation. The caller has already crossed the remote trust
            // boundary; this block only enforces that the supplied proof names
            // the same local row, stream and a head that actually covers it.
            if unique.len() != 1 || through.len() != 1 {
                return Err(JournalError::InvalidInput(
                    "remote confirmation requires one admission binding and stream",
                ));
            }
            let Some((&admission_seq, _)) = unique.iter().next() else {
                return Err(JournalError::InvalidInput(
                    "remote confirmation requires one admission binding",
                ));
            };
            let StreamPublication {
                project_id,
                kind,
                party_a,
                party_b,
                through_stream_seq,
            } = remote_stream;
            let remote_key = StreamKey {
                project_id,
                kind,
                party_a,
                party_b,
            };
            let Some((local_key, &local_seq)) = through.iter().next() else {
                return Err(JournalError::Corrupt(
                    "remote confirmation derived no stream".into(),
                ));
            };
            if local_key != &remote_key {
                return Err(JournalError::BindingMismatch { admission_seq });
            }
            if through_stream_seq < local_seq {
                return Err(JournalError::NotPublished {
                    admission_seq,
                    reason: "verified remote head does not cover the admission binding".into(),
                });
            }
            let published: i64 = transaction
                .query_row(
                    "SELECT published_through_seq FROM streams
                     WHERE project_id = ?1 AND kind = ?2 AND party_a = ?3 AND party_b = ?4",
                    params![
                        &remote_key.project_id,
                        remote_key.kind as i64,
                        &remote_key.party_a,
                        &remote_key.party_b
                    ],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or_else(|| {
                    JournalError::Corrupt("remote confirmation names an unknown stream".into())
                })?;
            if local_seq > published && published.checked_add(1) != Some(local_seq) {
                return Err(JournalError::NotPublished {
                    admission_seq,
                    reason: format!(
                        "verified binding at stream position {local_seq} is not the next \
                         unpublished position after {published}"
                    ),
                });
            }
            // Confirm only the exact verified row. The remote head is
            // corroborating evidence that covers this row, never the local
            // watermark: advancing to it could publish intervening local rows
            // that no supplied binding verifies.
            through.clear();
            through.insert(remote_key, local_seq);
        }

        let mut published_rows = 0usize;
        let mut released_charge = 0u64;
        let mut released_records = 0usize;
        let mut identity_rows = 0usize;
        let mut identity_ns = 0u128;
        for (key, watermark) in &through {
            let outcome = publish_stream_tx(&transaction, key, *watermark)?;
            published_rows += outcome.published_rows;
            released_charge = released_charge.saturating_add(outcome.released_charge_bytes);
            released_records = released_records.saturating_add(outcome.released_records);
            identity_rows = identity_rows.saturating_add(outcome.identity_rows);
            identity_ns = identity_ns.saturating_add(outcome.identity_ns);
        }
        match transaction.commit() {
            Ok(()) => {}
            Err(error) => {
                let mapped = map_commit_error(error);
                if matches!(mapped, JournalError::Busy) {
                    self.stats.busy = self.stats.busy.saturating_add(1);
                } else if matches!(mapped, JournalError::AmbiguousCommit(_)) {
                    self.stats.ambiguous_commits = self.stats.ambiguous_commits.saturating_add(1);
                }
                return Err(mapped);
            }
        }
        self.meta.unsettled_charge_bytes = self
            .meta
            .unsettled_charge_bytes
            .saturating_sub(released_charge);
        self.meta.unsettled_records = self
            .meta
            .unsettled_records
            .saturating_sub(released_records as i64);
        self.stats.identity_status_synced = self
            .stats
            .identity_status_synced
            .saturating_add(identity_rows as u64);
        self.stats.identity_status_ns = self.stats.identity_status_ns.saturating_add(identity_ns);
        self.stats.settled_published += published_rows as u64;
        self.stats.publication_runs += 1;
        Ok(PublicationReport {
            streams: through.len(),
            published_rows,
            identity_status_ns: identity_ns,
        })
    }

    /// Explicit quarantine (1/2 -> 4). Quarantine is not completion and never
    /// authorizes payload reclamation.
    pub fn quarantine_batch(
        &mut self,
        targets: &[SettleBinding],
    ) -> Result<SettlementReport, JournalError> {
        self.ensure_schema_unchanged()?;
        let unique = validate_targets(targets)?;
        if unique.is_empty() {
            return Ok(SettlementReport::default());
        }
        let transaction = begin_immediate(&mut self.connection, &mut self.stats)?;
        let mut to_update = Vec::new();
        let mut already = 0usize;
        for (seq, (server, fingerprint)) in &unique {
            let row = load_pending(&transaction, *seq)?.ok_or(JournalError::UnknownCompletion {
                admission_seq: *seq,
            })?;
            if row.server_message_id != *server || row.payload_fingerprint != *fingerprint {
                return Err(JournalError::BindingMismatch {
                    admission_seq: *seq,
                });
            }
            match row.state {
                STATE_ADMITTED | STATE_PERSISTED => to_update.push(*seq),
                STATE_QUARANTINED => already += 1,
                STATE_PUBLISHED => {
                    self.stats.invalid_transitions += 1;
                    return Err(JournalError::InvalidTransition {
                        admission_seq: *seq,
                        from: STATE_PUBLISHED,
                        to: STATE_QUARANTINED,
                    });
                }
                other => {
                    return Err(JournalError::Corrupt(format!(
                        "pending {seq} has unknown state {other}"
                    )));
                }
            }
        }
        let now = schema::now_ms();
        for seq in &to_update {
            let changed = transaction.execute(
                "UPDATE pending SET state = ?1, settled_at_ms = COALESCE(settled_at_ms, ?2)
                 WHERE admission_seq = ?3 AND state IN (?4, ?5)",
                params![STATE_QUARANTINED, now, seq, STATE_ADMITTED, STATE_PERSISTED],
            )?;
            if changed != 1 {
                return Err(JournalError::Corrupt(format!(
                    "quarantine transition for {seq} changed {changed} rows"
                )));
            }
        }
        let status_started = Instant::now();
        let mut status_rows = 0usize;
        for seq in &to_update {
            status_rows += transaction.execute(
                UPDATE_IDENTITY_STATUS_BY_ADMISSION_SQL,
                params![STATE_QUARANTINED, seq],
            )?;
        }
        let status_ns = status_started.elapsed().as_nanos();
        match transaction.commit() {
            Ok(()) => {}
            Err(error) => {
                let mapped = map_commit_error(error);
                if matches!(mapped, JournalError::Busy) {
                    self.stats.busy = self.stats.busy.saturating_add(1);
                } else if matches!(mapped, JournalError::AmbiguousCommit(_)) {
                    self.stats.ambiguous_commits = self.stats.ambiguous_commits.saturating_add(1);
                }
                return Err(mapped);
            }
        }
        self.stats.identity_status_synced += status_rows as u64;
        self.stats.identity_status_ns = self.stats.identity_status_ns.saturating_add(status_ns);
        self.stats.quarantined += to_update.len() as u64;
        Ok(SettlementReport {
            transitioned: to_update.len(),
            already_settled: already,
            identity_status_ns: status_ns,
        })
    }

    /// Compatibility entry point. State 2 means persisted; state 3 means the
    /// explicit evaluation publication simulator; state 4 is not completion.
    pub fn settle_batch(
        &mut self,
        targets: &[SettleBinding],
        target_state: i64,
    ) -> Result<(), JournalError> {
        match target_state {
            STATE_PERSISTED => {
                self.mark_persisted(targets)?;
                Ok(())
            }
            STATE_PUBLISHED => {
                self.simulate_publish_admissions(targets)?;
                Ok(())
            }
            _ => Err(JournalError::InvalidInput("invalid target state")),
        }
    }

    /// Bounded payload reclamation. Only a published row covered by its
    /// stream's contiguous watermark is eligible; the identity row and its
    /// stream position are never removed.
    pub fn reclaim(&mut self) -> Result<usize, JournalError> {
        self.ensure_schema_unchanged()?;
        let limit = self.config.reclaim_batch.min(MAX_RECLAIM_BATCH);
        if limit == 0 {
            return Ok(0);
        }
        let transaction = begin_immediate(&mut self.connection, &mut self.stats)?;
        let mut statement = transaction.prepare(RECLAIM_SELECT_SQL)?;
        let eligible = statement
            .query_map(params![limit as i64], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(statement);
        let mut changed = 0usize;
        let mut reclaimed_bytes = 0u64;
        for (seq, payload_bytes) in &eligible {
            let rows = transaction.execute(
                "UPDATE pending SET envelope = NULL, payload_bytes = 0
                 WHERE admission_seq = ?1 AND state = 3 AND envelope IS NOT NULL",
                params![seq],
            )?;
            if rows != 1 {
                return Err(JournalError::Corrupt(format!(
                    "reclaim for {seq} changed {rows} rows"
                )));
            }
            changed += rows;
            reclaimed_bytes = reclaimed_bytes.saturating_add((*payload_bytes).max(0) as u64);
        }
        if changed != 0 {
            transaction.execute(
                "UPDATE journal_meta SET
                    retained_envelope_bytes = retained_envelope_bytes - ?1,
                    retained_envelope_records = retained_envelope_records - ?2
                 WHERE id = 1",
                params![reclaimed_bytes as i64, changed as i64],
            )?;
        }
        match transaction.commit() {
            Ok(()) => {}
            Err(error) => {
                let mapped = map_commit_error(error);
                if matches!(mapped, JournalError::Busy) {
                    self.stats.busy = self.stats.busy.saturating_add(1);
                } else if matches!(mapped, JournalError::AmbiguousCommit(_)) {
                    self.stats.ambiguous_commits = self.stats.ambiguous_commits.saturating_add(1);
                }
                return Err(mapped);
            }
        }
        if changed != 0 {
            self.meta.retained_envelope_bytes = self
                .meta
                .retained_envelope_bytes
                .saturating_sub(reclaimed_bytes);
            self.meta.retained_envelope_records = self
                .meta
                .retained_envelope_records
                .saturating_sub(changed as i64);
            self.stats.reclaimed += changed as u64;
            self.stats.reclaim_runs += 1;
            self.reclaimed_since_vacuum += changed as u64;
        }
        Ok(changed)
    }

    /// Maintenance is called by the owning adapter between admission batches.
    /// The compatibility wrapper returns only the reclaimed row count.
    pub fn maintain(&mut self) -> Result<usize, JournalError> {
        self.maintain_with_report()
            .map(|report| report.reclaimed_rows)
    }

    /// Maintenance with per-phase durations. Identity-status projection is no
    /// longer a maintenance scan: it is updated inside the already-bound
    /// completion transactions. Aggregate totals are O(1) counters.
    pub fn maintain_with_report(&mut self) -> Result<MaintenanceReport, JournalError> {
        let total_started = Instant::now();

        let reclaim_started = Instant::now();
        let reclaimed = self.reclaim()?;
        let reclaim_ns = reclaim_started.elapsed().as_nanos();

        let mut vacuum_ran = false;
        let mut vacuum_ns = 0u128;
        if self.config.vacuum_after_reclaimed != 0
            && self.reclaimed_since_vacuum >= self.config.vacuum_after_reclaimed
        {
            let vacuum_started = Instant::now();
            self.connection
                .execute_batch("PRAGMA incremental_vacuum(128)")
                .map_err(|error| JournalError::Io(error.to_string()))?;
            vacuum_ns = vacuum_started.elapsed().as_nanos();
            vacuum_ran = true;
            self.reclaimed_since_vacuum = 0;
        }

        let total_ns = total_started.elapsed().as_nanos();
        self.stats.last_maintenance_ns = total_ns;
        self.stats.maintenance_runs = self.stats.maintenance_runs.saturating_add(1);
        self.stats.maintenance_total_ns = self.stats.maintenance_total_ns.saturating_add(total_ns);
        self.stats.maintenance_max_ns = self.stats.maintenance_max_ns.max(total_ns);
        self.stats.maintenance_reclaim_ns =
            self.stats.maintenance_reclaim_ns.saturating_add(reclaim_ns);
        self.stats.maintenance_vacuum_ns =
            self.stats.maintenance_vacuum_ns.saturating_add(vacuum_ns);
        if vacuum_ran {
            self.stats.maintenance_vacuum_runs =
                self.stats.maintenance_vacuum_runs.saturating_add(1);
        }
        Ok(MaintenanceReport {
            reclaimed_rows: reclaimed,
            reclaim_ns,
            vacuum_ran,
            vacuum_ns,
            total_ns,
        })
    }

    pub fn pending_incomplete(&self) -> Result<i64, JournalError> {
        Ok(self.connection.query_row(
            "SELECT COUNT(*) FROM pending WHERE state IN (?1, ?2)",
            params![STATE_ADMITTED, STATE_PERSISTED],
            |row| row.get(0),
        )?)
    }

    pub fn pending_quarantined(&self) -> Result<i64, JournalError> {
        Ok(self.connection.query_row(
            "SELECT COUNT(*) FROM pending WHERE state = ?1",
            params![STATE_QUARANTINED],
            |row| row.get(0),
        )?)
    }

    /// Keyset page over every retained pending row, including reclaimed ones.
    pub fn pending_page(&self, after_seq: i64, limit: usize) -> Result<PendingPage, JournalError> {
        self.pending_page_inner(after_seq, limit, false)
    }

    /// Keyset page over un-published work (admitted, persisted, quarantined).
    pub fn pending_unsettled_page(
        &self,
        after_seq: i64,
        limit: usize,
    ) -> Result<PendingPage, JournalError> {
        self.pending_page_inner(after_seq, limit, true)
    }

    fn pending_page_inner(
        &self,
        after_seq: i64,
        limit: usize,
        unsettled_only: bool,
    ) -> Result<PendingPage, JournalError> {
        if limit == 0 || limit > MAX_PENDING_PAGE {
            return Err(JournalError::InvalidInput(
                "pending page limit out of range",
            ));
        }
        let sql = if unsettled_only {
            "SELECT admission_seq, project_id, sender_id, kind, destination_id,
                    party_a, party_b, stream_seq, client_message_id, server_message_id,
                    canonical_timestamp_ms, payload_fingerprint, envelope, payload_bytes,
                    state, admitted_at_ms, settled_at_ms
             FROM pending
             WHERE admission_seq > ?1 AND state IN (?3, ?4, ?5)
             ORDER BY admission_seq LIMIT ?2"
        } else {
            "SELECT admission_seq, project_id, sender_id, kind, destination_id,
                    party_a, party_b, stream_seq, client_message_id, server_message_id,
                    canonical_timestamp_ms, payload_fingerprint, envelope, payload_bytes,
                    state, admitted_at_ms, settled_at_ms
             FROM pending
             WHERE admission_seq > ?1
             ORDER BY admission_seq LIMIT ?2"
        };
        let mut statement = self.connection.prepare(sql)?;
        let mut rows = Vec::with_capacity(limit);
        if unsettled_only {
            let mapped = statement.query_map(
                params![
                    after_seq,
                    limit as i64,
                    STATE_ADMITTED,
                    STATE_PERSISTED,
                    STATE_QUARANTINED
                ],
                pending_tuple,
            )?;
            for row in mapped {
                rows.push(parse_pending(row?)?);
            }
        } else {
            let mapped = statement.query_map(params![after_seq, limit as i64], pending_tuple)?;
            for row in mapped {
                rows.push(parse_pending(row?)?);
            }
        }
        let next_after_seq = if rows.len() == limit {
            rows.last().map(|row| row.admission_seq)
        } else {
            None
        };
        Ok(PendingPage {
            rows,
            next_after_seq,
        })
    }

    pub fn lookup_admission(&self, admission_seq: i64) -> Result<Option<Lookup>, JournalError> {
        let row: Option<LookupTuple> = self
            .connection
            .query_row(
                "SELECT admission_seq, stream_seq, server_message_id,
                        payload_fingerprint, canonical_timestamp_ms, state
                 FROM pending WHERE admission_seq = ?1",
                params![admission_seq],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((admission_seq, stream_seq, server, fingerprint, timestamp, status)) = row else {
            return Ok(None);
        };
        Ok(Some(Lookup {
            admission_seq,
            stream_seq,
            server_message_id: checked_blob16(server, "server_message_id")?,
            payload_fingerprint: checked_blob32(fingerprint, "payload_fingerprint")?,
            canonical_timestamp_ms: timestamp,
            status,
        }))
    }

    pub fn lookup_scope(
        &self,
        project: &str,
        sender: &str,
        kind: u8,
        destination: &str,
        client: &[u8; 16],
    ) -> Result<Option<Lookup>, JournalError> {
        let scope = Scope {
            project_id: project.to_string(),
            sender_id: sender.to_string(),
            kind,
            destination_id: destination.to_string(),
            client_message_id: *client,
        };
        let Some(identity) = select_identity(&self.connection, &scope)? else {
            return Ok(None);
        };
        let pending = load_pending(&self.connection, identity.admission_seq)?
            .ok_or_else(|| JournalError::Corrupt("identity has no pending row".into()))?;
        Ok(Some(Lookup {
            admission_seq: identity.admission_seq,
            stream_seq: pending.stream_seq,
            server_message_id: identity.server_message_id,
            payload_fingerprint: identity.payload_fingerprint,
            canonical_timestamp_ms: identity.canonical_timestamp_ms,
            status: identity.status,
        }))
    }

    /// Envelope presence is part of the recovery contract for un-published
    /// rows. Published rows may be reclaimed and are proven by state plus the
    /// stream watermark.
    pub fn envelope_present(&self, admission_seq: i64) -> Result<bool, JournalError> {
        Ok(self.connection.query_row(
            "SELECT envelope IS NOT NULL FROM pending WHERE admission_seq = ?1",
            params![admission_seq],
            |row| row.get::<_, i64>(0).map(|value| value != 0),
        )?)
    }

    pub fn quick_check(&self) -> Result<String, JournalError> {
        Ok(self
            .connection
            .query_row("PRAGMA quick_check", [], |row| row.get(0))?)
    }

    /// Explicit integrity diagnostic. This performs the historical COUNTs that
    /// are deliberately absent from open/recovery.
    pub fn diagnostic(&self) -> Result<IntegrityReport, JournalError> {
        let meta_next_admission_seq: i64 = self.connection.query_row(
            "SELECT next_admission_seq FROM journal_meta WHERE id = 1",
            [],
            |row| row.get(0),
        )?;
        let identity_rows: i64 =
            self.connection
                .query_row("SELECT COUNT(*) FROM identities", [], |row| row.get(0))?;
        let pending_rows: i64 =
            self.connection
                .query_row("SELECT COUNT(*) FROM pending", [], |row| row.get(0))?;
        let incomplete_rows: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM pending WHERE state IN (?1, ?2)",
            params![STATE_ADMITTED, STATE_PERSISTED],
            |row| row.get(0),
        )?;
        let quarantined_rows: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM pending WHERE state = ?1",
            params![STATE_QUARANTINED],
            |row| row.get(0),
        )?;
        let published_rows: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM pending WHERE state = ?1",
            params![STATE_PUBLISHED],
            |row| row.get(0),
        )?;
        let published_beyond_watermark: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM pending p
             JOIN streams s
               ON s.project_id = p.project_id AND s.kind = p.kind
              AND s.party_a = p.party_a AND s.party_b = p.party_b
             WHERE p.state = ?1 AND p.stream_seq > s.published_through_seq",
            params![STATE_PUBLISHED],
            |row| row.get(0),
        )?;
        let stream_rows: i64 =
            self.connection
                .query_row("SELECT COUNT(*) FROM streams", [], |row| row.get(0))?;
        let stream_counter_mismatches: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM streams s
             WHERE s.next_stream_seq - 1 != COALESCE((
                 SELECT MAX(p.stream_seq) FROM pending p
                 WHERE p.project_id = s.project_id AND p.kind = s.kind
                   AND p.party_a = s.party_a AND p.party_b = s.party_b), 0)",
            [],
            |row| row.get(0),
        )?;
        let meta = self.resource_state()?;
        let (retained_envelope_bytes, retained_envelope_records): (i64, i64) =
            self.connection.query_row(
                "SELECT COALESCE(SUM(payload_bytes), 0), COUNT(*)
                 FROM pending WHERE envelope IS NOT NULL",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
        let (unsettled_charge_bytes, unsettled_records): (i64, i64) = self.connection.query_row(
            "SELECT COALESCE(SUM(resource_charge_bytes), 0), COUNT(*)
             FROM pending WHERE state IN (?1, ?2, ?3)",
            params![STATE_ADMITTED, STATE_PERSISTED, STATE_QUARANTINED],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok(IntegrityReport {
            meta_next_admission_seq,
            identity_rows,
            pending_rows,
            incomplete_rows,
            quarantined_rows,
            published_rows,
            published_beyond_watermark,
            stream_rows,
            stream_counter_mismatches,
            meta_retained_envelope_bytes: meta.retained_envelope_bytes,
            meta_retained_envelope_records: meta.retained_envelope_records,
            meta_unsettled_charge_bytes: meta.unsettled_charge_bytes,
            meta_unsettled_records: meta.unsettled_records,
            retained_envelope_bytes: retained_envelope_bytes.max(0) as u64,
            retained_envelope_records,
            unsettled_charge_bytes: unsettled_charge_bytes.max(0) as u64,
            unsettled_records,
        })
    }

    /// Structural query plans for the formerly quadratic maintenance and
    /// publication paths. Tests assert the named indexes and both interval
    /// bounds appear; the plan evidence is generated from the same SQL the
    /// journal executes.
    pub fn query_plans(&self) -> Result<QueryPlans, JournalError> {
        Ok(QueryPlans {
            reclaim: explain_query_plan(&self.connection, RECLAIM_SELECT_SQL)?,
            identity_status: explain_query_plan(
                &self.connection,
                UPDATE_IDENTITY_STATUS_BY_ADMISSION_SQL,
            )?,
            publish_identity_status: explain_query_plan(
                &self.connection,
                PUBLISH_IDENTITY_STATUS_SQL,
            )?,
            publish_interval_read: explain_query_plan(
                &self.connection,
                PUBLISH_INTERVAL_COUNT_SQL,
            )?,
            publish_interval_update: explain_query_plan(
                &self.connection,
                PUBLISH_INTERVAL_UPDATE_SQL,
            )?,
        })
    }

    pub fn storage_bytes(&self) -> u64 {
        total_storage_bytes(&self.path)
    }

    pub fn close(self) -> Result<(), JournalError> {
        self.close_with_report().map(|_| ())
    }

    /// Measures the observed close path: checkpoint-thread join plus the
    /// controlled final PASSIVE/TRUNCATE and connection close. This is not a
    /// hard OS fsync guarantee and never force-kills the checkpoint worker.
    ///
    /// The returned components are nested, not additive alternatives; see
    /// [`CloseReport`]. The SQLite-internal shutdown busy wait is not isolated
    /// and stays `None`, though it is included in the combined checkpoint
    /// timings. If the connection close fails, the error is returned and the
    /// measured report is discarded.
    pub fn close_with_report(mut self) -> Result<CloseReport, JournalError> {
        let started = Instant::now();
        let checkpoint = if let Some(worker) = self.checkpoint.take() {
            worker.stop_with_report()
        } else {
            CheckpointStopReport::default()
        };
        let close_started = Instant::now();
        self.connection
            .close()
            .map_err(|(_, error)| JournalError::Io(error.to_string()))?;
        let connection_close_ns = close_started.elapsed().as_nanos();
        Ok(CloseReport {
            checkpoint: checkpoint.stats,
            shutdown_ns: started.elapsed().as_nanos(),
            checkpoint_join_ns: checkpoint.join_ns,
            final_checkpoint_ns: checkpoint.final_checkpoint_ns,
            final_checkpoint: checkpoint.final_checkpoint,
            connection_close_ns,
            checkpoint_busy_wait_ns: None,
        })
    }

    fn ensure_schema_unchanged(&mut self) -> Result<(), JournalError> {
        let current: i64 = self
            .connection
            .query_row("PRAGMA schema_version", [], |row| row.get(0))?;
        if current != self.schema_cookie {
            schema::validate_objects(&self.connection)?;
            self.schema_cookie = current;
        }
        Ok(())
    }

    fn check_storage(&mut self, incoming: u64) -> Result<(), JournalError> {
        self.admissions_since_storage_check = self.admissions_since_storage_check.saturating_add(1);
        let interval = self.config.storage_check_interval.max(1);
        let due = !self.storage_checked_once
            || self.pressure_latched
            || self.backlog_paused
            || self.admissions_since_storage_check >= interval;
        if !due {
            return Ok(());
        }
        self.storage_checked_once = true;
        self.admissions_since_storage_check = 0;

        let db_bytes = try_required_file_size(&self.path).map_err(|error| {
            self.pressure_latched = true;
            self.stats.stat_failures += 1;
            JournalError::StorageStat {
                path: self.path.display().to_string(),
                error: error.to_string(),
            }
        })?;
        let wal_path = sidecar_path(&self.path, "-wal");
        let wal_bytes = measure_file(&wal_path).map_err(|error| {
            self.pressure_latched = true;
            self.stats.stat_failures += 1;
            JournalError::StorageStat {
                path: wal_path.display().to_string(),
                error: error.to_string(),
            }
        })?;
        let shm_path = sidecar_path(&self.path, "-shm");
        let shm_bytes = measure_file(&shm_path).map_err(|error| {
            self.pressure_latched = true;
            self.stats.stat_failures += 1;
            JournalError::StorageStat {
                path: shm_path.display().to_string(),
                error: error.to_string(),
            }
        })?;
        let used = db_bytes.saturating_add(wal_bytes).saturating_add(shm_bytes);
        self.stats.last_db_bytes = db_bytes;
        self.stats.last_wal_bytes = wal_bytes;
        self.stats.last_shm_bytes = shm_bytes;
        self.stats.max_wal_bytes = self.stats.max_wal_bytes.max(wal_bytes);
        let free = free_disk_bytes(&self.path).map_err(|error| {
            self.pressure_latched = true;
            self.stats.stat_failures += 1;
            JournalError::StorageStat {
                path: self.path.display().to_string(),
                error: format!("statvfs: {error}"),
            }
        })?;

        self.stats.last_free_bytes = free;
        if wal_bytes >= self.config.checkpoint.physical_hard_bytes {
            self.stats.physical_hard_alarms += 1;
        } else if wal_bytes >= self.config.checkpoint.physical_soft_bytes {
            self.stats.physical_soft_alarms += 1;
        }

        let (backlog_bytes, logical_wal_bytes) = self.logical_wal_state()?;
        if logical_wal_bytes >= self.config.checkpoint.physical_hard_bytes {
            let resetter_available = match self.checkpoint.as_ref() {
                Some(worker) => worker.is_alive() && !worker.physical_pressure(),
                None => false,
            };
            if !resetter_available {
                self.pressure_latched = true;
                self.stats.wal_pressure += 1;
                return Err(JournalError::WalPressure {
                    wal_bytes: logical_wal_bytes,
                    hard_bytes: self.config.checkpoint.physical_hard_bytes,
                });
            }
        }
        if self.backlog_paused {
            if backlog_bytes <= self.config.checkpoint.resume_backlog_bytes {
                self.backlog_paused = false;
            }
        } else if backlog_bytes >= self.config.checkpoint.hard_backlog_bytes {
            self.backlog_paused = true;
        }
        if self.backlog_paused {
            self.pressure_latched = true;
            self.stats.backlog_pressure += 1;
            return Err(JournalError::BacklogPressure {
                backlog_bytes,
                hard_bytes: self.config.checkpoint.hard_backlog_bytes,
                resume_bytes: self.config.checkpoint.resume_backlog_bytes,
            });
        }

        let reserve = self
            .config
            .disk_reserve_bytes
            .saturating_add(self.config.admission_overshoot_bytes);
        if free < reserve.saturating_add(incoming) {
            self.pressure_latched = true;
            self.stats.storage_pressure += 1;
            return Err(JournalError::StoragePressure {
                free_bytes: free,
                reserve_bytes: reserve,
                incoming_bytes: incoming,
            });
        }
        if self.config.max_storage_bytes != 0 {
            let reserved = self
                .config
                .completion_reserve_bytes
                .saturating_add(self.config.admission_overshoot_bytes);
            let cap_available = self.config.max_storage_bytes.saturating_sub(reserved);
            if used.saturating_add(incoming) > cap_available {
                self.pressure_latched = true;
                self.stats.storage_cap += 1;
                return Err(JournalError::StorageCap {
                    used_bytes: used,
                    cap_bytes: self.config.max_storage_bytes,
                    incoming_bytes: incoming,
                    completion_reserve_bytes: self.config.completion_reserve_bytes,
                });
            }
        }
        self.pressure_latched = false;
        Ok(())
    }

    /// Logical WAL backlog from the `NOOP` checkpoint pragma: `log - done`.
    /// A `wal_checkpoint` call reports cumulative backfill, not a per-call
    /// increment, so the core never sums checkpointed frames.
    fn logical_wal_state(&mut self) -> Result<(u64, u64), JournalError> {
        let result: rusqlite::Result<(i64, i64)> =
            self.connection
                .query_row("PRAGMA wal_checkpoint(NOOP)", [], |row| {
                    let _busy: i64 = row.get(0)?;
                    Ok((row.get(1)?, row.get(2)?))
                });
        match result {
            Ok((log, done)) => {
                if log < 0 || done < 0 {
                    let wal_bytes =
                        try_file_size(&sidecar_path(&self.path, "-wal")).map_err(|error| {
                            self.pressure_latched = true;
                            self.stats.stat_failures += 1;
                            JournalError::BacklogUnknown {
                                error: format!("stat wal: {error}"),
                            }
                        })?;
                    if wal_bytes == 0 {
                        return Ok((0, 0));
                    }
                    self.pressure_latched = true;
                    self.stats.stat_failures += 1;
                    return Err(JournalError::BacklogUnknown {
                        error: format!(
                            "wal_checkpoint(NOOP) returned log={log} done={done} with a {wal_bytes}-byte WAL"
                        ),
                    });
                }
                let page = self.config.checkpoint.page_size_bytes;
                Ok(((log - done).max(0) as u64 * page, log.max(0) as u64 * page))
            }
            Err(error) => {
                self.pressure_latched = true;
                self.stats.stat_failures += 1;
                Err(JournalError::BacklogUnknown {
                    error: error.to_string(),
                })
            }
        }
    }

    fn check_input(&self, request: &AdmissionRequest) -> Result<(), JournalError> {
        if !is_valid_id(&request.project_id)
            || !is_valid_id(&request.sender_id)
            || !is_valid_id(&request.destination_id)
        {
            return Err(JournalError::InvalidInput("invalid identifier"));
        }
        if request.kind != KIND_DIRECT && request.kind != KIND_ROOM {
            return Err(JournalError::InvalidInput("invalid kind"));
        }
        if request.kind == KIND_DIRECT && request.sender_id == request.destination_id {
            return Err(JournalError::InvalidInput("self conversation"));
        }
        if request.client_message_id.iter().all(|byte| *byte == 0) {
            return Err(JournalError::InvalidInput("nil client message id"));
        }
        validate_content(&request.content)?;
        Ok(())
    }
}

pub type SettleBinding = (i64, [u8; 16], [u8; 32]);

fn begin_read<'a>(
    connection: &'a mut Connection,
    stats: &mut JournalStats,
) -> Result<Transaction<'a>, JournalError> {
    match connection.transaction() {
        Ok(transaction) => Ok(transaction),
        Err(error) => {
            let mapped = map_busy(error);
            if matches!(mapped, JournalError::Busy) {
                stats.busy = stats.busy.saturating_add(1);
            }
            Err(mapped)
        }
    }
}

fn begin_immediate<'a>(
    connection: &'a mut Connection,
    stats: &mut JournalStats,
) -> Result<Transaction<'a>, JournalError> {
    match connection.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(transaction) => Ok(transaction),
        Err(error) => {
            let mapped = map_busy(error);
            if matches!(mapped, JournalError::Busy) {
                stats.busy = stats.busy.saturating_add(1);
            }
            Err(mapped)
        }
    }
}

fn map_busy(error: rusqlite::Error) -> JournalError {
    JournalError::from(error)
}

/// Classify a failed `COMMIT`.
///
/// Only a definitive outcome may be reported as a non-acceptance. BUSY/LOCKED,
/// FULL, corruption and constraint failures are decided by the commit path.
/// SQLITE_IOERR is not: in WAL mode (and with `synchronous=NORMAL`) SQLite can
/// append the commit frame and make it durable before failing in `xShmMap` /
/// `walIndexAppend` while publishing the frame to the shared WAL index. The
/// frame may therefore survive even though this call returned an error, so
/// every primary and extended IOERR is reported as `AmbiguousCommit`. Ordinary
/// statement and transaction-start I/O errors still map to `StorageIo` through
/// `From<rusqlite::Error>`.
fn map_commit_error(error: rusqlite::Error) -> JournalError {
    match &error {
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(
                code.code,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
            ) =>
        {
            JournalError::Busy
        }
        rusqlite::Error::SqliteFailure(code, _) if matches!(code.code, ErrorCode::DiskFull) => {
            JournalError::DiskFull(error.to_string())
        }
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(code.code, ErrorCode::SystemIoFailure) =>
        {
            JournalError::AmbiguousCommit(error.to_string())
        }
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(
                code.code,
                ErrorCode::DatabaseCorrupt
                    | ErrorCode::NotADatabase
                    | ErrorCode::ConstraintViolation
            ) =>
        {
            JournalError::Corrupt(error.to_string())
        }
        _ => JournalError::AmbiguousCommit(error.to_string()),
    }
}

fn validate_targets(targets: &[SettleBinding]) -> Result<TargetMap, JournalError> {
    if targets.len() > MAX_SETTLE_BATCH {
        return Err(JournalError::BatchTooLarge {
            len: targets.len(),
            max: MAX_SETTLE_BATCH,
        });
    }
    let mut unique = BTreeMap::new();
    for (seq, server, fingerprint) in targets {
        if *seq <= 0 {
            return Err(JournalError::InvalidInput("invalid admission sequence"));
        }
        if let Some(existing) = unique.insert(*seq, (*server, *fingerprint))
            && existing != (*server, *fingerprint)
        {
            return Err(JournalError::InvalidInput(
                "conflicting duplicate batch entry",
            ));
        }
    }
    Ok(unique)
}

fn publish_stream_tx(
    transaction: &Transaction<'_>,
    key: &StreamKey,
    through: i64,
) -> Result<PublishStreamOutcome, JournalError> {
    let row: Option<(i64, i64)> = transaction
        .query_row(
            "SELECT next_stream_seq, published_through_seq FROM streams
             WHERE project_id = ?1 AND kind = ?2 AND party_a = ?3 AND party_b = ?4",
            params![&key.project_id, key.kind as i64, &key.party_a, &key.party_b],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((next_stream_seq, published)) = row else {
        return Err(JournalError::Corrupt(
            "publication names an unknown stream".into(),
        ));
    };
    // Idempotent replay: a previous committed publication already covered this
    // watermark (and every lower one).
    if through <= published {
        return Ok(PublishStreamOutcome::default());
    }
    if through >= next_stream_seq {
        return Err(JournalError::NotPublished {
            admission_seq: 0,
            reason: format!(
                "watermark {through} exceeds the last allocated sequence {}",
                next_stream_seq - 1
            ),
        });
    }
    // Trusted same-version journals: `published` was advanced atomically with
    // the state and identity projections that cover it, and the committed APIs
    // in this module never mutate that prefix. Therefore only the newly covered
    // interval `(published, through]` is validated, counted, transitioned and
    // projected. A restored, imported, or otherwise externally produced
    // journal must be separately verified before its watermark is trusted here;
    // this function deliberately does not infer that proof or repair a prefix
    // it cannot prove.
    let offending: Option<i64> = transaction
        .query_row(
            PUBLISH_OFFENDING_SQL,
            params![
                &key.project_id,
                key.kind as i64,
                &key.party_a,
                &key.party_b,
                published,
                through,
                STATE_PERSISTED,
                STATE_PUBLISHED
            ],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(admission_seq) = offending {
        return Err(JournalError::NotPublished {
            admission_seq,
            reason: "newly covered interval is not fully persisted".into(),
        });
    }
    let interval_rows: i64 = transaction.query_row(
        PUBLISH_INTERVAL_COUNT_SQL,
        params![
            &key.project_id,
            key.kind as i64,
            &key.party_a,
            &key.party_b,
            published,
            through
        ],
        |row| row.get(0),
    )?;
    let expected_rows = through - published;
    if interval_rows != expected_rows {
        return Err(JournalError::NotPublished {
            admission_seq: 0,
            reason: format!(
                "stream interval ({published}, {through}] has {interval_rows} rows, expected \
                 {expected_rows}; a gap exists"
            ),
        });
    }
    let (released_charge, released_records): (i64, i64) = transaction.query_row(
        PUBLISH_INTERVAL_CHARGE_SQL,
        params![
            &key.project_id,
            key.kind as i64,
            &key.party_a,
            &key.party_b,
            published,
            through,
            STATE_PERSISTED
        ],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let now = schema::now_ms();
    let changed = transaction.execute(
        PUBLISH_INTERVAL_UPDATE_SQL,
        params![
            STATE_PUBLISHED,
            now,
            &key.project_id,
            key.kind as i64,
            &key.party_a,
            &key.party_b,
            published,
            through,
            STATE_PERSISTED
        ],
    )?;
    if changed as i64 != released_records {
        return Err(JournalError::Corrupt(format!(
            "publication interval ({published}, {through}] changed {changed} rows, expected \
             {released_records}"
        )));
    }
    transaction.execute(
        "UPDATE streams SET published_through_seq = ?1
         WHERE project_id = ?2 AND kind = ?3 AND party_a = ?4 AND party_b = ?5",
        params![
            through,
            &key.project_id,
            key.kind as i64,
            &key.party_a,
            &key.party_b
        ],
    )?;
    transaction.execute(
        "UPDATE journal_meta SET
            unsettled_charge_bytes = unsettled_charge_bytes - ?1,
            unsettled_records = unsettled_records - ?2
         WHERE id = 1",
        params![released_charge, released_records],
    )?;
    let status_started = Instant::now();
    let identity_rows = transaction.execute(
        PUBLISH_IDENTITY_STATUS_SQL,
        params![
            &key.project_id,
            key.kind as i64,
            &key.party_a,
            &key.party_b,
            published,
            through
        ],
    )?;
    let identity_ns = status_started.elapsed().as_nanos();
    Ok(PublishStreamOutcome {
        published_rows: changed,
        released_charge_bytes: released_charge as u64,
        released_records: released_records as usize,
        identity_rows,
        identity_ns,
    })
}

fn explain_query_plan(connection: &Connection, sql: &str) -> Result<Vec<String>, JournalError> {
    // The plan does not depend on parameter values. Replace every numbered
    // placeholder with a valid literal, in descending order so `?10` is not
    // clobbered by `?1`, so the plan can be requested without a parameter
    // vector. The publication statements use up to ?9; the headroom keeps
    // future bind counts safe.
    const MAX_EXPLAIN_PARAMETER: usize = 16;
    let mut bound = sql.to_string();
    for index in (1..=MAX_EXPLAIN_PARAMETER).rev() {
        bound = bound.replace(&format!("?{index}"), "1");
    }
    let mut statement = connection.prepare(&format!("EXPLAIN QUERY PLAN {bound}"))?;
    let rows = statement.query_map([], |row| row.get::<_, String>(3))?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn measure_file(path: &Path) -> std::io::Result<u64> {
    try_file_size(path)
}

/// Conservative unsettled resource charge. This deliberately exceeds raw
/// payload bytes: fixed row/index/WAL metadata plus one page-granular write.
pub fn admission_resource_charge(payload_bytes: usize) -> u64 {
    let page = 4096u64;
    let payload = payload_bytes as u64;
    let rounded = payload.div_ceil(page).saturating_mul(page);
    ADMISSION_RECORD_FIXED_BYTES.saturating_add(rounded)
}

fn request_estimate(request: &AdmissionRequest) -> u64 {
    let ids = request.project_id.len() + request.sender_id.len() + request.destination_id.len();
    (request.content.len() as u64)
        .saturating_add(ids as u64)
        .saturating_add(512)
}

fn allocate_clock_tx(
    transaction: &Transaction<'_>,
    config: &JournalConfig,
) -> Result<(ClockState, u64, u16), JournalError> {
    let clock = schema::read_clock(transaction)?;
    let now_tick = now_tick_100ns().min(MAX_TICK_100NS);
    let now_ms = tick_to_ms(now_tick)?;
    let last_ms = tick_to_ms(clock.last_tick_100ns)?;
    if last_ms > now_ms.saturating_add(config.clock_max_lead_ms) {
        return Err(JournalError::ClockLead {
            tick_ms: last_ms,
            now_ms,
            max_lead_ms: config.clock_max_lead_ms,
        });
    }
    let (tick, seq) = if now_tick > clock.last_tick_100ns {
        (now_tick, 0)
    } else if clock.last_clock_seq < 16_383 {
        (clock.last_tick_100ns, clock.last_clock_seq + 1)
    } else {
        let next = clock
            .last_tick_100ns
            .checked_add(1)
            .ok_or_else(|| JournalError::Corrupt("clock tick overflow".into()))?;
        (next, 0)
    };
    if tick > MAX_TICK_100NS {
        return Err(JournalError::Corrupt(
            "clock tick exceeds the 60-bit range".into(),
        ));
    }
    transaction.execute(
        "UPDATE clock_state SET last_tick_100ns = ?1, last_clock_seq = ?2 WHERE id = 1",
        params![tick as i64, seq as i64],
    )?;
    Ok((clock, tick, seq))
}

#[derive(Debug, Clone)]
struct Scope {
    project_id: String,
    sender_id: String,
    kind: u8,
    destination_id: String,
    client_message_id: [u8; 16],
}

impl From<&AdmissionRequest> for Scope {
    fn from(request: &AdmissionRequest) -> Self {
        Self {
            project_id: request.project_id.clone(),
            sender_id: request.sender_id.clone(),
            kind: request.kind,
            destination_id: request.destination_id.clone(),
            client_message_id: request.client_message_id,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct PublishStreamOutcome {
    published_rows: usize,
    released_charge_bytes: u64,
    released_records: usize,
    identity_rows: usize,
    identity_ns: u128,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct StreamKey {
    project_id: String,
    kind: u8,
    party_a: String,
    party_b: String,
}

#[derive(Debug, Clone)]
struct IdentityRow {
    admission_seq: i64,
    server_message_id: [u8; 16],
    payload_fingerprint: [u8; 32],
    canonical_timestamp_ms: i64,
    status: i64,
}

fn select_identity(
    connection: &Connection,
    scope: &Scope,
) -> Result<Option<IdentityRow>, JournalError> {
    let row: Option<IdentityTuple> = connection
        .query_row(
            "SELECT admission_seq, server_message_id, payload_fingerprint,
                    canonical_timestamp_ms, status
             FROM identities
             WHERE project_id = ?1 AND sender_id = ?2 AND kind = ?3
               AND destination_id = ?4 AND client_message_id = ?5",
            params![
                &scope.project_id,
                &scope.sender_id,
                scope.kind as i64,
                &scope.destination_id,
                &scope.client_message_id[..]
            ],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    let Some((admission_seq, server, fingerprint, created, status)) = row else {
        return Ok(None);
    };
    Ok(Some(IdentityRow {
        admission_seq,
        server_message_id: checked_blob16(server, "server_message_id")?,
        payload_fingerprint: checked_blob32(fingerprint, "payload_fingerprint")?,
        canonical_timestamp_ms: created,
        status,
    }))
}

type TargetMap = BTreeMap<i64, ([u8; 16], [u8; 32])>;
type IdentityTuple = (i64, Vec<u8>, Vec<u8>, i64, i64);
type LookupTuple = (i64, i64, Vec<u8>, Vec<u8>, i64, i64);

type PendingTuple = (
    i64,
    String,
    String,
    i64,
    String,
    String,
    String,
    i64,
    Vec<u8>,
    Vec<u8>,
    i64,
    Vec<u8>,
    Option<Vec<u8>>,
    i64,
    i64,
    i64,
    Option<i64>,
);

fn pending_tuple(row: &rusqlite::Row<'_>) -> rusqlite::Result<PendingTuple> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
        row.get(13)?,
        row.get(14)?,
        row.get(15)?,
        row.get(16)?,
    ))
}

fn parse_pending(row: PendingTuple) -> Result<PendingEnvelope, JournalError> {
    let (
        admission_seq,
        project_id,
        sender_id,
        kind,
        destination_id,
        party_a,
        party_b,
        stream_seq,
        client,
        server,
        canonical_timestamp_ms,
        fingerprint,
        envelope,
        payload_bytes,
        state,
        admitted_at_ms,
        settled_at_ms,
    ) = row;
    let kind = u8::try_from(kind)
        .map_err(|_| JournalError::Corrupt(format!("kind {kind} out of range")))?;
    Ok(PendingEnvelope {
        admission_seq,
        project_id,
        sender_id,
        kind,
        destination_id,
        party_a,
        party_b,
        stream_seq,
        client_message_id: checked_blob16(client, "client_message_id")?,
        server_message_id: checked_blob16(server, "server_message_id")?,
        canonical_timestamp_ms,
        payload_fingerprint: checked_blob32(fingerprint, "payload_fingerprint")?,
        envelope,
        payload_bytes,
        state,
        admitted_at_ms,
        settled_at_ms,
    })
}

fn load_pending(
    connection: &Connection,
    admission_seq: i64,
) -> Result<Option<PendingEnvelope>, JournalError> {
    let row: Option<PendingTuple> = connection
        .query_row(
            "SELECT admission_seq, project_id, sender_id, kind, destination_id,
                    party_a, party_b, stream_seq, client_message_id, server_message_id,
                    canonical_timestamp_ms, payload_fingerprint, envelope, payload_bytes,
                    state, admitted_at_ms, settled_at_ms
             FROM pending WHERE admission_seq = ?1",
            params![admission_seq],
            pending_tuple,
        )
        .optional()?;
    row.map(parse_pending).transpose()
}

fn checked_blob16(value: Vec<u8>, field: &'static str) -> Result<[u8; 16], JournalError> {
    value.try_into().map_err(|bytes: Vec<u8>| {
        JournalError::Corrupt(format!("{field} has length {} instead of 16", bytes.len()))
    })
}

fn checked_blob32(value: Vec<u8>, field: &'static str) -> Result<[u8; 32], JournalError> {
    value.try_into().map_err(|bytes: Vec<u8>| {
        JournalError::Corrupt(format!("{field} has length {} instead of 32", bytes.len()))
    })
}

/// Production-compatible content gate from `peroxo/src/validate.rs`.
///
/// The limit is 4000 Unicode scalar values, not bytes; 4000 four-byte
/// characters are exactly 16 000 UTF-8 bytes and are accepted. The content is
/// stored untrimmed, but whitespace-only content is rejected. Newline, tab and
/// carriage return are the only permitted control characters.
pub fn validate_content(content: &[u8]) -> Result<(), JournalError> {
    if content.is_empty() || content.len() > MAX_CONTENT_BYTES {
        return Err(JournalError::InvalidInput("invalid content"));
    }
    let text = std::str::from_utf8(content)
        .map_err(|_| JournalError::InvalidInput("invalid content encoding"))?;
    if text.trim().is_empty() {
        return Err(JournalError::InvalidInput("message content is empty"));
    }
    if text.chars().count() > MAX_CONTENT_CHARS {
        return Err(JournalError::InvalidInput("message content is too long"));
    }
    if text.chars().any(|character| {
        character.is_control() && character != '\n' && character != '\r' && character != '\t'
    }) {
        return Err(JournalError::InvalidInput(
            "message content contains control characters",
        ));
    }
    Ok(())
}

pub fn is_valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_ID_LEN
        && value.chars().all(|character| character.is_ascii_graphic())
}

/// The production-compatible `payload_fingerprint` algorithm.
///
/// Byte-for-byte match with `chat-service/src/queries.rs`:
/// `SHA-256("peroxo.message-identity.v1" || LP64(project) || LP64(sender) ||
/// LP64(destination) || LP64(content) || kind || client_uuid)`.
pub fn payload_fingerprint(
    project_id: &str,
    sender_id: &str,
    kind: u8,
    destination_id: &str,
    client_message_id: &[u8; 16],
    content: &[u8],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"peroxo.message-identity.v1");
    for field in [
        project_id.as_bytes(),
        sender_id.as_bytes(),
        destination_id.as_bytes(),
        content,
    ] {
        hasher.update((field.len() as u64).to_be_bytes());
        hasher.update(field);
    }
    hasher.update([kind]);
    hasher.update(client_message_id);
    hasher.finalize().into()
}

pub fn canonical_parties(sender: &str, destination: &str, kind: u8) -> (String, String) {
    if kind == KIND_DIRECT {
        if sender < destination {
            (sender.to_string(), destination.to_string())
        } else {
            (destination.to_string(), sender.to_string())
        }
    } else {
        (destination.to_string(), String::new())
    }
}

fn parties(request: &AdmissionRequest) -> (String, String) {
    canonical_parties(&request.sender_id, &request.destination_id, request.kind)
}

pub fn now_tick_100ns() -> u64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let hundred_ns = elapsed.as_nanos() / 100;
    GREGORIAN_OFFSET_100NS.saturating_add(hundred_ns as u64)
}

pub fn tick_to_ms(tick_100ns: u64) -> Result<i64, JournalError> {
    if !(GREGORIAN_OFFSET_100NS..=MAX_TICK_100NS).contains(&tick_100ns) {
        return Err(JournalError::InvalidInput("tick outside 60-bit range"));
    }
    i64::try_from((tick_100ns - GREGORIAN_OFFSET_100NS) / 10_000)
        .map_err(|_| JournalError::InvalidInput("timestamp overflow"))
}

pub fn canonical_ms(tick_100ns: u64) -> Result<i64, JournalError> {
    tick_to_ms(tick_100ns)
}

/// Stable per-authority v1 node id. The multicast bit keeps it distinct from a
/// real MAC address.
pub fn derive_authority_node(authority_id: &[u8; 16]) -> [u8; 6] {
    let mut hasher = Sha256::new();
    hasher.update(b"peroxo.authority.node.v1");
    hasher.update(authority_id);
    let digest = hasher.finalize();
    let mut node = [0u8; 6];
    node.copy_from_slice(&digest[0..6]);
    node[0] |= 0x01;
    node
}

fn timeuuid_from_tick(tick_100ns: u64, clock_seq: u16, node: &[u8; 6]) -> [u8; 16] {
    let time_low = (tick_100ns & 0xFFFF_FFFF) as u32;
    let time_mid = ((tick_100ns >> 32) & 0xFFFF) as u16;
    let time_hi = 0x1000 | ((tick_100ns >> 48) & 0x0FFF) as u16;
    let mut bytes = [0u8; 16];
    bytes[0..4].copy_from_slice(&time_low.to_be_bytes());
    bytes[4..6].copy_from_slice(&time_mid.to_be_bytes());
    bytes[6..8].copy_from_slice(&time_hi.to_be_bytes());
    bytes[8] = 0x80 | ((clock_seq >> 8) as u8 & 0x3F);
    bytes[9] = clock_seq as u8;
    bytes[10..16].copy_from_slice(node);
    bytes
}

/// Recover the 60-bit v1 tick, rejecting non-v1 and non-RFC-variant ids.
pub fn timeuuid_tick(id: &[u8; 16]) -> Option<u64> {
    let version = id[6] >> 4;
    let variant = id[8] & 0xC0;
    if version != 1 || variant != 0x80 {
        return None;
    }
    let time_low = u32::from_be_bytes([id[0], id[1], id[2], id[3]]) as u64;
    let time_mid = u16::from_be_bytes([id[4], id[5]]) as u64;
    let time_hi = u16::from_be_bytes([id[6], id[7]]) as u64 & 0x0FFF;
    Some((time_hi << 48) | (time_mid << 32) | time_low)
}

pub fn timeuuid_ms(id: &[u8; 16]) -> Option<i64> {
    timeuuid_tick(id).and_then(|tick| tick_to_ms(tick).ok())
}

pub fn sleep_retry(attempt: u32) {
    let micros = (100u64 << attempt.min(6)).min(5_000);
    std::thread::sleep(Duration::from_micros(micros));
}

fn validate_paths(path: &Path, allow_missing_main: bool) -> Result<(), JournalError> {
    let parent = path.parent().unwrap_or(Path::new("."));
    let parent_meta = std::fs::metadata(parent).map_err(|error| {
        JournalError::UnsafePath(format!("parent {}: {error}", parent.display()))
    })?;
    if !parent_meta.is_dir() {
        return Err(JournalError::UnsafePath(format!(
            "{} is not a directory",
            parent.display()
        )));
    }
    let mut paths = vec![
        sidecar_path(path, "-wal"),
        sidecar_path(path, "-shm"),
        sidecar_path(path, ".authority.lock"),
    ];
    if !allow_missing_main {
        paths.push(path.to_path_buf());
    } else if std::fs::symlink_metadata(path).is_ok() {
        // An existing main path is still checked for symlink/wrong-type even
        // when initialize expects it to be absent.
        paths.push(path.to_path_buf());
    }
    for candidate in paths {
        match std::fs::symlink_metadata(&candidate) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(JournalError::UnsafePath(format!(
                        "{} is a symbolic link",
                        candidate.display()
                    )));
                }
                if !metadata.is_file() {
                    return Err(JournalError::UnsafePath(format!(
                        "{} is not a regular file",
                        candidate.display()
                    )));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(JournalError::Io(format!(
                    "stat {}: {error}",
                    candidate.display()
                )));
            }
        }
    }
    Ok(())
}

fn acquire_lock(path: &Path) -> Result<File, JournalError> {
    let lock_path = sidecar_path(path, ".authority.lock");
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|error| {
            if error.raw_os_error() == Some(libc::ELOOP) {
                JournalError::UnsafePath(format!("{} is a symbolic link", lock_path.display()))
            } else {
                JournalError::Io(format!("open {}: {error}", lock_path.display()))
            }
        })?;
    // SAFETY: `file` owns a valid descriptor for the duration of the call.
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Err(JournalError::AuthorityBusy);
        }
        return Err(JournalError::Io(format!(
            "flock {}: {error}",
            lock_path.display()
        )));
    }
    let _ = file.set_len(0);
    let _ = writeln!(file, "{}", std::process::id());
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sqlite_failure(extended_code: i32) -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(extended_code),
            Some(format!("injected sqlite error {extended_code}")),
        )
    }

    #[test]
    fn commit_ioerr_is_ambiguous_for_primary_and_extended_codes() {
        for extended in [
            rusqlite::ffi::SQLITE_IOERR,
            rusqlite::ffi::SQLITE_IOERR_WRITE,
            rusqlite::ffi::SQLITE_IOERR_FSYNC,
            rusqlite::ffi::SQLITE_IOERR_SHMOPEN,
            rusqlite::ffi::SQLITE_IOERR_SHMMAP,
        ] {
            let mapped = map_commit_error(sqlite_failure(extended));
            assert!(
                matches!(mapped, JournalError::AmbiguousCommit(_)),
                "commit IOERR {extended} mapped to {mapped:?}"
            );
            assert!(mapped.is_retryable(), "{mapped:?}");
        }
    }

    #[test]
    fn commit_full_busy_and_locked_keep_typed_outcomes() {
        let full = map_commit_error(sqlite_failure(rusqlite::ffi::SQLITE_FULL));
        assert!(matches!(full, JournalError::DiskFull(_)), "{full:?}");
        assert!(full.is_capacity(), "{full:?}");

        for busy in [
            rusqlite::ffi::SQLITE_BUSY,
            rusqlite::ffi::SQLITE_BUSY_SNAPSHOT,
        ] {
            let mapped = map_commit_error(sqlite_failure(busy));
            assert!(
                matches!(mapped, JournalError::Busy),
                "commit BUSY {busy} mapped to {mapped:?}"
            );
        }
        for locked in [
            rusqlite::ffi::SQLITE_LOCKED,
            rusqlite::ffi::SQLITE_LOCKED_SHAREDCACHE,
        ] {
            let mapped = map_commit_error(sqlite_failure(locked));
            assert!(
                matches!(mapped, JournalError::Busy),
                "commit LOCKED {locked} mapped to {mapped:?}"
            );
        }
    }

    #[test]
    fn commit_corruption_and_constraint_keep_typed_outcomes() {
        for code in [
            rusqlite::ffi::SQLITE_CORRUPT,
            rusqlite::ffi::SQLITE_NOTADB,
            rusqlite::ffi::SQLITE_CONSTRAINT,
        ] {
            let mapped = map_commit_error(sqlite_failure(code));
            assert!(
                matches!(mapped, JournalError::Corrupt(_)),
                "commit code {code} mapped to {mapped:?}"
            );
        }
    }

    #[test]
    fn statement_ioerr_remains_storage_io() {
        for extended in [
            rusqlite::ffi::SQLITE_IOERR,
            rusqlite::ffi::SQLITE_IOERR_WRITE,
            rusqlite::ffi::SQLITE_IOERR_SHMOPEN,
            rusqlite::ffi::SQLITE_IOERR_SHMMAP,
        ] {
            let mapped = JournalError::from(sqlite_failure(extended));
            assert!(
                matches!(mapped, JournalError::StorageIo(_)),
                "statement IOERR {extended} mapped to {mapped:?}"
            );
        }
    }

    #[test]
    fn ordinary_statement_errors_keep_existing_classification() {
        assert!(matches!(
            JournalError::from(sqlite_failure(rusqlite::ffi::SQLITE_FULL)),
            JournalError::DiskFull(_)
        ));
        assert!(matches!(
            JournalError::from(sqlite_failure(rusqlite::ffi::SQLITE_BUSY)),
            JournalError::Busy
        ));
        let ordinary = JournalError::from(rusqlite::Error::ExecuteReturnedResults);
        assert!(matches!(ordinary, JournalError::Io(_)), "{ordinary:?}");
    }
}
