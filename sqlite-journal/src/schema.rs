//! Minimal schema, authority metadata and durable clock state.
//!
//! The schema stores only what the admission contract needs:
//! * exact scoped identity arbitration (immutable),
//! * the immutable pending envelope plus its explicit state,
//! * exact typed stream identities, dense per-stream counters and a
//!   stream-local published watermark,
//! * one authority row and one durable clock row.
//!
//! There is no manifest, snapshot, segment, checkpoint table, checksum column
//! or physical locator. SQLite owns those concerns.

use std::fmt;

use rusqlite::{Connection, OptionalExtension, params};

use crate::config::{APPLICATION_ID, ConfigError, JournalConfig};
use crate::journal::{MAX_TICK_100NS, derive_authority_node, now_tick_100ns};

pub const SCHEMA_VERSION: i64 = 2;

pub const STATE_ADMITTED: i64 = 1;
pub const STATE_PERSISTED: i64 = 2;
pub const STATE_PUBLISHED: i64 = 3;
pub const STATE_QUARANTINED: i64 = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Meta {
    pub schema_version: i64,
    pub authority_id: [u8; 16],
    pub dataset_epoch: u64,
    pub next_admission_seq: i64,
    pub initialized_at_ms: i64,
    pub retained_envelope_bytes: u64,
    pub retained_envelope_records: i64,
    pub unsettled_charge_bytes: u64,
    pub unsettled_records: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClockState {
    pub last_tick_100ns: u64,
    pub last_clock_seq: u16,
    pub node_id: [u8; 6],
}

#[derive(Debug)]
pub enum SchemaError {
    Sqlite(String),
    Version { found: i64, supported: i64 },
    ApplicationId { found: i64, expected: i64 },
    MissingObject(String),
    AuthorityMismatch,
    DatasetMismatch,
    ShortBlob { field: &'static str, length: usize },
    Corrupt(String),
}

impl fmt::Display for SchemaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for SchemaError {}

impl From<rusqlite::Error> for SchemaError {
    fn from(value: rusqlite::Error) -> Self {
        SchemaError::Sqlite(value.to_string())
    }
}

impl From<ConfigError> for SchemaError {
    fn from(value: ConfigError) -> Self {
        SchemaError::Sqlite(format!("config: {value}"))
    }
}

const DDL: &str = r#"
CREATE TABLE journal_meta (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    schema_version INTEGER NOT NULL,
    authority_id BLOB NOT NULL CHECK (length(authority_id) = 16),
    dataset_epoch INTEGER NOT NULL,
    next_admission_seq INTEGER NOT NULL CHECK (next_admission_seq > 0),
    initialized_at_ms INTEGER NOT NULL,
    retained_envelope_bytes INTEGER NOT NULL DEFAULT 0 CHECK (retained_envelope_bytes >= 0),
    retained_envelope_records INTEGER NOT NULL DEFAULT 0 CHECK (retained_envelope_records >= 0),
    unsettled_charge_bytes INTEGER NOT NULL DEFAULT 0 CHECK (unsettled_charge_bytes >= 0),
    unsettled_records INTEGER NOT NULL DEFAULT 0 CHECK (unsettled_records >= 0)
) STRICT;

CREATE TABLE clock_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    last_tick_100ns INTEGER NOT NULL CHECK (last_tick_100ns > 0),
    last_clock_seq INTEGER NOT NULL
        CHECK (last_clock_seq >= 0 AND last_clock_seq <= 16383),
    node_id BLOB NOT NULL CHECK (length(node_id) = 6)
) STRICT;

CREATE TABLE identities (
    project_id TEXT NOT NULL,
    sender_id TEXT NOT NULL,
    kind INTEGER NOT NULL CHECK (kind IN (1, 2)),
    destination_id TEXT NOT NULL,
    client_message_id BLOB NOT NULL CHECK (length(client_message_id) = 16),
    admission_seq INTEGER NOT NULL CHECK (admission_seq > 0),
    server_message_id BLOB NOT NULL CHECK (length(server_message_id) = 16),
    canonical_timestamp_ms INTEGER NOT NULL,
    payload_fingerprint BLOB NOT NULL CHECK (length(payload_fingerprint) = 32),
    status INTEGER NOT NULL CHECK (status IN (1, 2, 3, 4)),
    PRIMARY KEY (project_id, sender_id, kind, destination_id, client_message_id)
) STRICT, WITHOUT ROWID;

CREATE UNIQUE INDEX identities_by_admission
    ON identities (admission_seq);
CREATE UNIQUE INDEX identities_server_uuid
    ON identities (server_message_id);

CREATE TABLE pending (
    admission_seq INTEGER PRIMARY KEY CHECK (admission_seq > 0),
    project_id TEXT NOT NULL,
    sender_id TEXT NOT NULL,
    kind INTEGER NOT NULL CHECK (kind IN (1, 2)),
    destination_id TEXT NOT NULL,
    party_a TEXT NOT NULL,
    party_b TEXT NOT NULL,
    stream_seq INTEGER NOT NULL CHECK (stream_seq > 0),
    client_message_id BLOB NOT NULL CHECK (length(client_message_id) = 16),
    server_message_id BLOB NOT NULL CHECK (length(server_message_id) = 16),
    canonical_timestamp_ms INTEGER NOT NULL,
    payload_fingerprint BLOB NOT NULL CHECK (length(payload_fingerprint) = 32),
    envelope BLOB,
    payload_bytes INTEGER NOT NULL CHECK (payload_bytes >= 0),
    resource_charge_bytes INTEGER NOT NULL CHECK (resource_charge_bytes >= 0),
    state INTEGER NOT NULL CHECK (state IN (1, 2, 3, 4)),
    admitted_at_ms INTEGER NOT NULL,
    settled_at_ms INTEGER
) STRICT;

CREATE UNIQUE INDEX pending_stream
    ON pending (project_id, kind, party_a, party_b, stream_seq);
CREATE INDEX pending_by_state
    ON pending (state, admission_seq);
CREATE INDEX pending_published_eligible
    ON pending (admission_seq)
    WHERE state = 3 AND envelope IS NOT NULL;

CREATE TABLE streams (
    project_id TEXT NOT NULL,
    kind INTEGER NOT NULL CHECK (kind IN (1, 2)),
    party_a TEXT NOT NULL,
    party_b TEXT NOT NULL,
    next_stream_seq INTEGER NOT NULL CHECK (next_stream_seq > 0),
    published_through_seq INTEGER NOT NULL DEFAULT 0
        CHECK (published_through_seq >= 0),
    PRIMARY KEY (project_id, kind, party_a, party_b)
) STRICT, WITHOUT ROWID;
"#;

const REQUIRED_TABLES: [&str; 5] = [
    "journal_meta",
    "clock_state",
    "identities",
    "pending",
    "streams",
];

const IDENTITY_COLUMNS: [&str; 10] = [
    "project_id",
    "sender_id",
    "kind",
    "destination_id",
    "client_message_id",
    "admission_seq",
    "server_message_id",
    "canonical_timestamp_ms",
    "payload_fingerprint",
    "status",
];
const IDENTITY_PK: [(&str, i64); 5] = [
    ("project_id", 1),
    ("sender_id", 2),
    ("kind", 3),
    ("destination_id", 4),
    ("client_message_id", 5),
];
const PENDING_COLUMNS: [&str; 18] = [
    "admission_seq",
    "project_id",
    "sender_id",
    "kind",
    "destination_id",
    "party_a",
    "party_b",
    "stream_seq",
    "client_message_id",
    "server_message_id",
    "canonical_timestamp_ms",
    "payload_fingerprint",
    "envelope",
    "payload_bytes",
    "resource_charge_bytes",
    "state",
    "admitted_at_ms",
    "settled_at_ms",
];
const META_COLUMNS: [&str; 10] = [
    "id",
    "schema_version",
    "authority_id",
    "dataset_epoch",
    "next_admission_seq",
    "initialized_at_ms",
    "retained_envelope_bytes",
    "retained_envelope_records",
    "unsettled_charge_bytes",
    "unsettled_records",
];
const CLOCK_COLUMNS: [&str; 4] = ["id", "last_tick_100ns", "last_clock_seq", "node_id"];
const STREAM_COLUMNS: [&str; 6] = [
    "project_id",
    "kind",
    "party_a",
    "party_b",
    "next_stream_seq",
    "published_through_seq",
];

#[derive(Debug)]
struct ColumnInfo {
    name: String,
    pk: i64,
}

fn table_columns(connection: &Connection, table: &str) -> Result<Vec<ColumnInfo>, SchemaError> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = statement.query_map([], |row| {
        Ok(ColumnInfo {
            name: row.get(1)?,
            pk: row.get(5)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn require_columns(
    connection: &Connection,
    table: &str,
    required: &[&str],
) -> Result<(), SchemaError> {
    let found = table_columns(connection, table)?;
    for name in required {
        if !found.iter().any(|column| column.name == *name) {
            return Err(SchemaError::MissingObject(format!("column {table}.{name}")));
        }
    }
    Ok(())
}

fn require_pk(
    connection: &Connection,
    table: &str,
    expected: &[(&str, i64)],
) -> Result<(), SchemaError> {
    let found = table_columns(connection, table)?;
    for (name, position) in expected {
        match found.iter().find(|column| column.name == *name) {
            Some(column) if column.pk == *position => {}
            _ => {
                return Err(SchemaError::MissingObject(format!(
                    "primary-key column {table}.{name} at position {position}"
                )));
            }
        }
    }
    Ok(())
}

#[derive(Debug)]
struct IndexInfo {
    unique: i64,
    partial: i64,
    columns: Vec<String>,
}

fn index_on_table(
    connection: &Connection,
    table: &str,
    index: &str,
) -> Result<Option<IndexInfo>, SchemaError> {
    let mut statement = connection.prepare(&format!("PRAGMA index_list({table})"))?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(4)?,
        ))
    })?;
    let mut found = None;
    for row in rows {
        let (name, unique, partial) = row?;
        if name == index {
            found = Some((unique, partial));
            break;
        }
    }
    drop(statement);
    let Some((unique, partial)) = found else {
        return Ok(None);
    };
    let mut columns_statement = connection.prepare(&format!("PRAGMA index_info({index})"))?;
    let columns = columns_statement
        .query_map([], |row| row.get::<_, String>(2))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(IndexInfo {
        unique,
        partial,
        columns,
    }))
}

fn require_index(
    connection: &Connection,
    table: &str,
    index: &str,
    unique: bool,
    partial: bool,
    columns: &[&str],
) -> Result<(), SchemaError> {
    let Some(info) = index_on_table(connection, table, index)? else {
        return Err(SchemaError::MissingObject(format!("index {index}")));
    };
    if info.unique != i64::from(unique) || info.partial != i64::from(partial) {
        return Err(SchemaError::MissingObject(format!(
            "index {index} uniqueness/partiality"
        )));
    }
    if info.columns
        != columns
            .iter()
            .map(|name| name.to_string())
            .collect::<Vec<_>>()
    {
        return Err(SchemaError::MissingObject(format!(
            "index {index} columns are {:?}, expected {columns:?}",
            info.columns
        )));
    }
    Ok(())
}

/// Validate the objects the admission and maintenance statements depend on.
/// Missing, replaced, non-unique, or wrongly-ordered indexes/columns fail
/// before any admission rather than surfacing as a late SQL error.
pub fn validate_objects(connection: &Connection) -> Result<(), SchemaError> {
    for name in REQUIRED_TABLES {
        let found: i64 = connection.query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name = ?1",
            params![name],
            |row| row.get(0),
        )?;
        if found != 1 {
            return Err(SchemaError::MissingObject(name.to_string()));
        }
    }
    require_columns(connection, "journal_meta", &META_COLUMNS)?;
    require_columns(connection, "clock_state", &CLOCK_COLUMNS)?;
    require_columns(connection, "identities", &IDENTITY_COLUMNS)?;
    require_columns(connection, "pending", &PENDING_COLUMNS)?;
    require_columns(connection, "streams", &STREAM_COLUMNS)?;
    require_pk(connection, "identities", &IDENTITY_PK)?;
    require_pk(connection, "pending", &[("admission_seq", 1)])?;

    require_index(
        connection,
        "identities",
        "identities_by_admission",
        true,
        false,
        &["admission_seq"],
    )?;
    require_index(
        connection,
        "identities",
        "identities_server_uuid",
        true,
        false,
        &["server_message_id"],
    )?;
    require_index(
        connection,
        "pending",
        "pending_stream",
        true,
        false,
        &["project_id", "kind", "party_a", "party_b", "stream_seq"],
    )?;
    require_index(
        connection,
        "pending",
        "pending_by_state",
        false,
        false,
        &["state", "admission_seq"],
    )?;
    require_index(
        connection,
        "pending",
        "pending_published_eligible",
        false,
        true,
        &["admission_seq"],
    )?;
    Ok(())
}

pub fn initialize(
    connection: &mut Connection,
    config: &JournalConfig,
) -> Result<Meta, SchemaError> {
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version != 0 {
        return Err(SchemaError::Version {
            found: version,
            supported: SCHEMA_VERSION,
        });
    }
    let transaction = connection.transaction()?;
    transaction.execute_batch(DDL)?;
    let now = now_ms();
    transaction.execute(
        "INSERT INTO journal_meta
            (id, schema_version, authority_id, dataset_epoch,
             next_admission_seq, initialized_at_ms)
         VALUES (1, ?1, ?2, ?3, 1, ?4)",
        params![
            SCHEMA_VERSION,
            &config.authority_id[..],
            config.dataset_epoch as i64,
            now
        ],
    )?;
    let node = derive_authority_node(&config.authority_id);
    let tick = now_tick_100ns().min(MAX_TICK_100NS);
    transaction.execute(
        "INSERT INTO clock_state (id, last_tick_100ns, last_clock_seq, node_id)
         VALUES (1, ?1, 0, ?2)",
        params![tick as i64, &node[..]],
    )?;
    transaction.pragma_update(None, "application_id", APPLICATION_ID)?;
    transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    transaction.commit()?;
    read_meta(connection)
}

/// Validate an existing database before any admission. Never creates objects.
pub fn open_validate(
    connection: &Connection,
    config: &JournalConfig,
) -> Result<(Meta, ClockState), SchemaError> {
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version != SCHEMA_VERSION {
        return Err(SchemaError::Version {
            found: version,
            supported: SCHEMA_VERSION,
        });
    }
    let application_id: i64 =
        connection.query_row("PRAGMA application_id", [], |row| row.get(0))?;
    if application_id != APPLICATION_ID {
        return Err(SchemaError::ApplicationId {
            found: application_id,
            expected: APPLICATION_ID,
        });
    }
    validate_objects(connection)?;
    let meta = read_meta(connection)?;
    if meta.schema_version != SCHEMA_VERSION {
        return Err(SchemaError::Version {
            found: meta.schema_version,
            supported: SCHEMA_VERSION,
        });
    }
    if meta.authority_id != config.authority_id {
        return Err(SchemaError::AuthorityMismatch);
    }
    if meta.dataset_epoch != config.dataset_epoch {
        return Err(SchemaError::DatasetMismatch);
    }
    let clock = read_clock(connection)?;
    if clock.node_id != derive_authority_node(&config.authority_id) {
        return Err(SchemaError::AuthorityMismatch);
    }
    Ok((meta, clock))
}

type MetaTuple = (i64, Vec<u8>, i64, i64, i64, i64, i64, i64, i64);

pub fn read_meta(connection: &Connection) -> Result<Meta, SchemaError> {
    let row: Option<MetaTuple> = connection
        .query_row(
            "SELECT schema_version, authority_id, dataset_epoch,
                    next_admission_seq, initialized_at_ms,
                    retained_envelope_bytes, retained_envelope_records,
                    unsettled_charge_bytes, unsettled_records
             FROM journal_meta WHERE id = 1",
            [],
            |row| {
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
                ))
            },
        )
        .optional()?;
    let Some((
        schema_version,
        authority,
        epoch,
        next_seq,
        initialized,
        retained_envelope_bytes,
        retained_envelope_records,
        unsettled_charge_bytes,
        unsettled_records,
    )) = row
    else {
        return Err(SchemaError::Corrupt("journal_meta row is missing".into()));
    };
    if authority.len() != 16 {
        return Err(SchemaError::ShortBlob {
            field: "authority_id",
            length: authority.len(),
        });
    }
    let mut authority_id = [0u8; 16];
    authority_id.copy_from_slice(&authority);
    if next_seq <= 0 {
        return Err(SchemaError::Corrupt(
            "next_admission_seq is not positive".into(),
        ));
    }
    if retained_envelope_bytes < 0
        || retained_envelope_records < 0
        || unsettled_charge_bytes < 0
        || unsettled_records < 0
    {
        return Err(SchemaError::Corrupt(
            "resource counters must not be negative".into(),
        ));
    }
    Ok(Meta {
        schema_version,
        authority_id,
        dataset_epoch: epoch as u64,
        next_admission_seq: next_seq,
        initialized_at_ms: initialized,
        retained_envelope_bytes: retained_envelope_bytes as u64,
        retained_envelope_records,
        unsettled_charge_bytes: unsettled_charge_bytes as u64,
        unsettled_records,
    })
}

pub fn read_clock(connection: &Connection) -> Result<ClockState, SchemaError> {
    let row: Option<(i64, i64, Vec<u8>)> = connection
        .query_row(
            "SELECT last_tick_100ns, last_clock_seq, node_id
             FROM clock_state WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((tick, seq, node)) = row else {
        return Err(SchemaError::Corrupt("clock_state row is missing".into()));
    };
    if tick <= 0
        || tick as u64 > MAX_TICK_100NS
        || (tick as u64) < crate::journal::GREGORIAN_OFFSET_100NS
    {
        return Err(SchemaError::Corrupt(format!(
            "clock tick out of Gregorian 100ns range: {tick}"
        )));
    }
    if !(0..=16383).contains(&seq) {
        return Err(SchemaError::Corrupt(format!(
            "clock sequence out of range: {seq}"
        )));
    }
    if node.len() != 6 {
        return Err(SchemaError::ShortBlob {
            field: "node_id",
            length: node.len(),
        });
    }
    let mut node_id = [0u8; 6];
    node_id.copy_from_slice(&node);
    Ok(ClockState {
        last_tick_100ns: tick as u64,
        last_clock_seq: seq as u16,
        node_id,
    })
}

pub fn tick_to_ms(tick_100ns: u64) -> Result<i64, SchemaError> {
    if !(crate::journal::GREGORIAN_OFFSET_100NS..=MAX_TICK_100NS).contains(&tick_100ns) {
        return Err(SchemaError::Corrupt(
            "tick outside the supported range".into(),
        ));
    }
    i64::try_from((tick_100ns - crate::journal::GREGORIAN_OFFSET_100NS) / 10_000)
        .map_err(|_| SchemaError::Corrupt("timestamp overflow".into()))
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}
