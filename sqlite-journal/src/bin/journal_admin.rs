//! Explicit administrative backup, restore and verification for the isolated
//! SQLite journal.
//!
//! This binary is deliberately separate from the runtime admission path. It
//! never opens a journal for admission, never creates a missing source, and
//! never initializes a replacement implicitly. A backup or restore is written
//! to a sibling temporary file, verified as a quiescent SQLite database, and
//! only then published under a new output path with a no-replace rename.
//!
//! Copying is done with SQLite's online backup API. A live journal's `-wal` is
//! therefore part of the source read; this tool never copies only the main
//! database file. Verification refuses a database that still has `-wal`,
//! `-shm` or `-journal` sidecars because such a file is not a proven,
//! quiescent snapshot.

use std::env;
use std::ffi::CString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use rusqlite::backup::Backup;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};

use sqlite_journal::config::{APPLICATION_ID, JournalConfig};
use sqlite_journal::journal::{
    ADMISSION_RECORD_FIXED_BYTES, Journal, KIND_DIRECT, KIND_ROOM, MAX_CONTENT_BYTES,
    canonical_parties, is_valid_id, timeuuid_ms, timeuuid_tick,
};
use sqlite_journal::schema::{
    self, ClockState, Meta, STATE_ADMITTED, STATE_PERSISTED, STATE_PUBLISHED, STATE_QUARANTINED,
};

const PAGE_BYTES: i64 = 4_096;
const LOCAL_MAX_STORAGE_BYTES: u64 = 1024 * 1024 * 1024;
const LOCAL_MAX_IDENTITIES: u64 = 1_000_000;

fn main() -> ExitCode {
    match run(env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(AdminError::Usage(message)) => {
            eprintln!("status=error");
            eprintln!("command=usage");
            eprintln!("error={message}");
            eprintln!();
            eprint!("{}", usage_text());
            ExitCode::from(2)
        }
        Err(error) => {
            eprintln!("status=error");
            eprintln!("error={error}");
            ExitCode::from(1)
        }
    }
}

#[derive(Debug)]
enum AdminError {
    Usage(String),
    Refuse(String),
    Io(String),
    Sqlite(String),
    Verify(String),
}

impl fmt::Display for AdminError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message) => write!(f, "{message}"),
            Self::Refuse(message) => write!(f, "refused: {message}"),
            Self::Io(message) => write!(f, "io: {message}"),
            Self::Sqlite(message) => write!(f, "sqlite: {message}"),
            Self::Verify(message) => write!(f, "verification: {message}"),
        }
    }
}

impl std::error::Error for AdminError {}

impl From<io::Error> for AdminError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

impl From<rusqlite::Error> for AdminError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error.to_string())
    }
}

type AdminResult<T> = Result<T, AdminError>;

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Backup,
    Verify,
    Restore,
    Initialize,
}

impl Command {
    fn name(self) -> &'static str {
        match self {
            Self::Backup => "backup",
            Self::Verify => "verify",
            Self::Restore => "restore",
            Self::Initialize => "initialize",
        }
    }
}

#[derive(Debug)]
struct Args {
    command: Command,
    journal: Option<PathBuf>,
    backup: Option<PathBuf>,
    output: Option<PathBuf>,
    authority_id: Option<[u8; 16]>,
    dataset_epoch: Option<u64>,
}

impl Args {
    fn parse(raw: Vec<String>) -> AdminResult<Option<Self>> {
        let mut iter = raw.into_iter();
        let Some(first) = iter.next() else {
            return Ok(None);
        };
        if matches!(first.as_str(), "-h" | "--help" | "help") {
            return Ok(None);
        }
        let command = match first.as_str() {
            "backup" => Command::Backup,
            "verify" => Command::Verify,
            "restore" => Command::Restore,
            "initialize" => Command::Initialize,
            other => {
                return Err(AdminError::Usage(format!(
                    "unknown command {other}; expected backup, verify, restore or initialize"
                )));
            }
        };
        let mut args = Self {
            command,
            journal: None,
            backup: None,
            output: None,
            authority_id: None,
            dataset_epoch: None,
        };
        while let Some(flag) = iter.next() {
            match flag.as_str() {
                "-h" | "--help" => return Ok(None),
                "--journal" => {
                    let value = next_value(&mut iter, &flag)?;
                    set_once(&mut args.journal, PathBuf::from(value), &flag)?;
                }
                "--backup" => {
                    let value = next_value(&mut iter, &flag)?;
                    set_once(&mut args.backup, PathBuf::from(value), &flag)?;
                }
                "--output" => {
                    let value = next_value(&mut iter, &flag)?;
                    set_once(&mut args.output, PathBuf::from(value), &flag)?;
                }
                "--authority-id" => {
                    let value = next_value(&mut iter, &flag)?;
                    set_once(&mut args.authority_id, parse_authority_id(&value)?, &flag)?;
                }
                "--dataset-epoch" => {
                    let value = next_value(&mut iter, &flag)?;
                    let parsed = value.parse::<u64>().map_err(|_| {
                        AdminError::Usage(format!(
                            "--dataset-epoch expects an unsigned decimal integer, got {value}"
                        ))
                    })?;
                    if parsed > i64::MAX as u64 {
                        return Err(AdminError::Usage(
                            "--dataset-epoch must fit in a signed 64-bit SQLite integer".into(),
                        ));
                    }
                    set_once(&mut args.dataset_epoch, parsed, &flag)?;
                }
                other => {
                    return Err(AdminError::Usage(format!("unknown option {other}")));
                }
            }
        }
        args.validate()?;
        Ok(Some(args))
    }

    fn validate(&self) -> AdminResult<()> {
        match self.command {
            Command::Backup => {
                require(&self.journal, "--journal")?;
                require(&self.output, "--output")?;
                forbid(&self.backup, "--backup")?;
            }
            Command::Verify => {
                require(&self.journal, "--journal")?;
                forbid(&self.backup, "--backup")?;
                forbid(&self.output, "--output")?;
            }
            Command::Restore => {
                require(&self.backup, "--backup")?;
                require(&self.output, "--output")?;
                forbid(&self.journal, "--journal")?;
            }
            Command::Initialize => {
                require(&self.journal, "--journal")?;
                forbid(&self.backup, "--backup")?;
                forbid(&self.output, "--output")?;
            }
        }
        require(&self.authority_id, "--authority-id")?;
        require(&self.dataset_epoch, "--dataset-epoch")?;
        Ok(())
    }
}

fn next_value(iter: &mut impl Iterator<Item = String>, flag: &str) -> AdminResult<String> {
    let value = iter
        .next()
        .ok_or_else(|| AdminError::Usage(format!("{flag} requires a value")))?;
    if matches!(
        value.as_str(),
        "--journal"
            | "--backup"
            | "--output"
            | "--authority-id"
            | "--dataset-epoch"
            | "-h"
            | "--help"
    ) {
        return Err(AdminError::Usage(format!("{flag} requires a value")));
    }
    Ok(value)
}

fn set_once<T>(slot: &mut Option<T>, value: T, flag: &str) -> AdminResult<()> {
    if slot.is_some() {
        return Err(AdminError::Usage(format!(
            "{flag} specified more than once"
        )));
    }
    *slot = Some(value);
    Ok(())
}

fn require<T>(slot: &Option<T>, flag: &str) -> AdminResult<()> {
    if slot.is_none() {
        return Err(AdminError::Usage(format!(
            "{flag} is required for this command"
        )));
    }
    Ok(())
}

fn forbid<T>(slot: &Option<T>, flag: &str) -> AdminResult<()> {
    if slot.is_some() {
        return Err(AdminError::Usage(format!(
            "{flag} is not valid for this command"
        )));
    }
    Ok(())
}

fn parse_authority_id(value: &str) -> AdminResult<[u8; 16]> {
    if value.len() != 32 || !value.is_ascii() {
        return Err(AdminError::Usage(
            "--authority-id must be exactly 32 ASCII hexadecimal characters (16 bytes)".into(),
        ));
    }
    let mut bytes = [0u8; 16];
    for (index, chunk) in value.as_bytes().chunks_exact(2).enumerate() {
        let high = hex_nibble(chunk[0]).ok_or_else(|| {
            AdminError::Usage("--authority-id contains a non-hexadecimal character".into())
        })?;
        let low = hex_nibble(chunk[1]).ok_or_else(|| {
            AdminError::Usage("--authority-id contains a non-hexadecimal character".into())
        })?;
        bytes[index] = (high << 4) | low;
    }
    Ok(bytes)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn hex_authority(authority: &[u8; 16]) -> String {
    let mut text = String::with_capacity(32);
    for &byte in authority {
        push_hex_lower(&mut text, byte);
    }
    text
}

fn push_hex_lower(out: &mut String, byte: u8) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push(HEX[(byte >> 4) as usize] as char);
    out.push(HEX[(byte & 0x0f) as usize] as char);
}

fn push_hex_upper(out: &mut String, byte: u8) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    out.push(HEX[(byte >> 4) as usize] as char);
    out.push(HEX[(byte & 0x0f) as usize] as char);
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

fn run(raw: Vec<String>) -> AdminResult<()> {
    let Some(args) = Args::parse(raw)? else {
        print!("{}", usage_text());
        return Ok(());
    };
    match args.command {
        Command::Backup => cmd_backup(args),
        Command::Verify => cmd_verify(args),
        Command::Restore => cmd_restore(args),
        Command::Initialize => cmd_initialize(args),
    }
}

fn cmd_backup(args: Args) -> AdminResult<()> {
    let journal = args
        .journal
        .ok_or_else(|| AdminError::Usage("--journal is required".into()))?;
    let output = args
        .output
        .ok_or_else(|| AdminError::Usage("--output is required".into()))?;
    let authority_id = args.authority_id.expect("validated by Args::validate");
    let dataset_epoch = args.dataset_epoch.expect("validated by Args::validate");

    ensure_regular_file(&journal, "source journal")?;
    ensure_new_output(&output)?;

    let mut temp = TempOutput::new(&output)?;
    copy_database(&journal, temp.path(), SourceMode::Journal)?;
    let verification = verify_database(temp.path(), authority_id, dataset_epoch)?;
    let digest = file_sha256(temp.path())?;
    temp.commit()?;

    let header = [
        ("command", Command::Backup.name().to_string()),
        ("backup_api", "sqlite_online_backup".to_string()),
        ("source", journal.display().to_string()),
        ("output", output.display().to_string()),
        ("sha256", digest),
        ("rpo_gap", "unknown".to_string()),
    ];
    emit(&report_lines(&header, &verification, "integrity_check=ok"))
}

fn cmd_verify(args: Args) -> AdminResult<()> {
    let journal = args
        .journal
        .ok_or_else(|| AdminError::Usage("--journal is required".into()))?;
    let authority_id = args.authority_id.expect("validated by Args::validate");
    let dataset_epoch = args.dataset_epoch.expect("validated by Args::validate");

    let verification = verify_database(&journal, authority_id, dataset_epoch)?;
    let digest = file_sha256(&journal)?;
    let header = [
        ("command", Command::Verify.name().to_string()),
        ("journal", journal.display().to_string()),
        ("sha256", digest),
    ];
    emit(&report_lines(&header, &verification, "integrity_check=ok"))
}

fn cmd_restore(args: Args) -> AdminResult<()> {
    let backup = args
        .backup
        .ok_or_else(|| AdminError::Usage("--backup is required".into()))?;
    let output = args
        .output
        .ok_or_else(|| AdminError::Usage("--output is required".into()))?;
    let authority_id = args.authority_id.expect("validated by Args::validate");
    let dataset_epoch = args.dataset_epoch.expect("validated by Args::validate");

    ensure_regular_file(&backup, "backup source")?;
    ensure_no_sidecars(&backup, "backup source")?;
    ensure_new_output(&output)?;

    let source_before = file_snapshot(&backup)?;
    let source_verification = verify_database(&backup, authority_id, dataset_epoch)?;
    let mut temp = TempOutput::new(&output)?;
    copy_database(&backup, temp.path(), SourceMode::Artifact)?;
    ensure_no_sidecars(&backup, "backup source")?;
    if source_before != file_snapshot(&backup)? {
        return Err(AdminError::Verify(
            "backup source changed during restore".into(),
        ));
    }
    let source_digest = file_sha256(&backup)?;
    let restored_verification = verify_database(temp.path(), authority_id, dataset_epoch)?;
    if source_verification != restored_verification {
        return Err(AdminError::Verify(
            "restored database did not reproduce the verified logical rows, metadata and counters"
                .into(),
        ));
    }
    let restored_digest = file_sha256(temp.path())?;
    temp.commit()?;

    let header = [
        ("command", Command::Restore.name().to_string()),
        ("backup_api", "sqlite_online_backup".to_string()),
        ("backup", backup.display().to_string()),
        ("output", output.display().to_string()),
        ("source_sha256", source_digest),
        ("sha256", restored_digest),
        ("fence", "not_performed".to_string()),
        ("rpo_gap", "unknown".to_string()),
    ];
    emit(&report_lines(
        &header,
        &restored_verification,
        "integrity_check=ok",
    ))
}

fn cmd_initialize(args: Args) -> AdminResult<()> {
    let journal_path = args
        .journal
        .ok_or_else(|| AdminError::Usage("--journal is required".into()))?;
    let authority_id = args.authority_id.expect("validated by Args::validate");
    let dataset_epoch = args.dataset_epoch.expect("validated by Args::validate");

    ensure_new_output(&journal_path)?;

    let mut config = JournalConfig::new(journal_path.clone(), authority_id, dataset_epoch);
    // These limits are for the explicit local administrative creation only.
    // They are not persisted; the runtime opener supplies its own finite bounds.
    config.max_storage_bytes = LOCAL_MAX_STORAGE_BYTES;
    config.max_identities = LOCAL_MAX_IDENTITIES;
    config.max_retained_envelope_bytes = 64 * 1024 * 1024;
    config.max_unsettled_charge_bytes = 64 * 1024 * 1024;
    // Administrative creation only: no background checkpoint worker.
    config.start_checkpoint = false;
    config
        .validate_bounded()
        .map_err(|error| AdminError::Refuse(format!("invalid initialize config: {error}")))?;

    let created = Journal::initialize(config.clone()).map_err(|error| {
        AdminError::Refuse(format!("initialize {}: {error}", journal_path.display()))
    })?;
    created
        .close()
        .map_err(|error| AdminError::Io(format!("close initialized journal: {error}")))?;

    // Reopen through the normal existing-only path. This proves that the
    // created file is a valid authority and that it is still empty. It never
    // creates a replacement for a missing file.
    let journal = Journal::open_existing(config).map_err(|error| {
        AdminError::Verify(format!(
            "reopen initialized {} through open_existing: {error}",
            journal_path.display()
        ))
    })?;
    let quick = journal
        .quick_check()
        .map_err(|error| AdminError::Verify(format!("quick_check: {error}")))?;
    if quick != "ok" {
        return Err(AdminError::Verify(format!(
            "quick_check on initialized journal returned {quick}"
        )));
    }
    let diagnostic = journal
        .diagnostic()
        .map_err(|error| AdminError::Verify(format!("diagnostic: {error}")))?;
    let meta = (*journal.meta()).clone();
    if !initialized_is_empty(&meta, &diagnostic) {
        return Err(AdminError::Verify(
            "initialized journal is not empty or reports inconsistent counters".into(),
        ));
    }
    let verification = Verification {
        schema_version: meta.schema_version,
        application_id: APPLICATION_ID,
        authority_id: meta.authority_id,
        dataset_epoch: meta.dataset_epoch,
        next_admission_seq: diagnostic.meta_next_admission_seq,
        logical_sha256: None,
        identities: diagnostic.identity_rows,
        pending: diagnostic.pending_rows,
        incomplete: diagnostic.incomplete_rows,
        quarantined: diagnostic.quarantined_rows,
        streams: diagnostic.stream_rows,
        published: diagnostic.published_rows,
        retained_envelope_bytes: diagnostic.meta_retained_envelope_bytes,
        retained_envelope_records: diagnostic.meta_retained_envelope_records,
        unsettled_charge_bytes: diagnostic.meta_unsettled_charge_bytes,
        unsettled_records: diagnostic.meta_unsettled_records,
    };
    journal
        .close()
        .map_err(|error| AdminError::Io(format!("close verified journal: {error}")))?;

    let header = [
        ("command", Command::Initialize.name().to_string()),
        ("journal", journal_path.display().to_string()),
        ("initialized", "explicit".to_string()),
    ];
    emit(&report_lines(&header, &verification, "quick_check=ok"))
}

fn initialized_is_empty(
    meta: &Meta,
    diagnostic: &sqlite_journal::journal::IntegrityReport,
) -> bool {
    meta.next_admission_seq == 1
        && diagnostic.meta_next_admission_seq == 1
        && diagnostic.identity_rows == 0
        && diagnostic.pending_rows == 0
        && diagnostic.incomplete_rows == 0
        && diagnostic.quarantined_rows == 0
        && diagnostic.published_rows == 0
        && diagnostic.published_beyond_watermark == 0
        && diagnostic.stream_rows == 0
        && diagnostic.stream_counter_mismatches == 0
        && diagnostic.meta_retained_envelope_bytes == 0
        && diagnostic.meta_retained_envelope_records == 0
        && diagnostic.meta_unsettled_charge_bytes == 0
        && diagnostic.meta_unsettled_records == 0
        && diagnostic.retained_envelope_bytes == 0
        && diagnostic.retained_envelope_records == 0
        && diagnostic.unsettled_charge_bytes == 0
        && diagnostic.unsettled_records == 0
}

// ---------------------------------------------------------------------------
// Verification
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct Verification {
    schema_version: i64,
    application_id: i64,
    authority_id: [u8; 16],
    dataset_epoch: u64,
    next_admission_seq: i64,
    /// SHA-256 over the ordered, length-framed logical rows verified in this
    /// snapshot. This is independent of physical file/header metadata.
    logical_sha256: Option<String>,
    identities: i64,
    pending: i64,
    incomplete: i64,
    quarantined: i64,
    streams: i64,
    published: i64,
    retained_envelope_bytes: u64,
    retained_envelope_records: i64,
    unsettled_charge_bytes: u64,
    unsettled_records: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DeepCounts {
    identities: i64,
    pending: i64,
    streams: i64,
    published: i64,
    incomplete: i64,
    quarantined: i64,
}

fn verify_database(
    path: &Path,
    authority_id: [u8; 16],
    dataset_epoch: u64,
) -> AdminResult<Verification> {
    ensure_regular_file(path, "verification target")?;
    ensure_no_sidecars(path, "verification target")?;
    let before = file_snapshot(path)?;
    let header = read_header(path)?;
    if &header[0..16] != b"SQLite format 3\0" {
        return Err(AdminError::Verify(format!(
            "{} is not a SQLite database",
            path.display()
        )));
    }
    if header[18] != 2 || header[19] != 2 {
        return Err(AdminError::Verify(format!(
            "{} is not a WAL-format journal (header versions {}, {})",
            path.display(),
            header[18],
            header[19]
        )));
    }

    let verification = {
        let uri = immutable_uri(path);
        let connection = Connection::open_with_flags(
            &uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|error| {
            AdminError::Sqlite(format!("open {} for verification: {error}", path.display()))
        })?;

        let config = JournalConfig::new(path.to_path_buf(), authority_id, dataset_epoch);
        let (meta, clock) = schema::open_validate(&connection, &config).map_err(|error| {
            AdminError::Verify(format!(
                "application/schema/authority/dataset validation failed: {error}"
            ))
        })?;

        let page_size: i64 = connection.query_row("PRAGMA page_size", [], |row| row.get(0))?;
        if page_size != PAGE_BYTES {
            return Err(AdminError::Verify(format!(
                "page_size is {page_size}, expected {PAGE_BYTES}"
            )));
        }
        let auto_vacuum: i64 = connection.query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?;
        if auto_vacuum != 2 {
            return Err(AdminError::Verify(format!(
                "auto_vacuum is {auto_vacuum}, expected 2 (incremental)"
            )));
        }

        let integrity = integrity_check(&connection)?;
        if integrity.len() != 1 || integrity[0] != "ok" {
            return Err(AdminError::Verify(format!(
                "PRAGMA integrity_check returned: {}",
                integrity.join("; ")
            )));
        }

        let deep = deep_checks(&connection, &clock, &meta)?;
        let logical_sha256 = logical_digest(&connection)?;
        Verification {
            schema_version: meta.schema_version,
            application_id: APPLICATION_ID,
            authority_id: meta.authority_id,
            dataset_epoch: meta.dataset_epoch,
            next_admission_seq: meta.next_admission_seq,
            logical_sha256: Some(logical_sha256),
            identities: deep.identities,
            pending: deep.pending,
            incomplete: deep.incomplete,
            quarantined: deep.quarantined,
            streams: deep.streams,
            published: deep.published,
            retained_envelope_bytes: meta.retained_envelope_bytes,
            retained_envelope_records: meta.retained_envelope_records,
            unsettled_charge_bytes: meta.unsettled_charge_bytes,
            unsettled_records: meta.unsettled_records,
        }
    };

    ensure_no_sidecars(path, "verification target")?;
    let after = file_snapshot(path)?;
    if before != after {
        return Err(AdminError::Verify(format!(
            "{} changed during verification",
            path.display()
        )));
    }
    Ok(verification)
}

fn deep_checks(
    connection: &Connection,
    clock: &ClockState,
    meta: &Meta,
) -> AdminResult<DeepCounts> {
    let expected = meta.next_admission_seq - 1;
    let expected_min = if expected == 0 { 0 } else { 1 };

    let meta_rows = count_sql(connection, "SELECT COUNT(*) FROM journal_meta")?;
    let clock_rows = count_sql(connection, "SELECT COUNT(*) FROM clock_state")?;
    if meta_rows != 1 || clock_rows != 1 {
        return Err(AdminError::Verify(format!(
            "authority tables must each have exactly one row, found journal_meta={meta_rows}, \
             clock_state={clock_rows}"
        )));
    }

    let identity_nulls = count_sql(
        connection,
        "SELECT COUNT(*) FROM identities
         WHERE project_id IS NULL OR sender_id IS NULL OR kind IS NULL
            OR destination_id IS NULL OR client_message_id IS NULL
            OR admission_seq IS NULL OR server_message_id IS NULL
            OR canonical_timestamp_ms IS NULL OR payload_fingerprint IS NULL
            OR status IS NULL",
    )?;
    let stream_nulls = count_sql(
        connection,
        "SELECT COUNT(*) FROM streams
         WHERE project_id IS NULL OR kind IS NULL OR party_a IS NULL
            OR party_b IS NULL OR next_stream_seq IS NULL
            OR published_through_seq IS NULL",
    )?;
    if identity_nulls != 0 || stream_nulls != 0 {
        return Err(AdminError::Verify(format!(
            "NOT NULL violations found: identities={identity_nulls}, streams={stream_nulls}"
        )));
    }

    let (identity_count, identity_min, identity_max) = density(connection, "identities")?;
    if identity_count != expected || identity_min != expected_min || identity_max != expected {
        return Err(AdminError::Verify(format!(
            "identity prefix is not dense: count={identity_count}, min={identity_min}, \
             max={identity_max}, expected={expected}"
        )));
    }

    let identity_binding_mismatches = count_sql(
        connection,
        "SELECT COUNT(*)
         FROM identities i
         LEFT JOIN pending p ON p.admission_seq = i.admission_seq
         WHERE p.admission_seq IS NULL
            OR p.project_id <> i.project_id
            OR p.sender_id <> i.sender_id
            OR p.kind <> i.kind
            OR p.destination_id <> i.destination_id
            OR p.client_message_id <> i.client_message_id
            OR p.server_message_id <> i.server_message_id
            OR p.canonical_timestamp_ms <> i.canonical_timestamp_ms
            OR p.payload_fingerprint <> i.payload_fingerprint
            OR p.state <> i.status",
    )?;
    if identity_binding_mismatches != 0 {
        return Err(AdminError::Verify(format!(
            "{identity_binding_mismatches} identity/pending bindings disagree"
        )));
    }

    let pending_without_identity = count_sql(
        connection,
        "SELECT COUNT(*)
         FROM pending p
         LEFT JOIN identities i ON i.admission_seq = p.admission_seq
         WHERE i.admission_seq IS NULL",
    )?;
    if pending_without_identity != 0 {
        return Err(AdminError::Verify(format!(
            "{pending_without_identity} pending rows have no identity"
        )));
    }

    let bad_envelope_length = count_sql(
        connection,
        "SELECT COUNT(*) FROM pending
         WHERE envelope IS NOT NULL AND payload_bytes <> length(envelope)",
    )?;
    if bad_envelope_length != 0 {
        return Err(AdminError::Verify(format!(
            "{bad_envelope_length} retained envelopes have a payload_bytes/length mismatch"
        )));
    }

    let missing_envelope = count_sql(
        connection,
        &format!(
            "SELECT COUNT(*) FROM pending
             WHERE state IN ({STATE_ADMITTED}, {STATE_PERSISTED}, {STATE_QUARANTINED})
               AND envelope IS NULL"
        ),
    )?;
    if missing_envelope != 0 {
        return Err(AdminError::Verify(format!(
            "{missing_envelope} admitted/persisted/quarantined rows lost their envelope"
        )));
    }

    let bad_payload_size = count_sql(
        connection,
        &format!(
            "SELECT COUNT(*) FROM pending
             WHERE envelope IS NOT NULL
               AND (payload_bytes <= 0 OR payload_bytes > {MAX_CONTENT_BYTES})"
        ),
    )?;
    if bad_payload_size != 0 {
        return Err(AdminError::Verify(format!(
            "{bad_payload_size} retained envelopes have an invalid payload size"
        )));
    }

    let bad_reclaimed = count_sql(
        connection,
        &format!(
            "SELECT COUNT(*) FROM pending
             WHERE envelope IS NULL
               AND (state <> {STATE_PUBLISHED}
                    OR payload_bytes <> 0
                    OR resource_charge_bytes <= 0)"
        ),
    )?;
    if bad_reclaimed != 0 {
        return Err(AdminError::Verify(format!(
            "{bad_reclaimed} envelope-less rows are not reclaimed published rows"
        )));
    }

    let bad_charge = count_sql(
        connection,
        &format!(
            "SELECT COUNT(*) FROM pending
             WHERE envelope IS NOT NULL
               AND resource_charge_bytes <>
                   {ADMISSION_RECORD_FIXED_BYTES} +
                   ((payload_bytes + {PAGE_BYTES} - 1) / {PAGE_BYTES}) * {PAGE_BYTES}"
        ),
    )?;
    if bad_charge != 0 {
        return Err(AdminError::Verify(format!(
            "{bad_charge} retained envelopes have an inconsistent resource charge"
        )));
    }

    let bad_settled = count_sql(
        connection,
        &format!(
            "SELECT COUNT(*) FROM pending
             WHERE (state = {STATE_ADMITTED} AND settled_at_ms IS NOT NULL)
                OR (state IN ({STATE_PERSISTED}, {STATE_PUBLISHED}, {STATE_QUARANTINED})
                    AND settled_at_ms IS NULL)"
        ),
    )?;
    if bad_settled != 0 {
        return Err(AdminError::Verify(format!(
            "{bad_settled} pending rows have an inconsistent settled_at_ms"
        )));
    }

    let bad_streams = count_sql(
        connection,
        "SELECT COUNT(*)
         FROM streams s
         LEFT JOIN (
             SELECT project_id, kind, party_a, party_b,
                    COUNT(*) AS rows_n,
                    MIN(stream_seq) AS lo,
                    MAX(stream_seq) AS hi
             FROM pending
             GROUP BY project_id, kind, party_a, party_b
         ) p
           ON p.project_id = s.project_id
          AND p.kind = s.kind
          AND p.party_a = s.party_a
          AND p.party_b = s.party_b
         WHERE s.next_stream_seq < 2
            OR s.published_through_seq < 0
            OR s.published_through_seq > s.next_stream_seq - 1
            OR p.project_id IS NULL
            OR p.rows_n <> s.next_stream_seq - 1
            OR p.lo <> 1
            OR p.hi <> s.next_stream_seq - 1",
    )?;
    if bad_streams != 0 {
        return Err(AdminError::Verify(format!(
            "{bad_streams} stream counters do not describe a dense allocated prefix"
        )));
    }

    let pending_without_stream = count_sql(
        connection,
        "SELECT COUNT(*)
         FROM pending p
         LEFT JOIN streams s
           ON s.project_id = p.project_id
          AND s.kind = p.kind
          AND s.party_a = p.party_a
          AND s.party_b = p.party_b
         WHERE s.project_id IS NULL",
    )?;
    if pending_without_stream != 0 {
        return Err(AdminError::Verify(format!(
            "{pending_without_stream} pending rows have no stream row"
        )));
    }

    let unpublished_prefix = count_sql(
        connection,
        &format!(
            "SELECT COUNT(*)
             FROM pending p
             JOIN streams s
               ON s.project_id = p.project_id
              AND s.kind = p.kind
              AND s.party_a = p.party_a
              AND s.party_b = p.party_b
             WHERE p.stream_seq <= s.published_through_seq
               AND p.state <> {STATE_PUBLISHED}"
        ),
    )?;
    if unpublished_prefix != 0 {
        return Err(AdminError::Verify(format!(
            "{unpublished_prefix} rows inside a published prefix are not published"
        )));
    }

    let published_beyond = count_sql(
        connection,
        &format!(
            "SELECT COUNT(*)
             FROM pending p
             JOIN streams s
               ON s.project_id = p.project_id
              AND s.kind = p.kind
              AND s.party_a = p.party_a
              AND s.party_b = p.party_b
             WHERE p.state = {STATE_PUBLISHED}
               AND p.stream_seq > s.published_through_seq"
        ),
    )?;
    if published_beyond != 0 {
        return Err(AdminError::Verify(format!(
            "{published_beyond} published rows are beyond their stream watermark"
        )));
    }

    let (retained_bytes, retained_records): (i64, i64) = connection.query_row(
        "SELECT COALESCE(SUM(payload_bytes), 0), COUNT(*)
         FROM pending WHERE envelope IS NOT NULL",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let meta_retained_bytes = i64::try_from(meta.retained_envelope_bytes).map_err(|_| {
        AdminError::Verify("retained_envelope_bytes exceeds the SQLite integer range".into())
    })?;
    if retained_bytes != meta_retained_bytes || retained_records != meta.retained_envelope_records {
        return Err(AdminError::Verify(format!(
            "retained envelope counters disagree: meta=({meta_retained_bytes}, {}), \
             actual=({retained_bytes}, {retained_records})",
            meta.retained_envelope_records
        )));
    }

    let (unsettled_bytes, unsettled_records): (i64, i64) = connection.query_row(
        &format!(
            "SELECT COALESCE(SUM(resource_charge_bytes), 0), COUNT(*)
             FROM pending WHERE state IN ({STATE_ADMITTED}, {STATE_PERSISTED}, {STATE_QUARANTINED})"
        ),
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let meta_unsettled_bytes = i64::try_from(meta.unsettled_charge_bytes).map_err(|_| {
        AdminError::Verify("unsettled_charge_bytes exceeds the SQLite integer range".into())
    })?;
    if unsettled_bytes != meta_unsettled_bytes || unsettled_records != meta.unsettled_records {
        return Err(AdminError::Verify(format!(
            "unsettled counters disagree: meta=({meta_unsettled_bytes}, {}), \
             actual=({unsettled_bytes}, {unsettled_records})",
            meta.unsettled_records
        )));
    }

    let pending_count = verify_pending_rows(connection, clock, expected)?;
    if expected > 0 {
        let last_id: Vec<u8> = connection.query_row(
            "SELECT server_message_id FROM pending ORDER BY admission_seq DESC LIMIT 1",
            [],
            |row| row.get(0),
        )?;
        let last_id: [u8; 16] = last_id
            .as_slice()
            .try_into()
            .map_err(|_| AdminError::Verify("last server_message_id is not 16 bytes".into()))?;
        let last_tick = timeuuid_tick(&last_id).ok_or_else(|| {
            AdminError::Verify("last server_message_id is not a supported v1 TimeUUID".into())
        })?;
        let last_clock_seq = (((last_id[8] & 0x3f) as u16) << 8) | last_id[9] as u16;
        if last_tick != clock.last_tick_100ns || last_clock_seq != clock.last_clock_seq {
            return Err(AdminError::Verify(format!(
                "durable clock does not match the last admission: clock=({}, {}), \
                 last=({last_tick}, {last_clock_seq})",
                clock.last_tick_100ns, clock.last_clock_seq
            )));
        }
    }
    let streams = count_sql(connection, "SELECT COUNT(*) FROM streams")?;
    let published = count_sql(
        connection,
        &format!("SELECT COUNT(*) FROM pending WHERE state = {STATE_PUBLISHED}"),
    )?;
    let incomplete = count_sql(
        connection,
        &format!(
            "SELECT COUNT(*) FROM pending WHERE state IN ({STATE_ADMITTED}, {STATE_PERSISTED})"
        ),
    )?;
    let quarantined = count_sql(
        connection,
        &format!("SELECT COUNT(*) FROM pending WHERE state = {STATE_QUARANTINED}"),
    )?;

    Ok(DeepCounts {
        identities: identity_count,
        pending: pending_count,
        streams,
        published,
        incomplete,
        quarantined,
    })
}

fn verify_pending_rows(
    connection: &Connection,
    clock: &ClockState,
    expected: i64,
) -> AdminResult<i64> {
    let mut statement = connection.prepare(
        "SELECT admission_seq, project_id, sender_id, kind, destination_id, party_a, party_b,
                stream_seq, client_message_id, server_message_id, canonical_timestamp_ms,
                payload_fingerprint, payload_bytes, resource_charge_bytes, state
         FROM pending ORDER BY admission_seq",
    )?;
    let mut rows = statement.query([])?;
    let mut seen = 0i64;
    let mut last_timestamp = i64::MIN;
    while let Some(row) = rows.next()? {
        let admission_seq: i64 = row.get(0)?;
        let expected_seq = seen + 1;
        if admission_seq != expected_seq {
            return Err(AdminError::Verify(format!(
                "pending admission prefix is not dense: expected {expected_seq}, found {admission_seq}"
            )));
        }
        let project_id: String = row.get(1)?;
        let sender_id: String = row.get(2)?;
        let kind: i64 = row.get(3)?;
        let destination_id: String = row.get(4)?;
        let party_a: String = row.get(5)?;
        let party_b: String = row.get(6)?;
        let stream_seq: i64 = row.get(7)?;
        let client_message_id: Vec<u8> = row.get(8)?;
        let server_message_id: Vec<u8> = row.get(9)?;
        let canonical_timestamp_ms: i64 = row.get(10)?;
        let payload_fingerprint: Vec<u8> = row.get(11)?;
        let payload_bytes: i64 = row.get(12)?;
        let resource_charge_bytes: i64 = row.get(13)?;
        let state: i64 = row.get(14)?;

        if !is_valid_id(&project_id) || !is_valid_id(&sender_id) || !is_valid_id(&destination_id) {
            return Err(AdminError::Verify(format!(
                "pending {admission_seq} contains an invalid identifier"
            )));
        }
        if kind != KIND_DIRECT as i64 && kind != KIND_ROOM as i64 {
            return Err(AdminError::Verify(format!(
                "pending {admission_seq} has invalid kind {kind}"
            )));
        }
        if kind == KIND_DIRECT as i64 && sender_id == destination_id {
            return Err(AdminError::Verify(format!(
                "pending {admission_seq} has a direct self-conversation"
            )));
        }
        let (canonical_a, canonical_b) = canonical_parties(&sender_id, &destination_id, kind as u8);
        if party_a != canonical_a || party_b != canonical_b {
            return Err(AdminError::Verify(format!(
                "pending {admission_seq} has non-canonical stream parties"
            )));
        }
        if stream_seq <= 0 {
            return Err(AdminError::Verify(format!(
                "pending {admission_seq} has non-positive stream_seq {stream_seq}"
            )));
        }
        if client_message_id.len() != 16 {
            return Err(AdminError::Verify(format!(
                "pending {admission_seq} client_message_id is {} bytes, expected 16",
                client_message_id.len()
            )));
        }
        if client_message_id.iter().all(|byte| *byte == 0) {
            return Err(AdminError::Verify(format!(
                "pending {admission_seq} has a nil client_message_id"
            )));
        }
        if server_message_id.len() != 16 {
            return Err(AdminError::Verify(format!(
                "pending {admission_seq} server_message_id is {} bytes, expected 16",
                server_message_id.len()
            )));
        }
        if payload_fingerprint.len() != 32 {
            return Err(AdminError::Verify(format!(
                "pending {admission_seq} payload_fingerprint is {} bytes, expected 32",
                payload_fingerprint.len()
            )));
        }

        let server_id: [u8; 16] = server_message_id
            .as_slice()
            .try_into()
            .expect("length checked above");
        let recovered_ms = timeuuid_ms(&server_id).ok_or_else(|| {
            AdminError::Verify(format!(
                "pending {admission_seq} server_message_id is not a supported v1 TimeUUID"
            ))
        })?;
        if recovered_ms != canonical_timestamp_ms {
            return Err(AdminError::Verify(format!(
                "pending {admission_seq} canonical_timestamp_ms {canonical_timestamp_ms} \
                 disagrees with its TimeUUID timestamp {recovered_ms}"
            )));
        }
        if &server_id[10..16] != &clock.node_id[..] {
            return Err(AdminError::Verify(format!(
                "pending {admission_seq} TimeUUID node differs from the authority node"
            )));
        }
        if canonical_timestamp_ms < last_timestamp {
            return Err(AdminError::Verify(format!(
                "pending {admission_seq} canonical timestamp regresses"
            )));
        }
        last_timestamp = canonical_timestamp_ms;

        if !(STATE_ADMITTED..=STATE_QUARANTINED).contains(&state) {
            return Err(AdminError::Verify(format!(
                "pending {admission_seq} has invalid state {state}"
            )));
        }
        if payload_bytes < 0 || resource_charge_bytes < 0 {
            return Err(AdminError::Verify(format!(
                "pending {admission_seq} has a negative payload/counter value"
            )));
        }

        seen += 1;
    }

    if seen != expected {
        return Err(AdminError::Verify(format!(
            "pending prefix has {seen} rows, expected {expected}"
        )));
    }
    Ok(seen)
}

fn integrity_check(connection: &Connection) -> AdminResult<Vec<String>> {
    let mut statement = connection.prepare("PRAGMA integrity_check")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn density(connection: &Connection, table: &str) -> AdminResult<(i64, i64, i64)> {
    let sql = format!(
        "SELECT COUNT(*), COALESCE(MIN(admission_seq), 0), COALESCE(MAX(admission_seq), 0) \
         FROM {table}"
    );
    connection
        .query_row(&sql, [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .map_err(|error| AdminError::Sqlite(format!("{sql}: {error}")))
}

fn count_sql(connection: &Connection, sql: &str) -> AdminResult<i64> {
    connection
        .query_row(sql, [], |row| row.get(0))
        .map_err(|error| AdminError::Sqlite(format!("{sql}: {error}")))
}

/// Deterministic SHA-256 over every schema-relevant row in a verified
/// snapshot. Rows are streamed in an explicit order, each value is
/// type-tagged and length-framed, and no physical file/page/header metadata
/// participates. Two logically identical snapshots therefore produce the same
/// digest even when SQLite's destination header counters differ.
fn logical_digest(connection: &Connection) -> AdminResult<String> {
    let mut hasher = Sha256::new();
    hasher.update(b"peroxo.journal.logical.v1");

    for (label, sql) in [
        (
            "journal_meta",
            "SELECT id, schema_version, authority_id, dataset_epoch,
                    next_admission_seq, initialized_at_ms,
                    retained_envelope_bytes, retained_envelope_records,
                    unsettled_charge_bytes, unsettled_records
             FROM journal_meta ORDER BY id",
        ),
        (
            "clock_state",
            "SELECT id, last_tick_100ns, last_clock_seq, node_id
             FROM clock_state ORDER BY id",
        ),
        (
            "identities",
            "SELECT project_id, sender_id, kind, destination_id, client_message_id,
                    admission_seq, server_message_id, canonical_timestamp_ms,
                    payload_fingerprint, status
             FROM identities ORDER BY admission_seq",
        ),
        (
            "pending",
            "SELECT admission_seq, project_id, sender_id, kind, destination_id,
                    party_a, party_b, stream_seq, client_message_id,
                    server_message_id, canonical_timestamp_ms, payload_fingerprint,
                    envelope, payload_bytes, resource_charge_bytes, state,
                    admitted_at_ms, settled_at_ms
             FROM pending ORDER BY admission_seq",
        ),
        (
            "streams",
            "SELECT project_id, kind, party_a, party_b, next_stream_seq,
                    published_through_seq
             FROM streams ORDER BY project_id, kind, party_a, party_b",
        ),
    ] {
        hasher.update(b"\x00table");
        hasher.update((label.len() as u64).to_be_bytes());
        hasher.update(label.as_bytes());

        let mut statement = connection.prepare(sql)?;
        let column_count = statement.column_count();
        let mut rows = statement.query([])?;
        let mut row_count = 0u64;
        while let Some(row) = rows.next()? {
            hasher.update(b"\x00row");
            hasher.update((column_count as u64).to_be_bytes());
            for index in 0..column_count {
                hash_value(&mut hasher, row.get_ref(index)?);
            }
            row_count += 1;
        }
        hasher.update(b"\x00end");
        hasher.update(row_count.to_be_bytes());
    }

    let digest = hasher.finalize();
    let mut text = String::with_capacity(64);
    for &byte in digest.as_slice() {
        push_hex_lower(&mut text, byte);
    }
    Ok(text)
}

fn hash_value(hasher: &mut Sha256, value: ValueRef<'_>) {
    match value {
        ValueRef::Null => {
            hasher.update([0u8]);
        }
        ValueRef::Integer(value) => {
            hasher.update([1u8]);
            hasher.update(value.to_be_bytes());
        }
        ValueRef::Real(value) => {
            hasher.update([2u8]);
            hasher.update(value.to_bits().to_be_bytes());
        }
        ValueRef::Text(value) => {
            hasher.update([3u8]);
            hasher.update((value.len() as u64).to_be_bytes());
            hasher.update(value);
        }
        ValueRef::Blob(value) => {
            hasher.update([4u8]);
            hasher.update((value.len() as u64).to_be_bytes());
            hasher.update(value);
        }
    }
}

// ---------------------------------------------------------------------------
// SQLite online backup
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceMode {
    /// A journal path that may have a live writer and WAL sidecars. SQLite owns
    /// the source sidecars; this tool never removes them by hand.
    Journal,
    /// A previously verified, quiescent backup artifact with no sidecars. Open
    /// it immutably so verification/restore cannot create sidecars next to it.
    Artifact,
}

fn copy_database(source: &Path, destination: &Path, mode: SourceMode) -> AdminResult<()> {
    let (source_name, source_flags) = match mode {
        SourceMode::Journal => (
            source.to_path_buf(),
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        ),
        SourceMode::Artifact => (
            PathBuf::from(immutable_uri(source)),
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        ),
    };
    let source_connection =
        Connection::open_with_flags(&source_name, source_flags).map_err(|error| {
            AdminError::Sqlite(format!("open backup source {}: {error}", source.display()))
        })?;
    source_connection
        .busy_timeout(Duration::from_millis(50))
        .map_err(|error| AdminError::Sqlite(format!("source busy_timeout: {error}")))?;

    let mut destination_connection = Connection::open_with_flags(
        destination,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| {
        AdminError::Sqlite(format!(
            "open backup destination {}: {error}",
            destination.display()
        ))
    })?;
    destination_connection
        .busy_timeout(Duration::from_millis(50))
        .map_err(|error| AdminError::Sqlite(format!("destination busy_timeout: {error}")))?;

    {
        let backup = Backup::new(&source_connection, &mut destination_connection)
            .map_err(|error| AdminError::Sqlite(format!("start online backup: {error}")))?;
        backup
            .run_to_completion(100, Duration::from_millis(10), None)
            .map_err(|error| AdminError::Sqlite(format!("online backup: {error}")))?;
    }

    destination_connection.close().map_err(|(_, error)| {
        AdminError::Sqlite(format!(
            "close backup destination {}: {error}",
            destination.display()
        ))
    })?;
    source_connection.close().map_err(|(_, error)| {
        AdminError::Sqlite(format!("close backup source {}: {error}", source.display()))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Paths, temp output and reporting
// ---------------------------------------------------------------------------

struct TempOutput {
    temp: PathBuf,
    final_path: PathBuf,
    committed: bool,
}

impl TempOutput {
    fn new(final_path: &Path) -> AdminResult<Self> {
        let temp = create_temp_database(final_path)?;
        Ok(Self {
            temp,
            final_path: final_path.to_path_buf(),
            committed: false,
        })
    }

    fn path(&self) -> &Path {
        &self.temp
    }

    fn commit(&mut self) -> AdminResult<()> {
        File::open(&self.temp)?.sync_all()?;
        rename_noreplace(&self.temp, &self.final_path).map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                AdminError::Refuse(format!(
                    "output {} already exists",
                    self.final_path.display()
                ))
            } else {
                AdminError::Io(format!(
                    "finalize {} -> {}: {error}",
                    self.temp.display(),
                    self.final_path.display()
                ))
            }
        })?;
        let parent = parent_dir(&self.final_path);
        if let Ok(directory) = File::open(parent) {
            let _ = directory.sync_all();
        }
        // The rename already removed the temporary name. The hard-link
        // fallback may leave it behind if its unlink failed; try once more.
        let _ = fs::remove_file(&self.temp);
        self.committed = true;
        Ok(())
    }
}

impl Drop for TempOutput {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let _ = fs::remove_file(&self.temp);
        for suffix in ["-wal", "-shm", "-journal"] {
            let _ = fs::remove_file(sidecar_path(&self.temp, suffix));
        }
        let _ = fs::remove_file(sidecar_path(&self.temp, ".authority.lock"));
    }
}

fn create_temp_database(output: &Path) -> AdminResult<PathBuf> {
    let parent = parent_dir(output);
    let name = output
        .file_name()
        .ok_or_else(|| AdminError::Usage(format!("output {} has no file name", output.display())))?
        .to_string_lossy();
    let pid = std::process::id();
    for attempt in 0..1024u32 {
        let candidate = parent.join(format!(".{name}.journal-admin-tmp.{pid}.{attempt}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate)
        {
            Ok(file) => {
                file.sync_all()?;
                return Ok(candidate);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(AdminError::Io(format!(
                    "create temporary file {}: {error}",
                    candidate.display()
                )));
            }
        }
    }
    Err(AdminError::Io(format!(
        "could not allocate a temporary path next to {}",
        output.display()
    )))
}

fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let from_c = CString::new(from.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "source path contains NUL"))?;
    let to_c = CString::new(to.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "output path contains NUL"))?;
    // SAFETY: both pointers are valid NUL-terminated strings owned by this
    // function for the duration of the call.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from_c.as_ptr(),
            libc::AT_FDCWD,
            to_c.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if matches!(
        error.raw_os_error(),
        Some(libc::ENOSYS) | Some(libc::EINVAL) | Some(libc::EOPNOTSUPP)
    ) {
        // Hard-link fallback: atomic creation of the final name, and it fails
        // with EEXIST instead of replacing an existing output.
        fs::hard_link(from, to)?;
        let _ = fs::remove_file(from);
        return Ok(());
    }
    Err(error)
}

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

fn ensure_regular_file(path: &Path, label: &str) -> AdminResult<()> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            AdminError::Refuse(format!("{label} {} does not exist", path.display()))
        } else {
            AdminError::Io(format!("stat {}: {error}", path.display()))
        }
    })?;
    if metadata.file_type().is_symlink() {
        return Err(AdminError::Refuse(format!(
            "{label} {} is a symbolic link",
            path.display()
        )));
    }
    if !metadata.is_file() {
        return Err(AdminError::Refuse(format!(
            "{label} {} is not a regular file",
            path.display()
        )));
    }
    Ok(())
}

fn ensure_no_sidecars(path: &Path, label: &str) -> AdminResult<()> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let candidate = sidecar_path(path, suffix);
        match fs::symlink_metadata(&candidate) {
            Ok(_) => {
                return Err(AdminError::Refuse(format!(
                    "{label} {} still has {}; verification requires a quiescent database",
                    path.display(),
                    candidate.display()
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(AdminError::Io(format!(
                    "stat {}: {error}",
                    candidate.display()
                )));
            }
        }
    }
    Ok(())
}

fn ensure_new_output(path: &Path) -> AdminResult<()> {
    let parent = parent_dir(path);
    let metadata = fs::metadata(parent).map_err(|error| {
        AdminError::Io(format!("parent directory {}: {error}", parent.display()))
    })?;
    if !metadata.is_dir() {
        return Err(AdminError::Refuse(format!(
            "parent {} is not a directory",
            parent.display()
        )));
    }
    if path.file_name().is_none() {
        return Err(AdminError::Usage(format!(
            "output {} has no file name",
            path.display()
        )));
    }
    for candidate in [
        path.to_path_buf(),
        sidecar_path(path, "-wal"),
        sidecar_path(path, "-shm"),
        sidecar_path(path, "-journal"),
        sidecar_path(path, ".authority.lock"),
    ] {
        match fs::symlink_metadata(&candidate) {
            Ok(_) => {
                return Err(AdminError::Refuse(format!(
                    "output {} already exists",
                    candidate.display()
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(AdminError::Io(format!(
                    "stat {}: {error}",
                    candidate.display()
                )));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileSnapshot {
    device: u64,
    inode: u64,
    length: u64,
    modified_seconds: i64,
    modified_nanoseconds: i64,
}

fn file_snapshot(path: &Path) -> AdminResult<FileSnapshot> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(AdminError::Verify(format!(
            "{} stopped being a regular file",
            path.display()
        )));
    }
    Ok(FileSnapshot {
        device: metadata.dev(),
        inode: metadata.ino(),
        length: metadata.len(),
        modified_seconds: metadata.mtime(),
        modified_nanoseconds: metadata.mtime_nsec(),
    })
}

fn file_sha256(path: &Path) -> AdminResult<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let mut text = String::with_capacity(64);
    for &byte in digest.as_slice() {
        push_hex_lower(&mut text, byte);
    }
    Ok(text)
}

fn read_header(path: &Path) -> AdminResult<[u8; 100]> {
    let mut file = File::open(path)?;
    let mut header = [0u8; 100];
    file.read_exact(&mut header).map_err(|error| {
        AdminError::Verify(format!("read header of {}: {error}", path.display()))
    })?;
    Ok(header)
}

fn immutable_uri(path: &Path) -> String {
    let mut uri = String::from("file:");
    for &byte in path.as_os_str().as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                uri.push(byte as char);
            }
            _ => {
                uri.push('%');
                push_hex_upper(&mut uri, byte);
            }
        }
    }
    uri.push_str("?immutable=1");
    uri
}

fn report_lines(
    header: &[(&str, String)],
    verification: &Verification,
    integrity: &str,
) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push("status=ok".to_string());
    for (key, value) in header {
        lines.push(format!("{key}={value}"));
    }
    lines.push(format!(
        "authority_id={}",
        hex_authority(&verification.authority_id)
    ));
    lines.push(format!("dataset_epoch={}", verification.dataset_epoch));
    lines.push(format!("schema_version={}", verification.schema_version));
    lines.push(format!("application_id={}", verification.application_id));
    lines.push(integrity.to_string());
    if let Some(digest) = &verification.logical_sha256 {
        lines.push(format!("logical_sha256={digest}"));
    }
    lines.push(format!("identities={}", verification.identities));
    lines.push(format!(
        "next_admission_seq={}",
        verification.next_admission_seq
    ));
    lines.push(format!("pending={}", verification.pending));
    lines.push(format!("incomplete={}", verification.incomplete));
    lines.push(format!("quarantined={}", verification.quarantined));
    lines.push(format!("streams={}", verification.streams));
    lines.push(format!("published={}", verification.published));
    lines.push(format!(
        "retained_envelope_bytes={}",
        verification.retained_envelope_bytes
    ));
    lines.push(format!(
        "retained_envelope_records={}",
        verification.retained_envelope_records
    ));
    lines.push(format!(
        "unsettled_charge_bytes={}",
        verification.unsettled_charge_bytes
    ));
    lines.push(format!(
        "unsettled_records={}",
        verification.unsettled_records
    ));
    lines
}

fn emit(lines: &[String]) -> AdminResult<()> {
    let mut stdout = io::stdout().lock();
    for line in lines {
        writeln!(stdout, "{line}").map_err(|error| AdminError::Io(format!("stdout: {error}")))?;
    }
    stdout
        .flush()
        .map_err(|error| AdminError::Io(format!("stdout flush: {error}")))
}

fn usage_text() -> &'static str {
    r#"journal_admin: explicit backup, restore and verification for the isolated SQLite journal

Usage:
  journal_admin backup --journal <existing-journal> --output <new-backup> \
      --authority-id <32-hex> --dataset-epoch <u64>
  journal_admin verify --journal <quiescent-database> \
      --authority-id <32-hex> --dataset-epoch <u64>
  journal_admin restore --backup <quiescent-backup> --output <new-journal> \
      --authority-id <32-hex> --dataset-epoch <u64>
  journal_admin initialize --journal <new-journal> \
      --authority-id <32-hex> --dataset-epoch <u64>

Rules:
  - backup and restore use SQLite's online backup API; a main-file copy is never used.
  - --output must not exist, including -wal, -shm, -journal and .authority.lock.
  - backup/restore write to a sibling temporary file, verify it, and publish it with
    a no-replace rename. A failed verification leaves no output.
  - verify and restore refuse a database with -wal, -shm or -journal sidecars.
  - restore requires the restored copy to reproduce the verified ordered logical
    row digest. Raw file SHA-256 values are reported separately as provenance;
    they are not required to match because SQLite may normalize destination
    header and schema-cookie metadata.
  - initialize is explicit and administrative; no command initializes a missing
    source implicitly. It uses finite local-evaluation limits (1 GiB storage,
    1,000,000 identities); those limits are not persisted. It reopens the new
    journal through the existing-only path and requires an empty, consistent
    authority; it reports quick_check, not the full backup verification set.
  - backup and restore copy snapshots; neither measures the RPO gap or proves
    later acknowledged writes are present. restore also does not fence an old
    writer or advance an authority generation.

Verification checks:
  application_id, schema version/objects, authority id, dataset epoch, WAL header,
  page size, auto_vacuum, PRAGMA integrity_check, dense admission/stream prefixes,
  identity/pending binding, TimeUUID timestamp/node, canonical parties, stream
  watermarks, published prefix, retained/unsettled counters, and a deterministic
  SHA-256 over all ordered schema-relevant rows. File-level SHA-256 values are
  reported separately as provenance.

Output:
  Success writes status=ok and stable key=value lines to stdout. Failure writes
  status=error and a diagnostic to stderr.

Exit status:
  0 success, 1 operation or verification failure, 2 usage error.
"#
}
