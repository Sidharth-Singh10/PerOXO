//! Connection configuration and runtime verification.
//!
//! Every PRAGMA here is chosen for a reason; none is a blind "performance"
//! setting. Both the writer and the checkpoint connection apply the same
//! per-connection pragmas, because several of them (synchronous,
//! wal_autocheckpoint, cache_size, busy_timeout) are per connection, not
//! properties of the database file.
//!
//! The checkpoint connection deliberately receives a *short* busy timeout.
//! SQLite's `PASSIVE` checkpoint never invokes the busy handler, and the
//! controlled `FULL`/`TRUNCATE` escalations must fail with `busy` quickly
//! instead of stalling the owning writer for seconds.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::Connection;

/// Minimum SQLite version required by the design.
///
/// The bundled library is verified at runtime from `rusqlite::version_number`,
/// not assumed from the Cargo feature name. 3.51.3 contains the WAL-reset fix
/// described at <https://www.sqlite.org/wal.html#walresetbug>.
pub const MIN_SQLITE_VERSION: i32 = 3_051_003; // 3.51.3
pub const MIN_SQLITE_VERSION_TEXT: &str = "3.51.3";

/// `application_id` written into the database header. It lets an explicit open
/// reject an unrelated SQLite database before reading any schema object.
pub const APPLICATION_ID: i64 = 0x5045_5258; // "PERX"

/// Candidate completion reserve after the resource review: 128 MiB. This is a
/// pre-freeze proposal, not an accepted production value.
pub const COMPLETION_RESERVE_BYTES: u64 = 128 * 1024 * 1024;
/// Safety reserve: 512 MiB.
pub const SAFETY_RESERVE_BYTES: u64 = 512 * 1024 * 1024;
/// Candidate total reserve: completion + safety = 640 MiB (pre-freeze).
pub const RESERVE_BYTES: u64 = COMPLETION_RESERVE_BYTES + SAFETY_RESERVE_BYTES;
/// Absolute reserve floor retained by policy; acceptance must never go below it.
pub const RESERVE_FLOOR_BYTES: u64 = 528 * 1024 * 1024;
/// Rev4 admission overshoot allowance: 64 MiB.
pub const ADMISSION_OVERSHOOT_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct CheckpointPolicy {
    /// PASSIVE cadence while logical backlog is non-zero.
    pub backlog_interval: Duration,
    /// PASSIVE cadence while the WAL is idle/complete.
    pub idle_interval: Duration,
    /// Logical backlog (`log - done`) that triggers an extra PASSIVE and is
    /// reported as the soft threshold.
    pub soft_backlog_bytes: u64,
    /// Logical backlog at which new admissions pause.
    pub hard_backlog_bytes: u64,
    /// Admissions resume only after backlog falls to or below this value.
    pub resume_backlog_bytes: u64,
    /// Physical WAL high-water that triggers a controlled RESTART after a
    /// complete PASSIVE. This is a reset/capacity signal, not logical backlog.
    pub physical_soft_bytes: u64,
    /// Physical WAL high-water for a starved-reset TRUNCATE emergency and,
    /// once the reset cannot complete within the starvation interval, an
    /// admission pressure latch.
    pub physical_hard_bytes: u64,
    /// Post-reset truncation hint for SQLite; not an active WAL cap.
    pub journal_size_limit_bytes: u64,
    /// Sustained starvation (`done < log`) before one controlled FULL.
    pub full_escalation_starvation: Duration,
    /// Minimum interval between controlled FULL escalations.
    pub full_min_interval: Duration,
    /// Minimum interval between controlled RESTARTs.
    pub restart_min_interval: Duration,
    /// Bounded checkpoint event ring.
    pub event_capacity: usize,
    /// SQLite page size used to convert frames to bytes.
    pub page_size_bytes: u64,
}

impl Default for CheckpointPolicy {
    fn default() -> Self {
        Self {
            backlog_interval: Duration::from_millis(100),
            idle_interval: Duration::from_millis(500),
            soft_backlog_bytes: 8 * 1024 * 1024,
            hard_backlog_bytes: 64 * 1024 * 1024,
            resume_backlog_bytes: 32 * 1024 * 1024,
            physical_soft_bytes: 64 * 1024 * 1024,
            physical_hard_bytes: 256 * 1024 * 1024,
            journal_size_limit_bytes: 64 * 1024 * 1024,
            full_escalation_starvation: Duration::from_secs(1),
            full_min_interval: Duration::from_secs(10),
            restart_min_interval: Duration::from_secs(5),
            event_capacity: 20_000,
            page_size_bytes: 4096,
        }
    }
}

#[derive(Debug, Clone)]
pub struct JournalConfig {
    pub path: PathBuf,
    pub authority_id: [u8; 16],
    pub dataset_epoch: u64,
    /// Explicit page cache for both connections (negative = KiB).
    pub cache_kib: i64,
    /// Do not map the database; predictable behaviour under disk pressure.
    pub mmap_size: u64,
    pub checkpoint: CheckpointPolicy,
    /// Total free-space reserve for completion plus safety. Current candidate
    /// is 640 MiB (128 MiB completion + 512 MiB safety) and is **pre-freeze**
    /// pending resource review; the absolute policy floor remains 528 MiB.
    pub disk_reserve_bytes: u64,
    /// Reject new admissions when db + wal + shm exceeds this (0 = no cap).
    pub max_storage_bytes: u64,
    /// Bytes of `max_storage_bytes` reserved for completion and reclamation.
    /// Candidate default is 128 MiB (pre-freeze); new admissions stop at
    /// `max_storage_bytes - completion_reserve_bytes`.
    pub completion_reserve_bytes: u64,
    /// Bounded overshoot allowance for queued admissions, completion batches,
    /// checkpoint slices and WAL/SHM metadata. The policy cap is 64 MiB.
    pub admission_overshoot_bytes: u64,
    /// How many admissions between storage checks. The policy cap is 256. The
    /// first admission always checks, and pressure is sticky: every admission
    /// checks while latched.
    pub storage_check_interval: u64,
    /// Cap on retained envelope payload bytes across admitted, persisted,
    /// published and quarantined rows. Must be finite unless the explicit
    /// unbounded opt-in is set.
    pub max_retained_envelope_bytes: u64,
    /// Conservative charge budget for unsettled rows (admitted, persisted,
    /// quarantined). The charge includes fixed metadata and page/write
    /// amplification, not raw payload alone.
    pub max_unsettled_charge_bytes: u64,
    /// Monotonic cap on retained identities. Must be non-zero unless the
    /// explicitly named unbounded evaluation opt-in is set.
    ///
    /// Identities are retained indefinitely by contract, so the main database
    /// grows monotonically even after payloads are reclaimed. This cap bounds
    /// that growth; a rejected admission never discards accepted work.
    pub max_identities: u64,
    /// Explicit unsafe/unbounded evaluation escape hatch. It is **not** a
    /// production configuration: without it, initialize/open reject a zero
    /// storage cap or a zero identity cap. Set only for short, named
    /// evaluation cells that cannot supply a finite bound.
    pub unsafe_allow_unbounded: bool,
    /// Bounded payload reclamation batch.
    pub reclaim_batch: usize,
    /// Busy timeout for the owning writer connection.
    pub writer_busy_timeout_ms: u64,
    /// Busy timeout for controlled checkpoint escalation. Keep short.
    pub checkpoint_busy_timeout_ms: u64,
    /// Maximum lead of the durable clock over wall time, in milliseconds.
    /// Capped at the production 5-minute skew. This is a local lead bound, not
    /// a global clock proof: a real forward wall jump can still pass, and a
    /// later regression becomes an operational risk outside this core.
    pub clock_max_lead_ms: i64,
    /// Start the background checkpoint worker on open.
    pub start_checkpoint: bool,
    /// Run `incremental_vacuum` after this many reclaimed rows (0 = never).
    pub vacuum_after_reclaimed: u64,
}

impl JournalConfig {
    pub fn new(path: impl Into<PathBuf>, authority_id: [u8; 16], dataset_epoch: u64) -> Self {
        Self {
            path: path.into(),
            authority_id,
            dataset_epoch,
            cache_kib: 16 * 1024,
            mmap_size: 0,
            checkpoint: CheckpointPolicy::default(),
            // candidate: completion 128 MiB + safety 512 MiB = 640 MiB; floor 528 MiB
            disk_reserve_bytes: RESERVE_BYTES,
            max_storage_bytes: 0,
            completion_reserve_bytes: COMPLETION_RESERVE_BYTES,
            admission_overshoot_bytes: ADMISSION_OVERSHOOT_BYTES,
            storage_check_interval: 256,
            max_retained_envelope_bytes: 64 * 1024 * 1024,
            max_unsettled_charge_bytes: 64 * 1024 * 1024,
            max_identities: 0,
            unsafe_allow_unbounded: false,
            reclaim_batch: 256,
            writer_busy_timeout_ms: 50,
            checkpoint_busy_timeout_ms: 100,
            clock_max_lead_ms: 5 * 60 * 1_000,
            start_checkpoint: true,
            vacuum_after_reclaimed: 100_000,
        }
    }

    /// Reject silent unlimited defaults and settings that would overflow when
    /// converted to SQLite's signed integer parameters.
    pub fn validate_bounded(&self) -> Result<(), ConfigError> {
        if !self.unsafe_allow_unbounded {
            if self.max_storage_bytes == 0 {
                return Err(ConfigError::Unbounded {
                    field: "max_storage_bytes",
                });
            }
            if self.max_identities == 0 {
                return Err(ConfigError::Unbounded {
                    field: "max_identities",
                });
            }
            if self.max_retained_envelope_bytes == 0 {
                return Err(ConfigError::Unbounded {
                    field: "max_retained_envelope_bytes",
                });
            }
            if self.max_unsettled_charge_bytes == 0 {
                return Err(ConfigError::Unbounded {
                    field: "max_unsettled_charge_bytes",
                });
            }
        }
        if self.max_retained_envelope_bytes > i64::MAX as u64
            || self.max_unsettled_charge_bytes > i64::MAX as u64
        {
            return Err(ConfigError::InvalidSetting(
                "retained/unsettled byte budgets exceed i64",
            ));
        }
        if self.max_storage_bytes != 0 && self.max_storage_bytes <= self.completion_reserve_bytes {
            return Err(ConfigError::InvalidSetting(
                "max_storage_bytes must be greater than completion_reserve_bytes",
            ));
        }
        if self.cache_kib <= 0 {
            return Err(ConfigError::InvalidSetting("cache_kib must be positive"));
        }
        if self.mmap_size > i64::MAX as u64 {
            return Err(ConfigError::InvalidSetting("mmap_size exceeds i64"));
        }
        if self
            .disk_reserve_bytes
            .checked_add(self.admission_overshoot_bytes)
            .is_none()
        {
            return Err(ConfigError::InvalidSetting(
                "disk_reserve_bytes + admission_overshoot_bytes overflows",
            ));
        }
        if self.storage_check_interval == 0 || self.storage_check_interval > 256 {
            return Err(ConfigError::InvalidSetting(
                "storage_check_interval must be in 1..=256",
            ));
        }
        if self.reclaim_batch == 0 {
            return Err(ConfigError::InvalidSetting(
                "reclaim_batch must be positive",
            ));
        }
        if self.writer_busy_timeout_ms > i32::MAX as u64
            || self.checkpoint_busy_timeout_ms > i32::MAX as u64
        {
            return Err(ConfigError::InvalidSetting("busy timeout exceeds i32"));
        }
        if self.clock_max_lead_ms < 0 || self.clock_max_lead_ms > 5 * 60 * 1_000 {
            return Err(ConfigError::InvalidSetting(
                "clock_max_lead_ms must be in 0..=300000 (production 5-minute bound)",
            ));
        }
        if self.checkpoint.page_size_bytes != 4096 {
            return Err(ConfigError::InvalidSetting(
                "checkpoint.page_size_bytes must be 4096",
            ));
        }
        if self.checkpoint.hard_backlog_bytes == 0
            || self.checkpoint.resume_backlog_bytes >= self.checkpoint.hard_backlog_bytes
            || self.checkpoint.soft_backlog_bytes > self.checkpoint.hard_backlog_bytes
            || self.checkpoint.physical_soft_bytes > self.checkpoint.physical_hard_bytes
        {
            return Err(ConfigError::InvalidSetting(
                "checkpoint thresholds must satisfy soft<=hard, resume<hard, physical_soft<=physical_hard",
            ));
        }
        if self.checkpoint.backlog_interval.is_zero() || self.checkpoint.idle_interval.is_zero() {
            return Err(ConfigError::InvalidSetting(
                "checkpoint intervals must be positive",
            ));
        }
        if self.checkpoint.event_capacity == 0 {
            return Err(ConfigError::InvalidSetting(
                "checkpoint.event_capacity must be positive",
            ));
        }
        if self.checkpoint.journal_size_limit_bytes > i64::MAX as u64 {
            return Err(ConfigError::InvalidSetting(
                "journal_size_limit_bytes exceeds i64",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeInfo {
    pub sqlite_version: String,
    pub sqlite_version_number: i32,
    pub journal_mode: String,
    pub synchronous: i64,
    pub page_size: i64,
    pub auto_vacuum: i64,
    pub journal_size_limit: i64,
    /// `wal_autocheckpoint`; must be 0 because the owner schedules checkpoints.
    pub auto_checkpoint: i64,
    pub foreign_keys: i64,
    pub cache_size: i64,
    pub temp_store: i64,
    pub busy_timeout: i64,
    pub mmap_size: i64,
}

impl fmt::Display for RuntimeInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "sqlite {} ({}), journal_mode={}, synchronous={}, page_size={}, auto_vacuum={}, \
             journal_size_limit={}, autocheckpoint={}, foreign_keys={}, cache_size={}, \
             temp_store={}, busy_timeout={}, mmap_size={}",
            self.sqlite_version,
            self.sqlite_version_number,
            self.journal_mode,
            self.synchronous,
            self.page_size,
            self.auto_vacuum,
            self.journal_size_limit,
            self.auto_checkpoint,
            self.foreign_keys,
            self.cache_size,
            self.temp_store,
            self.busy_timeout,
            self.mmap_size
        )
    }
}

#[derive(Debug)]
pub enum ConfigError {
    Version {
        found: String,
        required: String,
    },
    Io(String),
    Sqlite(String),
    JournalMode(String),
    Synchronous(i64),
    StrayWal(String),
    AuthorityMismatch,
    DatasetMismatch,
    ApplicationId(i64),
    Pragma {
        name: &'static str,
        expected: i64,
        found: i64,
    },
    TooSmallPageSize(i64),
    NotIncrementalAutoVacuum(i64),
    Unbounded {
        field: &'static str,
    },
    InvalidSetting(&'static str),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for ConfigError {}

pub fn check_runtime_version() -> Result<(String, i32), ConfigError> {
    let number = rusqlite::version_number();
    if number < MIN_SQLITE_VERSION {
        return Err(ConfigError::Version {
            found: rusqlite::version().to_string(),
            required: MIN_SQLITE_VERSION_TEXT.to_string(),
        });
    }
    Ok((rusqlite::version().to_string(), number))
}

pub fn pragma_i64(connection: &Connection, pragma: &str) -> Result<i64, ConfigError> {
    connection
        .query_row(&format!("PRAGMA {pragma}"), [], |row| row.get(0))
        .map_err(|error| ConfigError::Sqlite(format!("PRAGMA {pragma}: {error}")))
}

pub fn pragma_i64_optional(connection: &Connection, pragma: &str) -> Result<i64, ConfigError> {
    connection
        .query_row(&format!("PRAGMA {pragma}"), [], |row| row.get(0))
        .or_else(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => Ok(0),
            other => Err(ConfigError::Sqlite(format!("PRAGMA {pragma}: {other}"))),
        })
}

pub fn pragma_text(connection: &Connection, pragma: &str) -> Result<String, ConfigError> {
    connection
        .query_row(&format!("PRAGMA {pragma}"), [], |row| row.get(0))
        .map_err(|error| ConfigError::Sqlite(format!("PRAGMA {pragma}: {error}")))
}

/// Refuse to create a new authority over the remains of an old one.
///
/// A missing main database with a surviving `-wal` is ambiguous: the WAL may
/// contain committed transactions. Never mint a fresh authority over it.
pub fn verify_directory(path: &Path) -> Result<(), ConfigError> {
    let wal = crate::storage::sidecar_path(path, "-wal");
    let shm = crate::storage::sidecar_path(path, "-shm");
    if !path.exists() && (wal.exists() || shm.exists()) {
        return Err(ConfigError::StrayWal(format!(
            "{} or {} exists but the database is missing; refusing to mint a new authority",
            wal.display(),
            shm.display()
        )));
    }
    Ok(())
}

/// Backwards-compatible wrapper: writer defaults, WAL may be (re)asserted.
pub fn apply_pragmas(
    connection: &Connection,
    config: &JournalConfig,
    allow_format_changes: bool,
) -> Result<RuntimeInfo, ConfigError> {
    apply_pragmas_with(
        connection,
        config,
        allow_format_changes,
        config.writer_busy_timeout_ms,
        true,
    )
}

/// Apply and *read back* every per-connection pragma.
///
/// `set_wal` is false for an existing authority: the mode must already be WAL
/// (it is persistent), so an unexpected value is a schema error rather than a
/// silent conversion. `allow_format_changes` is true only for a brand-new
/// database, before the first table exists.
pub fn apply_pragmas_with(
    connection: &Connection,
    config: &JournalConfig,
    allow_format_changes: bool,
    busy_timeout_ms: u64,
    set_wal: bool,
) -> Result<RuntimeInfo, ConfigError> {
    if allow_format_changes {
        connection
            .pragma_update(None, "page_size", 4096)
            .map_err(|e| ConfigError::Sqlite(e.to_string()))?;
        connection
            .pragma_update(None, "auto_vacuum", "INCREMENTAL")
            .map_err(|e| ConfigError::Sqlite(e.to_string()))?;
    }

    if set_wal {
        let mode = pragma_text(connection, "journal_mode=WAL")?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(ConfigError::JournalMode(mode));
        }
    } else {
        let mode = pragma_text(connection, "journal_mode")?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(ConfigError::JournalMode(mode));
        }
    }

    connection
        .pragma_update(None, "synchronous", "NORMAL")
        .map_err(|e| ConfigError::Sqlite(format!("synchronous: {e}")))?;
    connection
        .pragma_update(None, "wal_autocheckpoint", 0)
        .map_err(|e| ConfigError::Sqlite(format!("wal_autocheckpoint: {e}")))?;
    connection
        .pragma_update(
            None,
            "journal_size_limit",
            config.checkpoint.journal_size_limit_bytes as i64,
        )
        .map_err(|e| ConfigError::Sqlite(format!("journal_size_limit: {e}")))?;
    connection
        .pragma_update(None, "busy_timeout", busy_timeout_ms as i64)
        .map_err(|e| ConfigError::Sqlite(format!("busy_timeout: {e}")))?;
    connection
        .pragma_update(None, "foreign_keys", true)
        .map_err(|e| ConfigError::Sqlite(format!("foreign_keys: {e}")))?;
    connection
        .pragma_update(None, "cache_size", -config.cache_kib)
        .map_err(|e| ConfigError::Sqlite(format!("cache_size: {e}")))?;
    connection
        .pragma_update(None, "temp_store", "MEMORY")
        .map_err(|e| ConfigError::Sqlite(format!("temp_store: {e}")))?;
    connection
        .pragma_update(None, "mmap_size", config.mmap_size as i64)
        .map_err(|e| ConfigError::Sqlite(format!("mmap_size: {e}")))?;

    let synchronous = pragma_i64(connection, "synchronous")?;
    if synchronous != 1 {
        return Err(ConfigError::Synchronous(synchronous));
    }
    let journal_mode = pragma_text(connection, "journal_mode")?;
    if !journal_mode.eq_ignore_ascii_case("wal") {
        return Err(ConfigError::JournalMode(journal_mode));
    }
    let page_size = pragma_i64(connection, "page_size")?;
    if page_size != 4096 {
        return Err(ConfigError::TooSmallPageSize(page_size));
    }
    let auto_vacuum = pragma_i64(connection, "auto_vacuum")?;
    if auto_vacuum != 2 {
        return Err(ConfigError::NotIncrementalAutoVacuum(auto_vacuum));
    }
    let auto_checkpoint = pragma_i64(connection, "wal_autocheckpoint")?;
    expect_equal("wal_autocheckpoint", 0, auto_checkpoint)?;
    let foreign_keys = pragma_i64(connection, "foreign_keys")?;
    expect_equal("foreign_keys", 1, foreign_keys)?;
    let cache_size = pragma_i64(connection, "cache_size")?;
    expect_equal("cache_size", -config.cache_kib, cache_size)?;
    let temp_store = pragma_i64(connection, "temp_store")?;
    expect_equal("temp_store", 2, temp_store)?;
    let busy_timeout = pragma_i64(connection, "busy_timeout")?;
    expect_equal("busy_timeout", busy_timeout_ms as i64, busy_timeout)?;
    let mmap_size = pragma_i64_optional(connection, "mmap_size")?;
    expect_equal("mmap_size", config.mmap_size as i64, mmap_size)?;
    let journal_size_limit = pragma_i64(connection, "journal_size_limit")?;
    expect_equal(
        "journal_size_limit",
        config.checkpoint.journal_size_limit_bytes as i64,
        journal_size_limit,
    )?;

    Ok(RuntimeInfo {
        sqlite_version: rusqlite::version().to_string(),
        sqlite_version_number: rusqlite::version_number(),
        journal_mode,
        synchronous,
        page_size,
        auto_vacuum,
        journal_size_limit,
        auto_checkpoint,
        foreign_keys,
        cache_size,
        temp_store,
        busy_timeout,
        mmap_size,
    })
}

fn expect_equal(name: &'static str, expected: i64, found: i64) -> Result<(), ConfigError> {
    if expected == found {
        Ok(())
    } else {
        Err(ConfigError::Pragma {
            name,
            expected,
            found,
        })
    }
}
