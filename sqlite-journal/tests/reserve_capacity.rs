//! Disposable bounded reserve/capacity cell.
//!
//! **Ownership:** this is a new file (`sqlite-journal/tests/reserve_capacity.rs`).
//! It changes no production code, configuration, gate, threshold, or common
//! script. It is run through `scripts/run-reserve-cell.sh` (also new), which
//! mounts a small tmpfs inside a user+mount namespace so the cell can hit a
//! real, bounded ENOSPC without filling the host filesystem.
//!
//! What this cell is:
//! * a **scale model** of the reserve/overshoot relationship, using a small
//!   tmpfs and small reserve values; it does **not** prove that the production
//!   640 MiB reserve or 64 MiB overshoot fits any real workload, and it does
//!   not exercise the total-storage-cap cell;
//! * real API evidence: every row goes through `Journal::admit`,
//!   `mark_persisted`, `simulate_publish_admissions`, `reclaim`, `checkpoint`
//!   with **valid** production limits (`MAX_ID_LEN = 128`, content that is
//!   exactly 4,000 Unicode scalar values and 16,000 UTF-8 bytes);
//! * a measurement of **batch deltas and peaks**, not a one-row average
//!   promoted to a universal per-record bound. Every observed number is
//!   printed with its label and the phase it belongs to.
//!
//! What this cell is not:
//! * not an acceptance run, not a sustained campaign, not a production
//!   reserve proof;
//! * not a model of an uncommitted mailbox. The synchronous API is called
//!   directly, so no queued request is counted as a disk commitment. A queue
//!   of uncommitted entries is RAM, not disk, and this file makes no claim
//!   about it.
//!
//! Run:
//! ```text
//! # Build in the shared slot, then pass the exact executable. The runner
//! # never discovers or builds a binary.
//! sqlite-journal/scripts/run-reserve-cell.sh \
//!   --test-binary sqlite-journal/target/debug/deps/reserve_capacity-<hash>
//! ```
//!
//! If user+mount namespaces or `unshare` are unavailable, the runner exits with
//! the explicit `UNSUPPORTED` status. It never falls back to filling `/` or
//! `/home`.
//!
//! Fault-injection choice: the ENOSPC cell uses an external ballast file in the
//! same tmpfs, not `PRAGMA max_page_count`. `max_page_count` is per-connection
//! and the public `Journal` API does not expose its connection, so setting it
//! reliably would require editing `journal.rs` (outside this file's ownership).
//! The ballast is a genuine filesystem ENOSPC induced after the storage check,
//! which is the window the reserve/overshoot model is meant to cover.
//!
//! Safety: the runner mounts a fresh, size-capped tmpfs in a private
//! user+mount namespace. This binary independently verifies `statfs` type
//! `TMPFS_MAGIC`, total bytes <= the explicit cap, and an empty canonical root
//! **before** creating any case directory or database. Each case is an
//! exclusively created direct child of that root. The runner removes only its
//! own empty mount directory with `rmdir`; it never recursively deletes a
//! caller-provided location. Direct runs without the runner's `REQUIRE_NS` and
//! `SERIAL` contract are refused.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};

use sqlite_journal::config::JournalConfig;
use sqlite_journal::journal::{
    Admission, AdmissionRequest, AdmitOutcome, Journal, JournalError, KIND_DIRECT,
    MAX_CONTENT_BYTES, MAX_CONTENT_CHARS, MAX_ID_LEN, SettleBinding, payload_fingerprint,
};
use sqlite_journal::storage::{
    free_disk_bytes, sidecar_path, try_file_size, try_required_file_size, try_total_storage_bytes,
};

const MIB: u64 = 1024 * 1024;
const KIB: u64 = 1024;
/// Linux `TMPFS_MAGIC` from `statfs(2)`.
const TMPFS_MAGIC: i64 = 0x0102_1994;

/// Returns `(f_type, total_bytes)` for the filesystem containing `path`.
/// This is the authoritative bound check: a disk-backed path is rejected by
/// `f_type`, regardless of how much free space it happens to have.
#[cfg(target_os = "linux")]
fn statfs_type_total(path: &Path) -> io::Result<(i64, u64)> {
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: statfs writes a fully initialised struct when it returns 0.
    unsafe {
        let mut stats: libc::statfs = std::mem::zeroed();
        if libc::statfs(path.as_ptr(), &mut stats) != 0 {
            return Err(io::Error::last_os_error());
        }
        let total = (stats.f_blocks as u64).saturating_mul(stats.f_bsize as u64);
        Ok((stats.f_type as i64, total))
    }
}

#[cfg(not(target_os = "linux"))]
fn statfs_type_total(_path: &Path) -> io::Result<(i64, u64)> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the tmpfs type check is Linux-only",
    ))
}

/// Safeguards for the cell root. The root must be canonical, strictly under
/// `/tmp`, on a tmpfs whose total size is no larger than the explicit cap.
/// This check runs before any case directory or database allocation.
struct CellRoot {
    root: PathBuf,
    tmpfs_mib: u64,
}

impl CellRoot {
    fn from_env() -> Self {
        assert_eq!(
            std::env::var("RESERVE_CELL_REQUIRE_NS").ok().as_deref(),
            Some("1"),
            "refuse: run through scripts/run-reserve-cell.sh (namespace cell)"
        );
        assert_eq!(
            std::env::var("RESERVE_CELL_SERIAL").ok().as_deref(),
            Some("1"),
            "refuse: the serial runner is required"
        );
        let requested = PathBuf::from(
            std::env::var("RESERVE_CELL_ROOT")
                .expect("RESERVE_CELL_ROOT is required; use scripts/run-reserve-cell.sh"),
        );
        let tmpfs_mib = std::env::var("RESERVE_CELL_TMPFS_MIB")
            .expect("RESERVE_CELL_TMPFS_MIB is required")
            .parse::<u64>()
            .expect("RESERVE_CELL_TMPFS_MIB must be an integer");
        assert!(
            (4..=64).contains(&tmpfs_mib),
            "RESERVE_CELL_TMPFS_MIB must be in 4..=64 (got {tmpfs_mib})"
        );
        let root = fs::canonicalize(&requested).expect("canonicalize RESERVE_CELL_ROOT");
        assert!(
            root.starts_with("/tmp/"),
            "refuse: canonical cell root must be strictly under /tmp, got {}",
            root.display()
        );
        assert!(
            root.is_dir(),
            "refuse: cell root is not a directory: {}",
            root.display()
        );
        let (fstype, total) = statfs_type_total(&root).expect("statfs on cell root");
        assert_eq!(
            fstype,
            TMPFS_MAGIC,
            "refuse: cell root is not tmpfs (f_type={fstype:#x}): {}",
            root.display()
        );
        let cap = tmpfs_mib * MIB;
        assert!(
            total > 0 && total <= cap,
            "refuse: tmpfs total {total} exceeds explicit cap {cap} at {}",
            root.display()
        );
        let mut entries = fs::read_dir(&root).expect("read cell root");
        assert!(
            entries.next().is_none(),
            "refuse: cell root is not empty: {}",
            root.display()
        );
        Self { root, tmpfs_mib }
    }

    fn fresh_case(&self, name: &str) -> CaseDir {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = self
            .root
            .join(format!("reserve-{name}-{}-{nanos}", std::process::id()));
        fs::create_dir(&path).expect("create exclusive case directory");
        let canonical = fs::canonicalize(&path).expect("canonicalize case directory");
        assert_eq!(
            canonical.parent(),
            Some(self.root.as_path()),
            "case escaped the verified cell root"
        );
        CaseDir {
            path: canonical,
            root: self.root.clone(),
        }
    }

    /// Second, independent check immediately before the DB directory is
    /// populated. `from_env` already checked the root; this checks the exact
    /// parent that will receive the database.
    fn assert_case_on_cell(&self, db: &Path) {
        let parent = db.parent().expect("database parent");
        assert_eq!(
            parent.parent(),
            Some(self.root.as_path()),
            "database parent is not a direct child of the verified cell root"
        );
        let (fstype, total) = statfs_type_total(parent).expect("statfs on case directory");
        assert_eq!(fstype, TMPFS_MAGIC, "case directory is not tmpfs");
        assert!(
            total <= self.tmpfs_mib * MIB,
            "case tmpfs total {total} exceeds configured cap {}",
            self.tmpfs_mib * MIB
        );
        let free = free_disk_bytes(db).expect("statvfs on case directory");
        eprintln!(
            "CELL_BOUNDED,type=tmpfs,total={total},free={free},cap={}",
            self.tmpfs_mib * MIB
        );
    }
}

/// A case directory created exclusively under the verified tmpfs root. Drop
/// removes only this direct child; it never touches a caller-provided path.
struct CaseDir {
    path: PathBuf,
    root: PathBuf,
}

impl Drop for CaseDir {
    fn drop(&mut self) {
        let direct_child = self.path.parent() == Some(self.root.as_path())
            && self
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.starts_with("reserve-"))
                .unwrap_or(false);
        if direct_child {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn cell_config(db: &Path, start_checkpoint: bool) -> JournalConfig {
    let mut config = JournalConfig::new(db.to_path_buf(), [0x5a; 16], 0xC0FFEE);
    config.start_checkpoint = start_checkpoint;
    // Scale-model defaults. The individual tests override the values they
    // need; none of these are production thresholds.
    config.disk_reserve_bytes = 12 * MIB;
    config.admission_overshoot_bytes = MIB;
    config.completion_reserve_bytes = 2 * MIB;
    config.max_storage_bytes = 64 * MIB;
    config.max_identities = 20_000;
    config.max_retained_envelope_bytes = 8 * MIB;
    config.max_unsettled_charge_bytes = 8 * MIB;
    config.storage_check_interval = 4;
    config.reclaim_batch = 64;
    config.vacuum_after_reclaimed = 0;
    config
}

fn project_id() -> String {
    "p".repeat(MAX_ID_LEN)
}

fn sender_id() -> String {
    "s".repeat(MAX_ID_LEN)
}

fn destination_id() -> String {
    "d".repeat(MAX_ID_LEN)
}

/// Exactly 4,000 Unicode scalar values and 16,000 UTF-8 bytes: the real API
/// maximum under `MAX_CONTENT_CHARS` and `MAX_CONTENT_BYTES`. A synthetic
/// 16,000-byte ASCII blob is **invalid** at the API boundary (it is 16,000
/// chars), so the cell does not use one.
fn content_max() -> Vec<u8> {
    let content = "\u{1F600}".repeat(MAX_CONTENT_CHARS).into_bytes();
    assert_eq!(content.len(), MAX_CONTENT_BYTES);
    content
}

fn content_min() -> Vec<u8> {
    b"x".to_vec()
}

fn request(index: u64, content: Vec<u8>) -> AdmissionRequest {
    let project = project_id();
    let sender = sender_id();
    let destination = destination_id();
    let mut client = [0u8; 16];
    client[0] = 0xA0;
    client[8..].copy_from_slice(&index.to_be_bytes());
    assert_ne!(client, [0u8; 16]);
    let fingerprint = payload_fingerprint(
        &project,
        &sender,
        KIND_DIRECT,
        &destination,
        &client,
        &content,
    );
    AdmissionRequest {
        project_id: project,
        sender_id: sender,
        destination_id: destination,
        kind: KIND_DIRECT,
        client_message_id: client,
        tick_100ns: 0,
        received_at_ms: 0,
        content,
        payload_fingerprint: Some(fingerprint),
    }
}

fn binding(admission: &Admission) -> SettleBinding {
    (
        admission.admission_seq,
        admission.server_message_id,
        admission.payload_fingerprint,
    )
}

fn pause_kind(error: &JournalError) -> &'static str {
    match error {
        JournalError::StoragePressure { .. } => "StoragePressure",
        JournalError::StorageCap { .. } => "StorageCap",
        JournalError::DiskFull(_) => "DiskFull",
        JournalError::StorageIo(_) => "StorageIo",
        JournalError::Busy => "Busy",
        JournalError::AmbiguousCommit(_) => "AmbiguousCommit",
        other => {
            let _ = other;
            "other"
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Snapshot {
    label: String,
    db_file_bytes: u64,
    wal_file_bytes: u64,
    shm_file_bytes: u64,
    total_file_bytes: u64,
    free_bytes: u64,
    /// SQLite logical DB page count (`PRAGMA page_count`), not the physical
    /// main-database file size and not the WAL file size.
    logical_page_count: i64,
    freelist_pages: i64,
    /// Frames reported by `PRAGMA wal_checkpoint(NOOP)`; this is a logical WAL
    /// frame count, not the physical `-wal` file size.
    wal_log_frames: i64,
    /// Logical page footprint from `dbstat`, including WAL-resident pages.
    dbstat_logical: BTreeMap<String, u64>,
}

/// Read-only measurement. Distinguish physical files from logical counts:
/// `db_file_bytes`/`wal_file_bytes` are `stat` sizes; `logical_page_count` is
/// SQLite's logical DB page count; `wal_log_frames` is the logical WAL frame
/// count; `dbstat_logical` is the logical page footprint. A missing `dbstat`
/// is reported as unavailable rather than treated as zero.
fn snapshot(db: &Path, label: &str) -> Snapshot {
    let db_file_bytes = try_required_file_size(db).unwrap_or(0);
    let wal_file_bytes = try_file_size(&sidecar_path(db, "-wal")).unwrap_or(0);
    let shm_file_bytes = try_file_size(&sidecar_path(db, "-shm")).unwrap_or(0);
    let total_file_bytes = try_total_storage_bytes(db).unwrap_or(0);
    let free_bytes = free_disk_bytes(db).unwrap_or(0);

    let mut logical_page_count = -1;
    let mut freelist_pages = -1;
    let mut wal_log_frames = -1;
    let mut dbstat_logical = BTreeMap::new();

    if let Ok(connection) = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        let _ = connection.pragma_update(None, "temp_store", "MEMORY");
        let _ = connection.pragma_update(None, "query_only", true);
        if let Ok(value) = connection.query_row("PRAGMA page_count", [], |row| row.get::<_, i64>(0))
        {
            logical_page_count = value;
        }
        if let Ok(value) =
            connection.query_row("PRAGMA freelist_count", [], |row| row.get::<_, i64>(0))
        {
            freelist_pages = value;
        }
        if let Ok((_busy, log, _done)) =
            connection.query_row("PRAGMA wal_checkpoint(NOOP)", [], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
        {
            wal_log_frames = log;
        }
        if let Ok(mut statement) =
            connection.prepare("SELECT name, sum(pgsize) FROM dbstat GROUP BY name")
        {
            if let Ok(rows) = statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            }) {
                for row in rows.flatten() {
                    dbstat_logical.insert(row.0, row.1.max(0) as u64);
                }
            }
        }
    }

    Snapshot {
        label: label.to_string(),
        db_file_bytes,
        wal_file_bytes,
        shm_file_bytes,
        total_file_bytes,
        free_bytes,
        logical_page_count,
        freelist_pages,
        wal_log_frames,
        dbstat_logical,
    }
}

fn signed_delta(before: u64, after: u64) -> i128 {
    after as i128 - before as i128
}

fn print_snapshot(snapshot: &Snapshot) {
    let dbstat = if snapshot.dbstat_logical.is_empty() {
        "unavailable".to_string()
    } else {
        snapshot
            .dbstat_logical
            .iter()
            .map(|(name, bytes)| format!("{name}:{bytes}"))
            .collect::<Vec<_>>()
            .join("|")
    };
    println!(
        "CELL_SNAPSHOT,label={},db_file_bytes={},wal_file_bytes={},shm_file_bytes={},total_file_bytes={},free_bytes={},logical_page_count={},freelist_pages={},wal_log_frames={},dbstat_logical={}",
        snapshot.label,
        snapshot.db_file_bytes,
        snapshot.wal_file_bytes,
        snapshot.shm_file_bytes,
        snapshot.total_file_bytes,
        snapshot.free_bytes,
        snapshot.logical_page_count,
        snapshot.freelist_pages,
        snapshot.wal_log_frames,
        dbstat
    );
}

fn print_delta(before: &Snapshot, after: &Snapshot) {
    println!(
        "CELL_DELTA,from={},to={},db_file_delta={},wal_file_delta={},total_file_delta={},free_delta={},logical_page_delta={},wal_log_frames_delta={}",
        before.label,
        after.label,
        signed_delta(before.db_file_bytes, after.db_file_bytes),
        signed_delta(before.wal_file_bytes, after.wal_file_bytes),
        signed_delta(before.total_file_bytes, after.total_file_bytes),
        signed_delta(before.free_bytes, after.free_bytes),
        signed_delta(
            before.logical_page_count.max(0) as u64,
            after.logical_page_count.max(0) as u64
        ),
        signed_delta(
            before.wal_log_frames.max(0) as u64,
            after.wal_log_frames.max(0) as u64
        )
    );
}

/// A bounded file used to consume tmpfs space *outside* the journal. It is
/// created only under the cell root and removed by `Drop`, including on panic.
struct Ballast {
    path: PathBuf,
}

impl Ballast {
    fn fill(root: &Path, probe_db: &Path, target_free: u64, max_bytes: u64) -> io::Result<Self> {
        let path = root.join("ballast.bin");
        assert!(
            path.starts_with(root),
            "ballast escaped the cell root: {}",
            path.display()
        );
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)?;
        let chunk = vec![0xA5u8; 256 * KIB as usize];
        let mut written = 0u64;
        loop {
            let free = free_disk_bytes(probe_db)?;
            if free <= target_free || written >= max_bytes {
                break;
            }
            match file.write_all(&chunk) {
                Ok(()) => written = written.saturating_add(chunk.len() as u64),
                Err(error) if error.raw_os_error() == Some(libc::ENOSPC) => break,
                Err(error) => return Err(error),
            }
        }
        let _ = file.sync_all();
        let len = file.metadata().map(|meta| meta.len()).unwrap_or(written);
        let free = free_disk_bytes(probe_db).unwrap_or(0);
        println!(
            "CELL_BALLAST,path={},bytes={},free={}",
            path.display(),
            len,
            free
        );
        Ok(Self { path })
    }
}

impl Drop for Ballast {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Admission pause at the disk reserve, then settlement/publish/reclaim and
/// recovery. The cell deliberately sets a reserve large relative to the small
/// fixture so completion can run; it does not claim that the production
/// 128 MiB completion reserve covers any particular outstanding set.
#[test]
#[ignore = "bounded reserve cell; run scripts/run-reserve-cell.sh"]
fn cell_disk_pause_then_settlement_and_recovery() {
    let cell = CellRoot::from_env();
    let case = cell.fresh_case("pause");
    let db = case.path.join("journal.db");
    let mut config = cell_config(&db, false);
    config.disk_reserve_bytes = 12 * MIB;
    config.admission_overshoot_bytes = MIB;
    config.completion_reserve_bytes = 2 * MIB;
    config.storage_check_interval = 4;

    cell.assert_case_on_cell(&db);
    let mut journal = Journal::initialize(config.clone()).expect("initialize cell journal");

    let mut previous = snapshot(&db, "empty");
    print_snapshot(&previous);

    let mut accepted: Vec<(Admission, [u8; 16])> = Vec::new();
    let mut pause: Option<JournalError> = None;
    let content = content_max();
    for index in 1..=4_096u64 {
        let request = request(index, content.clone());
        let client = request.client_message_id;
        match journal.admit(request) {
            Ok(AdmitOutcome::Accepted(admission)) => {
                accepted.push((admission, client));
                if accepted.len() % 8 == 0 {
                    let current = snapshot(&db, &format!("admit-{}", accepted.len()));
                    print_delta(&previous, &current);
                    previous = current;
                }
            }
            Ok(AdmitOutcome::Duplicate(_)) => panic!("unexpected duplicate admission"),
            Err(error) if matches!(&error, JournalError::StoragePressure { .. }) => {
                pause = Some(error);
                break;
            }
            Err(error) => panic!("unexpected admission error: {error:?}"),
        }
    }

    let pause = pause.expect("expected a StoragePressure admission pause");
    assert!(
        accepted.len() >= 8,
        "too few admissions before the pause: {}",
        accepted.len()
    );
    let paused = snapshot(&db, "paused");
    print_delta(&previous, &paused);

    match &pause {
        JournalError::StoragePressure {
            free_bytes,
            reserve_bytes,
            incoming_bytes,
        } => {
            assert!(
                *free_bytes < reserve_bytes.saturating_add(*incoming_bytes),
                "StoragePressure is not below reserve+incoming: {pause:?}"
            );
            assert_eq!(
                *reserve_bytes,
                config.disk_reserve_bytes + config.admission_overshoot_bytes,
                "reserve_bytes is not disk_reserve + overshoot"
            );
            println!(
                "CELL_PAUSE,kind=StoragePressure,free={free_bytes},reserve={reserve_bytes},incoming={incoming_bytes}"
            );
        }
        other => panic!("expected StoragePressure, got {other:?}"),
    }

    // Sticky pause: the refused key must not create an identity and must not
    // advance the admission sequence.
    let next_before_refusal = journal.meta().next_admission_seq;
    let refused_index = accepted.len() as u64 + 1;
    let refused = request(refused_index, content.clone());
    let refused_client = refused.client_message_id;
    let refused_error = journal
        .admit(refused)
        .expect_err("a paused journal must keep refusing new identities");
    assert!(
        matches!(&refused_error, JournalError::StoragePressure { .. }),
        "unexpected refusal: {refused_error:?}"
    );
    assert_eq!(
        journal.meta().next_admission_seq,
        next_before_refusal,
        "a refused admission advanced the in-memory sequence"
    );
    let identity_rows = journal.diagnostic().expect("diagnostic");
    assert_eq!(identity_rows.identity_rows, accepted.len() as i64);
    assert_eq!(
        identity_rows.meta_next_admission_seq, next_before_refusal,
        "a refused admission advanced the durable sequence"
    );
    assert!(
        journal
            .lookup_scope(
                &project_id(),
                &sender_id(),
                KIND_DIRECT,
                &destination_id(),
                &refused_client
            )
            .expect("lookup refused")
            .is_none(),
        "a refused admission created an identity"
    );

    // Settlement after admission stopped. Completion has no admission gate;
    // this is the path that must retain the accepted work.
    let mut settle_previous = paused;
    for chunk in accepted.chunks(64) {
        let bindings: Vec<SettleBinding> = chunk.iter().map(|(a, _)| binding(a)).collect();
        let report = journal
            .mark_persisted(&bindings)
            .expect("post-pause persisted transition");
        assert_eq!(report.transitioned, chunk.len());
        let current = snapshot(&db, &format!("persist-{}", chunk.len()));
        print_delta(&settle_previous, &current);
        settle_previous = current;
    }
    for chunk in accepted.chunks(64) {
        let bindings: Vec<SettleBinding> = chunk.iter().map(|(a, _)| binding(a)).collect();
        let report = journal
            .simulate_publish_admissions(&bindings)
            .expect("post-pause publication");
        assert!(
            report.published_rows <= accepted.len(),
            "publication exceeded the accepted set"
        );
        let current = snapshot(&db, &format!("publish-{}", chunk.len()));
        print_delta(&settle_previous, &current);
        settle_previous = current;
    }

    let mut reclaimed = 0usize;
    loop {
        let count = journal.reclaim().expect("reclaim after publish");
        let current = snapshot(
            &db,
            if count == 0 {
                "reclaimed-end"
            } else {
                "reclaim"
            },
        );
        print_delta(&settle_previous, &current);
        settle_previous = current;
        if count == 0 {
            break;
        }
        reclaimed += count;
    }
    assert_eq!(reclaimed, accepted.len());

    let diagnostic = journal.diagnostic().expect("post-reclaim diagnostic");
    assert_eq!(diagnostic.identity_rows, accepted.len() as i64);
    assert_eq!(diagnostic.pending_rows, accepted.len() as i64);
    assert_eq!(diagnostic.incomplete_rows, 0);
    assert_eq!(diagnostic.retained_envelope_records, 0);
    assert_eq!(journal.pending_incomplete().expect("pending incomplete"), 0);
    assert_eq!(journal.quick_check().expect("quick check"), "ok");

    for (admission, _) in &accepted {
        let lookup = journal
            .lookup_admission(admission.admission_seq)
            .expect("lookup admission")
            .expect("admission must remain");
        assert_eq!(lookup.server_message_id, admission.server_message_id);
        assert_eq!(lookup.payload_fingerprint, admission.payload_fingerprint);
        assert!(
            !journal
                .envelope_present(admission.admission_seq)
                .expect("envelope presence"),
            "reclaimed payload is still present"
        );
    }

    let close = journal.close_with_report().expect("close cell journal");
    println!(
        "CELL_CLOSE,test=pause+settlement,checkpoint_worker=absent,checkpoint_stats=unavailable,shutdown_ns={}",
        close.shutdown_ns
    );

    // Reopen verifies discovery only; this cell does not resume admission.
    let reopened = Journal::open_existing(config).expect("reopen cell journal");
    let diagnostic = reopened.diagnostic().expect("reopen diagnostic");
    assert_eq!(diagnostic.identity_rows, accepted.len() as i64);
    assert_eq!(diagnostic.incomplete_rows, 0);
    assert_eq!(diagnostic.retained_envelope_records, 0);
    assert_eq!(
        diagnostic.meta_next_admission_seq, next_before_refusal,
        "reopen advanced the admission sequence"
    );
    assert_eq!(reopened.quick_check().expect("reopen quick check"), "ok");
    for (admission, client) in &accepted {
        let scope = reopened
            .lookup_scope(
                &project_id(),
                &sender_id(),
                KIND_DIRECT,
                &destination_id(),
                client,
            )
            .expect("reopen lookup")
            .expect("accepted key must resolve");
        assert_eq!(scope.admission_seq, admission.admission_seq);
        assert_eq!(scope.server_message_id, admission.server_message_id);
        assert_eq!(scope.payload_fingerprint, admission.payload_fingerprint);
    }
    assert!(
        reopened
            .lookup_scope(
                &project_id(),
                &sender_id(),
                KIND_DIRECT,
                &destination_id(),
                &refused_client
            )
            .expect("reopen refused lookup")
            .is_none(),
        "a refused key appeared after reopen"
    );
    reopened.close().expect("reopen close");

    println!(
        "CELL_REOPEN_DISCOVERY,test=pause+settlement,identities={},next_admission_seq={},incomplete={}",
        diagnostic.identity_rows, diagnostic.meta_next_admission_seq, diagnostic.incomplete_rows
    );
    println!(
        "CELL_RESULT,test=pause+settlement,accepted={},pause={},reclaimed={},identities_retained={},reopen=discovery",
        accepted.len(),
        pause_kind(&pause),
        reclaimed,
        diagnostic.identity_rows
    );
}

/// The reserve pre-check must refuse a new admission before the filesystem
/// itself returns ENOSPC. The ballast consumes space *after* the journal is
/// open, while free space is still positive.
#[test]
#[ignore = "bounded reserve cell; run scripts/run-reserve-cell.sh"]
fn cell_precheck_refuses_before_enospc() {
    let cell = CellRoot::from_env();
    let case = cell.fresh_case("precheck");
    let db = case.path.join("journal.db");
    let mut config = cell_config(&db, false);
    config.disk_reserve_bytes = 6 * MIB;
    config.admission_overshoot_bytes = MIB;
    config.completion_reserve_bytes = 2 * MIB;
    config.storage_check_interval = 1;

    cell.assert_case_on_cell(&db);
    let mut journal = Journal::initialize(config.clone()).expect("initialize precheck cell");

    let first = request(1, content_max());
    let first_client = first.client_message_id;
    match journal.admit(first).expect("first admission") {
        AdmitOutcome::Accepted(admission) => {
            println!(
                "CELL_FIRST,seq={},server={:02x?},fingerprint_prefix={:02x?}",
                admission.admission_seq,
                &admission.server_message_id[..4],
                &admission.payload_fingerprint[..4]
            );
        }
        AdmitOutcome::Duplicate(_) => panic!("first admission was a duplicate"),
    }

    let reserve = config.disk_reserve_bytes + config.admission_overshoot_bytes;
    let target_free = reserve.saturating_sub(64 * KIB);
    let ballast = Ballast::fill(&case.path, &db, target_free, cell.tmpfs_mib * MIB)
        .expect("fill bounded ballast");
    let free = free_disk_bytes(&db).expect("free after ballast");
    assert!(free > 0, "the ballast must leave a positive free space");
    assert!(
        free < reserve + 16_896,
        "ballast did not reach the reserve boundary: free={free} reserve={reserve}"
    );

    let next_before_refusal = journal.meta().next_admission_seq;
    let second = request(2, content_max());
    let second_client = second.client_message_id;
    let error = journal
        .admit(second)
        .expect_err("the pre-check must refuse before ENOSPC");
    match &error {
        JournalError::StoragePressure {
            free_bytes,
            reserve_bytes,
            incoming_bytes,
        } => {
            assert!(*free_bytes > 0, "the pre-check saw zero free, not positive");
            assert!(
                *free_bytes < reserve_bytes.saturating_add(*incoming_bytes),
                "StoragePressure fields are inconsistent: {error:?}"
            );
            println!(
                "CELL_PRECHECK,kind=StoragePressure,free={free_bytes},reserve={reserve_bytes},incoming={incoming_bytes}"
            );
        }
        other => panic!("expected StoragePressure, got {other:?}"),
    }
    let refused_diag = journal.diagnostic().expect("diagnostic");
    assert_eq!(refused_diag.identity_rows, 1);
    assert_eq!(
        journal.meta().next_admission_seq,
        next_before_refusal,
        "the refused pre-check advanced the in-memory sequence"
    );
    assert_eq!(
        refused_diag.meta_next_admission_seq, next_before_refusal,
        "the refused pre-check advanced the durable sequence"
    );
    assert!(
        journal
            .lookup_scope(
                &project_id(),
                &sender_id(),
                KIND_DIRECT,
                &destination_id(),
                &second_client
            )
            .expect("lookup refused")
            .is_none(),
        "the refused pre-check created an identity"
    );

    drop(ballast);
    let free = free_disk_bytes(&db).expect("free after ballast removal");
    println!("CELL_PRECHECK_RELEASED,free={free}");
    let third = request(2, content_max());
    match journal.admit(third).expect("retry after space resumes") {
        AdmitOutcome::Accepted(admission) => {
            assert_eq!(admission.admission_seq, next_before_refusal);
        }
        AdmitOutcome::Duplicate(_) => panic!("retry after release was a duplicate"),
    }
    assert_eq!(
        journal.meta().next_admission_seq,
        next_before_refusal + 1,
        "the resumed admission did not advance the sequence exactly once"
    );
    println!(
        "CELL_TRUE_RESUME,test=precheck,before={next_before_refusal},after={}",
        journal.meta().next_admission_seq
    );
    assert_eq!(journal.diagnostic().expect("diagnostic").identity_rows, 2);

    let close = journal.close_with_report().expect("close precheck cell");
    println!(
        "CELL_CLOSE,test=precheck,checkpoint_worker=absent,checkpoint_stats=unavailable,shutdown_ns={}",
        close.shutdown_ns
    );

    // Reopen is discovery only; the resumed admission already happened above.
    let reopened = Journal::open_existing(config).expect("reopen precheck cell");
    let reopened_diag = reopened.diagnostic().expect("diagnostic");
    assert_eq!(reopened_diag.identity_rows, 2);
    assert_eq!(
        reopened_diag.meta_next_admission_seq,
        next_before_refusal + 1
    );
    assert_eq!(reopened.meta().next_admission_seq, next_before_refusal + 1);
    assert_eq!(reopened.quick_check().expect("quick check"), "ok");
    for (client, seq) in [(&first_client, 1i64), (&second_client, next_before_refusal)] {
        let lookup = reopened
            .lookup_scope(
                &project_id(),
                &sender_id(),
                KIND_DIRECT,
                &destination_id(),
                client,
            )
            .expect("reopen lookup")
            .expect("accepted key must resolve");
        assert_eq!(lookup.admission_seq, seq);
    }
    println!(
        "CELL_REOPEN_DISCOVERY,test=precheck,identities={},next_admission_seq={}",
        reopened_diag.identity_rows, reopened_diag.meta_next_admission_seq
    );
    reopened.close().expect("reopen close");
}

/// A genuine ENOSPC after a passing storage check, inside the un-checked
/// window. The journal is allowed to sample storage only every 256 admissions;
/// the ballast consumes the space after the first check. The next commit must
/// fail typed, leave no partial identity, and the committed row must remain
/// recoverable and retryable.
#[test]
#[ignore = "bounded reserve cell; run scripts/run-reserve-cell.sh"]
fn cell_enospc_after_check_leaves_no_partial_identity() {
    let cell = CellRoot::from_env();
    let case = cell.fresh_case("window-enospc");
    let db = case.path.join("journal.db");
    let mut config = cell_config(&db, false);
    config.disk_reserve_bytes = MIB;
    config.admission_overshoot_bytes = 512 * KIB;
    config.completion_reserve_bytes = 2 * MIB;
    config.storage_check_interval = 256;

    cell.assert_case_on_cell(&db);
    let mut journal = Journal::initialize(config.clone()).expect("initialize window cell");

    let first = request(1, content_max());
    let first_client = first.client_message_id;
    let first = match journal.admit(first).expect("first admission") {
        AdmitOutcome::Accepted(admission) => admission,
        AdmitOutcome::Duplicate(_) => panic!("first admission was a duplicate"),
    };
    println!(
        "CELL_FIRST,seq={},server={:02x?},fingerprint_prefix={:02x?}",
        first.admission_seq,
        &first.server_message_id[..4],
        &first.payload_fingerprint[..4]
    );
    let next_before_failure = journal.meta().next_admission_seq;

    let ballast = Ballast::fill(&case.path, &db, 4 * KIB, cell.tmpfs_mib * MIB)
        .expect("fill bounded ballast");
    println!(
        "CELL_WINDOW,state=after_ballast,free={}",
        free_disk_bytes(&db).unwrap_or(0)
    );

    let mut extra: Vec<(Admission, [u8; 16])> = Vec::new();
    let mut failure: Option<(u64, [u8; 16], JournalError)> = None;
    let content = content_max();
    for index in 2..=200u64 {
        let request = request(index, content.clone());
        let client = request.client_message_id;
        match journal.admit(request) {
            Ok(AdmitOutcome::Accepted(admission)) => extra.push((admission, client)),
            Ok(AdmitOutcome::Duplicate(_)) => panic!("unexpected duplicate in un-checked window"),
            Err(error)
                if matches!(
                    &error,
                    JournalError::DiskFull(_) | JournalError::StorageIo(_)
                ) =>
            {
                failure = Some((index, client, error));
                break;
            }
            Err(error) => panic!("unexpected un-checked-window error: {error:?}"),
        }
    }

    let expected_identities = 1 + extra.len() as i64;
    let next_before_attempt = next_before_failure + extra.len() as i64;
    assert_eq!(
        journal.diagnostic().expect("diagnostic").identity_rows,
        expected_identities,
        "a failed commit created a partial identity"
    );

    let Some((failed_index, failed_client, error)) = failure else {
        panic!(
            "CELL_UNSUPPORTED: no ENOSPC after 200 un-checked admissions; this cell requires the fault to be observed"
        );
    };

    println!(
        "CELL_ENOSPC,index={},kind={},error={:?}",
        failed_index,
        pause_kind(&error),
        error
    );
    assert!(
        matches!(
            &error,
            JournalError::DiskFull(_) | JournalError::StorageIo(_)
        ),
        "unexpected failure kind: {error:?}"
    );
    let failed_diag = journal.diagnostic().expect("diagnostic");
    assert_eq!(failed_diag.identity_rows, expected_identities);
    assert_eq!(
        journal.meta().next_admission_seq,
        next_before_attempt,
        "a failed admission advanced the in-memory sequence"
    );
    assert_eq!(
        failed_diag.meta_next_admission_seq, next_before_attempt,
        "a failed admission advanced the durable sequence"
    );
    assert!(
        journal
            .lookup_scope(
                &project_id(),
                &sender_id(),
                KIND_DIRECT,
                &destination_id(),
                &failed_client
            )
            .expect("lookup failed key")
            .is_none(),
        "the failed commit left a partial identity"
    );
    assert_eq!(
        journal.quick_check().expect("quick check after ENOSPC"),
        "ok"
    );

    // Space resumes; the exact same key must now commit once. This is a true
    // resumed admission in the same process, not reopen discovery.
    drop(ballast);
    let retry = request(failed_index, content_max());
    let retried = match journal.admit(retry).expect("retry after ENOSPC") {
        AdmitOutcome::Accepted(admission) => admission,
        AdmitOutcome::Duplicate(_) => panic!("retry after ENOSPC resolved as a duplicate"),
    };
    assert_eq!(
        journal.diagnostic().expect("diagnostic").identity_rows,
        expected_identities + 1
    );
    assert_eq!(
        journal.meta().next_admission_seq,
        next_before_attempt + 1,
        "the resumed admission did not advance the sequence exactly once"
    );
    println!(
        "CELL_TRUE_RESUME,test=window-enospc,before={next_before_attempt},after={}",
        journal.meta().next_admission_seq
    );
    extra.push((retried, failed_client));

    let all: Vec<(Admission, [u8; 16])> = std::iter::once((first, first_client))
        .chain(extra.into_iter())
        .collect();

    let close = journal.close_with_report().expect("close window cell");
    println!(
        "CELL_CLOSE,test=window-enospc,checkpoint_worker=absent,checkpoint_stats=unavailable,shutdown_ns={}",
        close.shutdown_ns
    );

    // Reopen is discovery only; the resumed admission already happened above.
    let reopened = Journal::open_existing(config).expect("reopen window cell");
    let diagnostic = reopened.diagnostic().expect("reopen diagnostic");
    assert_eq!(diagnostic.identity_rows, all.len() as i64);
    assert_eq!(diagnostic.incomplete_rows, all.len() as i64);
    assert_eq!(
        diagnostic.meta_next_admission_seq,
        next_before_attempt + 1,
        "reopen advanced the admission sequence"
    );
    assert_eq!(reopened.meta().next_admission_seq, next_before_attempt + 1);
    assert_eq!(reopened.quick_check().expect("reopen quick check"), "ok");
    for (admission, client) in &all {
        let scope = reopened
            .lookup_scope(
                &project_id(),
                &sender_id(),
                KIND_DIRECT,
                &destination_id(),
                client,
            )
            .expect("reopen lookup")
            .expect("committed key must resolve");
        assert_eq!(scope.admission_seq, admission.admission_seq);
        assert_eq!(scope.server_message_id, admission.server_message_id);
        assert_eq!(scope.payload_fingerprint, admission.payload_fingerprint);
    }
    println!(
        "CELL_REOPEN_DISCOVERY,test=window-enospc,identities={},next_admission_seq={},incomplete={}",
        diagnostic.identity_rows, diagnostic.meta_next_admission_seq, diagnostic.incomplete_rows
    );
    println!(
        "CELL_RESULT,test=window-enospc,committed={},failure={},recovered={},resume=true,reopen=discovery",
        all.len(),
        pause_kind(&error),
        all.len()
    );
    reopened.close().expect("reopen close");
}

/// Retained identity after payload reclaim, with the minimum valid payload.
/// The batch size is eight rows, not one; the printed DB delta is an observed
/// batch delta and is not promoted to a per-identity bound.
#[test]
#[ignore = "bounded reserve cell; run scripts/run-reserve-cell.sh"]
fn cell_min_payload_retained_identity_after_reclaim() {
    let cell = CellRoot::from_env();
    let case = cell.fresh_case("min-payload");
    let db = case.path.join("journal.db");
    let mut config = cell_config(&db, false);
    config.disk_reserve_bytes = 4 * MIB;
    config.admission_overshoot_bytes = MIB;
    config.completion_reserve_bytes = 2 * MIB;
    config.storage_check_interval = 1;

    cell.assert_case_on_cell(&db);
    let mut journal = Journal::initialize(config.clone()).expect("initialize min-payload cell");

    let before = snapshot(&db, "empty");
    let mut accepted: Vec<(Admission, [u8; 16])> = Vec::new();
    for index in 1..=8u64 {
        let request = request(index, content_min());
        let client = request.client_message_id;
        match journal.admit(request).expect("min-payload admission") {
            AdmitOutcome::Accepted(admission) => accepted.push((admission, client)),
            AdmitOutcome::Duplicate(_) => panic!("unexpected duplicate"),
        }
    }
    let admitted = snapshot(&db, "admitted-min-payload");
    print_delta(&before, &admitted);

    let bindings: Vec<SettleBinding> = accepted.iter().map(|(a, _)| binding(a)).collect();
    assert_eq!(
        journal
            .mark_persisted(&bindings)
            .expect("min-payload persisted")
            .transitioned,
        accepted.len()
    );
    journal
        .simulate_publish_admissions(&bindings)
        .expect("min-payload published");
    while journal.reclaim().expect("min-payload reclaim") != 0 {}
    let reclaimed = snapshot(&db, "reclaimed-min-payload");
    print_delta(&admitted, &reclaimed);

    let diagnostic = journal.diagnostic().expect("min-payload diagnostic");
    assert_eq!(diagnostic.identity_rows, accepted.len() as i64);
    assert_eq!(diagnostic.pending_rows, accepted.len() as i64);
    assert_eq!(diagnostic.incomplete_rows, 0);
    assert_eq!(diagnostic.retained_envelope_records, 0);
    assert_eq!(journal.pending_incomplete().expect("pending incomplete"), 0);
    assert_eq!(journal.quick_check().expect("quick check"), "ok");
    println!(
        "CELL_MIN_PAYLOAD,admitted_db_file_bytes={},reclaimed_db_file_bytes={},db_file_delta={},identities={},pending={},retained_envelope_records={}",
        admitted.db_file_bytes,
        reclaimed.db_file_bytes,
        signed_delta(admitted.db_file_bytes, reclaimed.db_file_bytes),
        diagnostic.identity_rows,
        diagnostic.pending_rows,
        diagnostic.retained_envelope_records
    );

    let close = journal.close_with_report().expect("close min-payload cell");
    println!(
        "CELL_CLOSE,test=min-payload,checkpoint_worker=absent,checkpoint_stats=unavailable,shutdown_ns={}",
        close.shutdown_ns
    );
    let reopened = Journal::open_existing(config).expect("reopen min-payload cell");
    let reopened_diag = reopened.diagnostic().expect("reopen diagnostic");
    assert_eq!(reopened_diag.identity_rows, accepted.len() as i64);
    assert_eq!(reopened_diag.meta_next_admission_seq, 9);
    assert_eq!(reopened.meta().next_admission_seq, 9);
    assert_eq!(reopened.quick_check().expect("reopen quick check"), "ok");
    for (admission, client) in &accepted {
        let scope = reopened
            .lookup_scope(
                &project_id(),
                &sender_id(),
                KIND_DIRECT,
                &destination_id(),
                client,
            )
            .expect("reopen lookup")
            .expect("retained identity must resolve after payload reclaim");
        assert_eq!(scope.server_message_id, admission.server_message_id);
        assert_eq!(scope.payload_fingerprint, admission.payload_fingerprint);
    }
    println!(
        "CELL_REOPEN_DISCOVERY,test=min-payload,identities={},next_admission_seq={}",
        reopened_diag.identity_rows, reopened_diag.meta_next_admission_seq
    );
    reopened.close().expect("reopen close");
}

/// Checkpoint growth is measured separately from admission. The worker is on;
/// the cell records peaks and event fields but asserts no reserve threshold.
#[test]
#[ignore = "bounded reserve cell; run scripts/run-reserve-cell.sh"]
fn cell_checkpoint_growth_is_observed() {
    let cell = CellRoot::from_env();
    let case = cell.fresh_case("checkpoint");
    let db = case.path.join("journal.db");
    let mut config = cell_config(&db, true);
    config.disk_reserve_bytes = 8 * MIB;
    config.admission_overshoot_bytes = MIB;
    config.completion_reserve_bytes = 2 * MIB;
    config.storage_check_interval = 4;
    config.checkpoint.backlog_interval = Duration::from_millis(20);
    config.checkpoint.idle_interval = Duration::from_millis(20);
    config.checkpoint.event_capacity = 4_096;

    cell.assert_case_on_cell(&db);
    let mut journal = Journal::initialize(config.clone()).expect("initialize checkpoint cell");

    let content = content_max();
    for index in 1..=64u64 {
        match journal.admit(request(index, content.clone())) {
            Ok(AdmitOutcome::Accepted(_)) => {}
            Ok(AdmitOutcome::Duplicate(_)) => panic!("unexpected duplicate"),
            Err(error) => panic!("unexpected admission error: {error:?}"),
        }
        if index % 4 == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    std::thread::sleep(Duration::from_millis(300));

    let stats = journal.checkpoint_stats();
    println!(
        "CELL_CHECKPOINT,checkpoint_worker=present,passes={},work_passes={},passive={},restart={},truncate={},busy={},stalled={},escalations={},frames_backfilled={},max_db_file_bytes={},max_wal_file_bytes={},max_total_file_bytes={},min_free_bytes={},last_log_frames={},last_done_frames={},last_backlog_bytes={}",
        stats.passes,
        stats.work_passes,
        stats.passive,
        stats.restart,
        stats.truncate,
        stats.busy,
        stats.stalled,
        stats.escalations,
        stats.frames_checkpointed,
        stats.max_db_bytes,
        stats.max_wal_bytes,
        stats.max_total_bytes,
        stats.min_free_bytes,
        stats.last_log_frames,
        stats.last_done_frames,
        stats.last_backlog_bytes
    );
    assert!(stats.passes > 0, "the checkpoint worker never ran");
    assert!(stats.max_db_bytes > 0, "no DB bytes observed");
    assert!(stats.max_wal_bytes > 0, "no WAL bytes observed");
    assert!(
        stats.max_total_bytes <= cell.tmpfs_mib * MIB,
        "checkpoint total exceeded the bounded tmpfs: {} > {}",
        stats.max_total_bytes,
        cell.tmpfs_mib * MIB
    );
    assert!(
        stats.min_free_bytes > 0,
        "checkpoint observed zero free bytes"
    );

    let events = journal.drain_checkpoint_events();
    assert!(!events.is_empty(), "no checkpoint events retained");
    for event in &events {
        println!(
            "CELL_CHECKPOINT_EVENT,mode={},busy={},log_frames={},done_frames={},backlog_bytes={},wal_file_before={},wal_file_after={},free_bytes_after={},free_known={},reset_attempts={},reset_ok={},reset_busy={},truncate_attempts={},truncate_ok={},truncate_busy={},physical_pressure={}",
            event.mode,
            event.busy,
            event.log_frames,
            event.checkpointed_frames,
            event.backlog_bytes,
            event.pre_wal_bytes,
            event.wal_bytes_after,
            event.free_bytes_after,
            event.free_known,
            event.reset_attempts,
            event.reset_ok,
            event.reset_busy,
            event.truncate_attempts,
            event.truncate_ok,
            event.truncate_busy,
            event.physical_pressure
        );
    }

    let close = journal.close_with_report().expect("close checkpoint cell");
    println!(
        "CELL_CLOSE,test=checkpoint,checkpoint_worker=present,shutdown_ns={},passes={},max_db_file_bytes={},max_wal_file_bytes={},max_total_file_bytes={},min_free_bytes={}",
        close.shutdown_ns,
        close.checkpoint.passes,
        close.checkpoint.max_db_bytes,
        close.checkpoint.max_wal_bytes,
        close.checkpoint.max_total_bytes,
        close.checkpoint.min_free_bytes
    );
    println!(
        "CELL_RESULT,test=checkpoint,events={},max_total_file_bytes={},min_free_bytes={}",
        events.len(),
        stats.max_total_bytes,
        stats.min_free_bytes
    );
}
