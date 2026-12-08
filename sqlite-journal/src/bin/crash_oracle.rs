//! External SIGKILL oracle for the SQLite journal (evidence harness).
//!
//! This is deliberately a parent process with a durable, append-only oracle log
//! and a child process that only admits and reports. The parent:
//! * persists every child record with an explicit schema and `sync_data`;
//! * proves the child reached readiness and that SIGKILL actually terminated
//!   it (exit status `SIGKILL`, not a normal/error exit);
//! * reopens the *existing* journal with `Journal::open_existing` (never
//!   creating a fresh authority) and audits the persisted log, never merely the
//!   parent's memory;
//! * compares the actual recovered payload bytes, canonical UUID, exact scope,
//!   stream sequence, canonical timestamp and fingerprint;
//! * records persisted and published completion milestones independently;
//! * intentionally reuses the same journal across repeated kills in a chain;
//! * labels randomized kills `boundary-random`, and reports exact-boundary
//!   coverage as incomplete because the core exposes no deterministic fault
//!   hooks yet. It never invents exact coverage.
//!
//! The unconditional TRUNCATE hammer and reserve-0 runs are separate stress
//! cells. They are labelled and must not be cited as evidence for the normal
//! checkpoint policy.

#![allow(dead_code)]
#![allow(clippy::too_many_arguments)]

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use sqlite_journal::config::{CheckpointPolicy, JournalConfig};
use sqlite_journal::journal::{AdmitOutcome, Journal, JournalError, sleep_retry};
use sqlite_journal::workload::{
    WorkloadConfig, conflicting_request_with, request_for_with, splitmix64,
};

const ORACLE_SCHEMA: u32 = 2;
const HARNESS_VERSION: &str = "sqlite-journal-crash-oracle/3";
const MAX_DISCOVERY_DEFAULT: u64 = 200_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReclaimMode {
    None,
    Simulator,
}

impl ReclaimMode {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "none" => Some(Self::None),
            "simulator" => Some(Self::Simulator),
            _ => None,
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Simulator => "simulator",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompletionMode {
    None,
    Persisted,
    Published,
}

impl CompletionMode {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "none" => Some(Self::None),
            "persisted" => Some(Self::Persisted),
            "published" => Some(Self::Published),
            _ => None,
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Persisted => "persisted",
            Self::Published => "published",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Boundary {
    Random,
    Count,
    Exact,
}

impl Boundary {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "random" => Some(Self::Random),
            "count" => Some(Self::Count),
            "exact" => Some(Self::Exact),
            _ => None,
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::Random => "boundary-random",
            Self::Count => "boundary-count",
            Self::Exact => "boundary-exact",
        }
    }
}

struct Args {
    runs: u64,
    restarts: u64,
    seed: u64,
    out_dir: Option<PathBuf>,
    child: bool,
    directory: Option<PathBuf>,
    expect_existing: bool,
    start_index: u64,
    replay_index: Option<u64>,
    hammer: bool,
    stress_reserve0: bool,
    reclaim: ReclaimMode,
    completion: CompletionMode,
    completion_batch: usize,
    kill_after_acks: u64,
    kill_after_dones: Option<u64>,
    kill_delay_min_ms: u64,
    kill_delay_max_ms: u64,
    ready_timeout_s: u64,
    ack_timeout_s: u64,
    kill_timeout_s: u64,
    min_acks: u64,
    max_admits: u64,
    max_discovery: u64,
    max_storage_mb: u64,
    max_identities: u64,
    boundary: Boundary,
    prereg: Option<PathBuf>,
    acceptance: bool,
    print_provenance: bool,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            runs: 3,
            restarts: 3,
            seed: 3,
            out_dir: None,
            child: false,
            directory: None,
            expect_existing: false,
            start_index: 0,
            replay_index: None,
            hammer: false,
            stress_reserve0: false,
            reclaim: ReclaimMode::None,
            completion: CompletionMode::Published,
            completion_batch: 4,
            kill_after_acks: 32,
            kill_after_dones: None,
            kill_delay_min_ms: 1,
            kill_delay_max_ms: 80,
            ready_timeout_s: 10,
            ack_timeout_s: 15,
            kill_timeout_s: 10,
            min_acks: 1,
            max_admits: 1_000_000,
            max_discovery: MAX_DISCOVERY_DEFAULT,
            max_storage_mb: 8_192,
            max_identities: 3_000_000,
            boundary: Boundary::Random,
            prereg: None,
            acceptance: false,
            print_provenance: false,
        }
    }
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args::default();
    let mut iter = std::env::args().skip(1);
    while let Some(flag) = iter.next() {
        let mut value = || iter.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--runs" => args.runs = value()?.parse().map_err(|_| "bad --runs")?,
            "--restarts" => args.restarts = value()?.parse().map_err(|_| "bad --restarts")?,
            "--seed" => args.seed = value()?.parse().map_err(|_| "bad --seed")?,
            "--out-dir" => args.out_dir = Some(PathBuf::from(value()?)),
            "--child" => args.child = true,
            "--dir" => args.directory = Some(PathBuf::from(value()?)),
            "--expect-existing" => args.expect_existing = true,
            "--start-index" => {
                args.start_index = value()?.parse().map_err(|_| "bad --start-index")?
            }
            "--replay-index" => {
                args.replay_index = Some(value()?.parse().map_err(|_| "bad --replay-index")?)
            }
            "--checkpoint-hammer" => args.hammer = true,
            "--stress-reserve0" => args.stress_reserve0 = true,
            "--reclaim" => {
                args.reclaim =
                    ReclaimMode::parse(&value()?).ok_or_else(|| "bad --reclaim".to_string())?
            }
            "--completion" => {
                args.completion = CompletionMode::parse(&value()?)
                    .ok_or_else(|| "bad --completion".to_string())?
            }
            "--completion-batch" => {
                args.completion_batch = value()?.parse().map_err(|_| "bad --completion-batch")?
            }
            "--kill-after-acks" => {
                args.kill_after_acks = value()?.parse().map_err(|_| "bad --kill-after-acks")?
            }
            "--kill-after-dones" => {
                args.kill_after_dones =
                    Some(value()?.parse().map_err(|_| "bad --kill-after-dones")?)
            }
            "--kill-delay-min-ms" => {
                args.kill_delay_min_ms = value()?.parse().map_err(|_| "bad --kill-delay-min-ms")?
            }
            "--kill-delay-max-ms" => {
                args.kill_delay_max_ms = value()?.parse().map_err(|_| "bad --kill-delay-max-ms")?
            }
            "--ready-timeout-s" => {
                args.ready_timeout_s = value()?.parse().map_err(|_| "bad --ready-timeout-s")?
            }
            "--ack-timeout-s" => {
                args.ack_timeout_s = value()?.parse().map_err(|_| "bad --ack-timeout-s")?
            }
            "--kill-timeout-s" => {
                args.kill_timeout_s = value()?.parse().map_err(|_| "bad --kill-timeout-s")?
            }
            "--min-acks" => args.min_acks = value()?.parse().map_err(|_| "bad --min-acks")?,
            "--max-admits" => args.max_admits = value()?.parse().map_err(|_| "bad --max-admits")?,
            "--max-discovery" => {
                args.max_discovery = value()?.parse().map_err(|_| "bad --max-discovery")?
            }
            "--max-storage-mb" => {
                args.max_storage_mb = value()?.parse().map_err(|_| "bad --max-storage-mb")?
            }
            "--max-identities" => {
                args.max_identities = value()?.parse().map_err(|_| "bad --max-identities")?
            }
            "--boundary" => {
                args.boundary =
                    Boundary::parse(&value()?).ok_or_else(|| "bad --boundary".to_string())?
            }
            "--prereg" => args.prereg = Some(PathBuf::from(value()?)),
            "--acceptance" => args.acceptance = true,
            "--print-provenance" => args.print_provenance = true,
            other => return Err(format!("unknown flag {other}")),
        }
    }
    if args.restarts == 0 {
        return Err("--restarts must be >= 1".into());
    }
    Ok(args)
}

fn main() {
    let args = match parse_args() {
        Ok(args) => args,
        Err(error) => {
            eprintln!("crash_oracle: {error}");
            std::process::exit(2);
        }
    };
    if args.print_provenance {
        let repo = repo_root();
        let hashes = source_hashes(&repo);
        println!(
            "{{\"harness_version\":{},\"source_manifest_sha256\":{},\"binary_sha256\":{},\"sqlite_source_id\":{},\"sqlite_version\":{},\"sqlite_version_number\":{}}}",
            json_string(HARNESS_VERSION),
            json_string(&source_manifest_digest(&hashes)),
            json_string(&sha256_file(&std::env::current_exe().unwrap_or_default())),
            json_string(&sqlite_source_id()),
            json_string(rusqlite::version()),
            rusqlite::version_number(),
        );
        return;
    }
    let code = if args.child {
        child_main(&args)
    } else {
        parent_main(&args)
    };
    std::process::exit(code);
}

// ---------------------------------------------------------------------------
// child process
// ---------------------------------------------------------------------------

fn journal_config(args: &Args, db_path: &Path, start_checkpoint: bool) -> JournalConfig {
    let mut config = JournalConfig::new(db_path, [0x44; 16], 9);
    config.start_checkpoint = start_checkpoint;
    config.max_storage_bytes = args.max_storage_mb.saturating_mul(1024 * 1024);
    config.max_identities = args.max_identities;
    if args.stress_reserve0 {
        // Explicit stress condition only. Never cite this as normal policy.
        config.disk_reserve_bytes = 0;
    } else {
        config.disk_reserve_bytes = 528 * 1024 * 1024;
    }
    config.storage_check_interval = 256;
    config.writer_busy_timeout_ms = 50;
    config.checkpoint_busy_timeout_ms = 100;
    config.checkpoint = CheckpointPolicy::default();
    config
}

fn child_main(args: &Args) -> i32 {
    let directory = match &args.directory {
        Some(directory) => directory.clone(),
        None => {
            eprintln!("CHILD-ERROR missing --dir");
            return 70;
        }
    };
    let db_path = directory.join("journal.db");
    if args.expect_existing && (!db_path.exists() || file_size(&db_path) == 0) {
        eprintln!("CHILD-ERROR expected-existing database is missing or empty");
        return 70;
    }
    let mut journal = match if args.expect_existing {
        Journal::open_existing(journal_config(args, &db_path, true))
    } else {
        Journal::initialize(journal_config(args, &db_path, true))
    } {
        Ok(journal) => journal,
        Err(error) => {
            eprintln!("CHILD-ERROR open: {error:?}");
            return 70;
        }
    };
    if args.expect_existing && journal.open_report().created {
        eprintln!("CHILD-ERROR reopen created a fresh database");
        return 70;
    }

    if args.hammer {
        let path = db_path.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let _hammer = thread::spawn(move || {
            let Ok(connection) = Connection::open(&path) else {
                return;
            };
            let _ = connection.busy_timeout(Duration::from_millis(50));
            while !worker_stop.load(Ordering::SeqCst) {
                let _ = connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    let _: i64 = row.get(0)?;
                    Ok(())
                });
                thread::sleep(Duration::from_millis(2));
            }
        });
        // The hammer must not be dropped early; leak the join handle until the
        // child is killed (process exit reclaims it).
        std::mem::forget(_hammer);
    }

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let wall = now_ms();
    if writeln!(
        out,
        "READY {} {} {} {}",
        std::process::id(),
        ORACLE_SCHEMA,
        args.start_index,
        wall
    )
    .is_err()
    {
        return 70;
    }
    let _ = out.flush();

    if !recover_completion(&mut journal, &mut out, args) {
        return 70;
    }

    let mut index = args.start_index;
    let mut pending: Vec<(i64, [u8; 16], [u8; 32])> = Vec::new();
    let mut admitted = 0u64;

    if let Some(replay) = args.replay_index
        && !replay_check(&mut journal, &mut out, replay, args.seed)
    {
        return 70;
    }

    while admitted < args.max_admits {
        let request = request_for_with(index, &workload(args));
        let mut attempt = 0u32;
        let outcome = loop {
            match journal.admit(request.clone()) {
                Err(JournalError::Busy) if attempt < 2 => {
                    attempt += 1;
                    sleep_retry(attempt);
                }
                other => break other,
            }
        };
        match outcome {
            Ok(AdmitOutcome::Accepted(admission)) => {
                if !write_ack(&mut out, index, &admission, &request) {
                    return 70;
                }
                pending.push((
                    admission.admission_seq,
                    admission.server_message_id,
                    admission.payload_fingerprint,
                ));
                admitted += 1;
            }
            Ok(AdmitOutcome::Duplicate(admission)) => {
                if !write_dup(&mut out, index, &admission) {
                    return 70;
                }
                // A committed-but-unacked row may be replayed after restart.
                // It is already known; do not count it as new work.
            }
            Err(error) => {
                eprintln!("CHILD-ERROR admit {index}: {error:?}");
                let _ = writeln!(out, "ERROR 70 admit {error:?}");
                let _ = out.flush();
                return 70;
            }
        }
        if !pending.is_empty()
            && pending.len() >= args.completion_batch
            && !settle_pending(&mut journal, &mut out, &mut pending, args)
        {
            return 70;
        }
        index = index.saturating_add(1);
    }
    if !settle_pending(&mut journal, &mut out, &mut pending, args) {
        return 70;
    }
    0
}

fn recover_completion(journal: &mut Journal, out: &mut impl Write, args: &Args) -> bool {
    if args.completion == CompletionMode::None {
        return true;
    }
    // A restart must be able to finish earlier work before it can publish a
    // contiguous stream prefix. This is completion recovery, not a new admit.
    let mut after = 0i64;
    loop {
        let page = match journal.pending_page(after, 1_024) {
            Ok(page) => page,
            Err(error) => {
                eprintln!("CHILD-ERROR completion recovery page: {error:?}");
                return false;
            }
        };
        if page.rows.is_empty() {
            break;
        }
        let mut admitted = Vec::new();
        let mut persisted = Vec::new();
        for row in &page.rows {
            match row.state {
                1 => admitted.push((
                    row.admission_seq,
                    row.server_message_id,
                    row.payload_fingerprint,
                )),
                2 => persisted.push((
                    row.admission_seq,
                    row.server_message_id,
                    row.payload_fingerprint,
                )),
                _ => {}
            }
        }
        for chunk in admitted.chunks(1_024) {
            if let Err(error) = journal.mark_persisted(chunk) {
                eprintln!("CHILD-ERROR completion recovery persisted: {error:?}");
                return false;
            }
            for target in chunk {
                if writeln!(
                    out,
                    "PERSISTED {} {} {} {}",
                    target.0,
                    hex(&target.1),
                    hex(&target.2),
                    now_ms()
                )
                .is_err()
                {
                    return false;
                }
            }
            persisted.extend_from_slice(chunk);
        }
        if args.completion == CompletionMode::Published {
            for chunk in persisted.chunks(1_024) {
                if let Err(error) = journal.simulate_publish_admissions(chunk) {
                    eprintln!("CHILD-ERROR completion recovery published: {error:?}");
                    return false;
                }
                for target in chunk {
                    if writeln!(
                        out,
                        "DONE {} {} {} {}",
                        target.0,
                        hex(&target.1),
                        hex(&target.2),
                        now_ms()
                    )
                    .is_err()
                    {
                        return false;
                    }
                }
            }
        }
        let _ = out.flush();
        match page.next_after_seq {
            Some(next) => after = next,
            None => break,
        }
    }
    true
}

fn workload(args: &Args) -> WorkloadConfig {
    WorkloadConfig {
        seed: args.seed,
        ..WorkloadConfig::default()
    }
}

fn write_ack(
    out: &mut impl Write,
    index: u64,
    admission: &sqlite_journal::journal::Admission,
    request: &sqlite_journal::journal::AdmissionRequest,
) -> bool {
    let content_sha = sha256_hex(&request.content);
    let line = format!(
        "ACK {index} {} {} {} {} {} {} {} {}\n",
        admission.admission_seq,
        admission.stream_seq,
        admission.canonical_timestamp_ms,
        hex(&admission.server_message_id),
        hex(&admission.payload_fingerprint),
        request.content.len(),
        content_sha,
        now_ms(),
    );
    out.write_all(line.as_bytes()).is_ok() && out.flush().is_ok()
}

fn write_dup(
    out: &mut impl Write,
    index: u64,
    admission: &sqlite_journal::journal::Admission,
) -> bool {
    let line = format!(
        "DUP {index} {} {} {} {} {} {}\n",
        admission.admission_seq,
        admission.stream_seq,
        admission.canonical_timestamp_ms,
        hex(&admission.server_message_id),
        hex(&admission.payload_fingerprint),
        now_ms(),
    );
    out.write_all(line.as_bytes()).is_ok() && out.flush().is_ok()
}

fn settle_pending(
    journal: &mut Journal,
    out: &mut impl Write,
    pending: &mut Vec<(i64, [u8; 16], [u8; 32])>,
    args: &Args,
) -> bool {
    if pending.is_empty() || args.completion == CompletionMode::None {
        pending.clear();
        return true;
    }
    let batch = std::mem::take(pending);
    if args.completion == CompletionMode::Persisted {
        match journal.mark_persisted(&batch) {
            Ok(_) => {
                for target in &batch {
                    if writeln!(
                        out,
                        "PERSISTED {} {} {} {}",
                        target.0,
                        hex(&target.1),
                        hex(&target.2),
                        now_ms()
                    )
                    .is_err()
                    {
                        return false;
                    }
                }
                let _ = out.flush();
                return true;
            }
            Err(error) => {
                eprintln!("CHILD-ERROR persisted settle: {error:?}");
                let _ = writeln!(out, "ERROR 70 persisted {error:?}");
                let _ = out.flush();
                return false;
            }
        }
    }
    if let Err(error) = journal.mark_persisted(&batch) {
        eprintln!("CHILD-ERROR persisted settle: {error:?}");
        let _ = writeln!(out, "ERROR 70 persisted {error:?}");
        let _ = out.flush();
        return false;
    }
    for target in &batch {
        if writeln!(
            out,
            "PERSISTED {} {} {} {}",
            target.0,
            hex(&target.1),
            hex(&target.2),
            now_ms()
        )
        .is_err()
        {
            return false;
        }
    }
    if let Err(error) = journal.simulate_publish_admissions(&batch) {
        eprintln!("CHILD-ERROR publish settle: {error:?}");
        let _ = writeln!(out, "ERROR 70 published {error:?}");
        let _ = out.flush();
        return false;
    }
    for target in &batch {
        if writeln!(
            out,
            "DONE {} {} {} {}",
            target.0,
            hex(&target.1),
            hex(&target.2),
            now_ms()
        )
        .is_err()
        {
            return false;
        }
    }
    if args.reclaim == ReclaimMode::Simulator {
        if writeln!(out, "RECLAIM_INTENT {} {}", batch.len(), now_ms()).is_err() {
            return false;
        }
        let _ = out.flush();
        match journal.reclaim() {
            Ok(count) => {
                if writeln!(out, "RECLAIM_BATCH {} {}", count, now_ms()).is_err() {
                    return false;
                }
            }
            Err(error) => {
                eprintln!("CHILD-ERROR reclaim: {error:?}");
                let _ = writeln!(out, "ERROR 70 reclaim {error:?}");
                let _ = out.flush();
                return false;
            }
        }
    }
    let _ = out.flush();
    true
}

fn replay_check(journal: &mut Journal, out: &mut impl Write, index: u64, seed: u64) -> bool {
    let config = WorkloadConfig {
        seed,
        ..WorkloadConfig::default()
    };
    let request = request_for_with(index, &config);
    match journal.admit(request.clone()) {
        Ok(AdmitOutcome::Duplicate(admission)) => {
            if writeln!(
                out,
                "RETRY {index} duplicate duplicate {} {} {}",
                admission.admission_seq,
                hex(&admission.server_message_id),
                now_ms()
            )
            .is_err()
            {
                return false;
            }
        }
        Ok(AdmitOutcome::Accepted(admission)) => {
            // The row was never committed before the kill. Recording this is
            // important: it is not the same as an idempotent duplicate.
            if writeln!(
                out,
                "RETRY {index} duplicate accepted {} {} {}",
                admission.admission_seq,
                hex(&admission.server_message_id),
                now_ms()
            )
            .is_err()
            {
                return false;
            }
        }
        Err(error) => {
            eprintln!("CHILD-ERROR replay duplicate: {error:?}");
            let _ = writeln!(out, "ERROR 70 replay-duplicate {error:?}");
            let _ = out.flush();
            return false;
        }
    }
    let conflicting = conflicting_request_with(index, &config);
    match journal.admit(conflicting) {
        Err(JournalError::Conflict { .. }) => {
            let existing = journal
                .lookup_scope(
                    &request.project_id,
                    &request.sender_id,
                    request.kind,
                    &request.destination_id,
                    &request.client_message_id,
                )
                .ok()
                .flatten();
            let (seq, server) = existing
                .map(|lookup| (lookup.admission_seq, lookup.server_message_id))
                .unwrap_or((0, [0u8; 16]));
            if writeln!(
                out,
                "RETRY {index} conflict ok {seq} {} {}",
                hex(&server),
                now_ms()
            )
            .is_err()
            {
                return false;
            }
        }
        other => {
            eprintln!("CHILD-ERROR replay conflict: {other:?}");
            let _ = writeln!(out, "ERROR 70 replay-conflict {other:?}");
            let _ = out.flush();
            return false;
        }
    }
    let _ = out.flush();
    true
}

// ---------------------------------------------------------------------------
// parent process
// ---------------------------------------------------------------------------

fn parent_main(args: &Args) -> i32 {
    let out_dir = args.out_dir.clone().unwrap_or_else(|| {
        repo_root()
            .join("sqlite-journal")
            .join("harness-data")
            .join(format!("crash-{}", Uuid::new_v4().simple()))
    });
    if out_dir.exists() {
        eprintln!(
            "crash_oracle: refusing to overwrite existing artifact directory {}",
            out_dir.display()
        );
        return 2;
    }
    if let Err(error) = fs::create_dir_all(&out_dir) {
        eprintln!("crash_oracle: out dir: {error}");
        return 2;
    }
    if args.acceptance && args.hammer {
        eprintln!("crash_oracle: checkpoint hammer is a stress cell, not acceptance evidence");
        return 2;
    }
    if args.acceptance && args.stress_reserve0 {
        eprintln!("crash_oracle: reserve-0 is a stress cell, not acceptance evidence");
        return 2;
    }
    let prereg = match args.prereg.as_ref() {
        Some(path) => match load_prereg(path) {
            Ok(prereg) => Some(prereg),
            Err(error) => {
                eprintln!("crash_oracle: prereg: {error}");
                return 2;
            }
        },
        None => None,
    };
    if args.acceptance {
        match &prereg {
            Some(prereg) if prereg.approved => {
                if !prereg.engineering_approved {
                    eprintln!("crash_oracle: lead engineering approval is not recorded");
                    return 2;
                }
                if args.restarts < prereg.min_restarts {
                    eprintln!(
                        "crash_oracle: restarts {} below preregistered {}",
                        args.restarts, prereg.min_restarts
                    );
                    return 2;
                }
                if args.min_acks < prereg.min_acks {
                    eprintln!(
                        "crash_oracle: min acks {} below preregistered {}",
                        args.min_acks, prereg.min_acks
                    );
                    return 2;
                }
                let current = source_manifest_digest(&source_hashes(&repo_root()));
                match &prereg.source_manifest_sha256 {
                    Some(expected) if expected == &current => {}
                    Some(expected) => {
                        eprintln!(
                            "crash_oracle: frozen source {expected} does not match current {current}"
                        );
                        return 2;
                    }
                    None => {
                        eprintln!("crash_oracle: prereg lacks source_manifest_sha256");
                        return 2;
                    }
                }
                let current_binary = sha256_file(&std::env::current_exe().unwrap_or_default());
                match &prereg.crash_oracle_binary_sha256 {
                    Some(expected) if expected == &current_binary => {}
                    Some(expected) => {
                        eprintln!(
                            "crash_oracle: frozen binary {expected} does not match current {current_binary}"
                        );
                        return 2;
                    }
                    None => {
                        eprintln!("crash_oracle: prereg lacks crash_oracle_binary_sha256");
                        return 2;
                    }
                }
            }
            Some(_) => {
                eprintln!("crash_oracle: prereg not approved");
                return 2;
            }
            None => {
                eprintln!("crash_oracle: acceptance requires --prereg");
                return 2;
            }
        }
    }

    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            eprintln!("crash_oracle: current_exe: {error}");
            return 2;
        }
    };
    let source_hashes = source_hashes(&repo_root());
    let manifest = format!(
        "{{\"harness_version\":{},\"generated_at_ms\":{},\"source_manifest_sha256\":{},\"binary_sha256\":{},\"source_files\":{},\"prereg_sha256\":{},\"prereg\":{},\"hammer\":{},\"stress_reserve0\":{},\"reclaim\":{},\"completion\":{},\"runs\":{},\"restarts\":{},\"seed\":{},\"boundary\":{},\"exact_boundary_available\":false,\"checkpoint_hammer_label\":\"wal_reset_stress_not_production_policy\",\"completion_proof\":\"mark_persisted_then_simulate_publish_admissions\"}}",
        json_string(HARNESS_VERSION),
        now_ms(),
        json_string(&source_manifest_digest(&source_hashes)),
        json_string(&sha256_file(&exe)),
        source_hashes_json(&source_hashes),
        prereg
            .as_ref()
            .map(|prereg| json_string(&prereg.sha256))
            .unwrap_or_else(|| "null".to_string()),
        prereg
            .as_ref()
            .map(|prereg| json_string(&prereg.path.display().to_string()))
            .unwrap_or_else(|| "null".to_string()),
        args.hammer,
        args.stress_reserve0,
        json_string(args.reclaim.as_str()),
        json_string(args.completion.as_str()),
        args.runs,
        args.restarts,
        args.seed,
        json_string(args.boundary.as_str()),
    );
    let _ = fs::write(out_dir.join("manifest.json"), manifest);
    let mut total = Totals::default();
    let mut chain_summaries: Vec<String> = Vec::new();

    for chain in 0..args.runs {
        let chain_dir = out_dir.join(format!("chain-{chain:03}"));
        if let Err(error) = fs::create_dir_all(&chain_dir) {
            eprintln!("crash_oracle: chain dir: {error}");
            return 2;
        }
        let data_dir = chain_dir.join("data");
        if let Err(error) = fs::create_dir_all(&data_dir) {
            eprintln!("crash_oracle: data dir: {error}");
            return 2;
        }
        let mut next_start = 0u64;
        let mut last_acked: Option<u64> = None;
        let mut known_max_seq = 0i64;
        for restart in 0..args.restarts {
            let restart_dir = chain_dir.join(format!("restart-{restart:02}"));
            if let Err(error) = fs::create_dir_all(&restart_dir) {
                eprintln!("crash_oracle: restart dir: {error}");
                return 2;
            }
            let oracle_path = restart_dir.join("oracle.log");
            let audit = run_restart(
                args,
                &exe,
                &data_dir,
                &restart_dir,
                &oracle_path,
                restart,
                next_start,
                last_acked,
                known_max_seq,
                chain,
            );
            total.absorb(&audit);
            let _ = fs::write(
                restart_dir.join("audit.json"),
                audit.to_json(chain, restart),
            );
            known_max_seq = known_max_seq.max(audit.max_recovered_seq);
            if let Some(max_index) = audit.max_acked_index {
                next_start = max_index.saturating_add(1);
                last_acked = Some(max_index);
            } else {
                // No ack means the run is invalid; do not silently advance.
                next_start = next_start.max(args.start_index);
            }
        }
        chain_summaries.push(format!(
            "{{\"chain\":{chain},\"next_start\":{next_start},\"restarts\":{}}}",
            args.restarts
        ));
    }

    let boundary_exact_available = false;
    let status = if total.violations > 0 || total.failed_runs > 0 {
        "fail"
    } else if total.acks == 0 || total.proven_kills == 0 {
        "incomplete"
    } else if args.boundary == Boundary::Exact && !boundary_exact_available {
        "incomplete_boundary_exact"
    } else if args.hammer || args.stress_reserve0 {
        "stress_pass_not_policy_evidence"
    } else if args.acceptance {
        "pass"
    } else {
        "exploratory"
    };
    let exit_code = match status {
        "pass" | "stress_pass_not_policy_evidence" | "exploratory" => 0,
        "incomplete" | "incomplete_boundary_exact" => 2,
        _ => 1,
    };
    let summary = format!(
        "{{\"engine\":\"sqlite-journal\",\"harness_version\":{},\"status\":{},\"boundary_label\":{},\"exact_boundary_coverage\":{},\"boundary_exact_available\":{},\"hammer\":{},\"stress_reserve0\":{},\"reclaim\":{},\"completion\":{},\"runs\":{},\"restarts_per_run\":{},\"seed\":{},\"chains\":[{}],\"acks\":{},\"duplicates\":{},\"persisted\":{},\"published\":{},\"recovered_unacked\":{},\"recovered_completed_unacked\":{},\"reclaimed_observed\":{},\"proven_kills\":{},\"failed_runs\":{},\"violations\":{},\"ack_uuid_mismatches\":{},\"payload_byte_mismatches\":{},\"completion_proof_missing\":{},\"second_canonical_ids\":{},\"exact_boundary_note\":\"deterministic fault hooks are not exposed by the core; random/count kills are labelled and exact coverage is reported incomplete\"}}",
        json_string(HARNESS_VERSION),
        json_string(status),
        json_string(args.boundary.as_str()),
        args.boundary == Boundary::Exact && boundary_exact_available,
        boundary_exact_available,
        args.hammer,
        args.stress_reserve0,
        json_string(args.reclaim.as_str()),
        json_string(args.completion.as_str()),
        args.runs,
        args.restarts,
        args.seed,
        chain_summaries.join(","),
        total.acks,
        total.duplicates,
        total.persisted,
        total.published,
        total.recovered_unacked,
        total.recovered_completed_unacked,
        total.reclaimed_observed,
        total.proven_kills,
        total.failed_runs,
        total.violations,
        total.ack_uuid_mismatches,
        total.payload_byte_mismatches,
        total.completion_proof_missing,
        total.second_canonical_ids,
    );
    let _ = fs::write(out_dir.join("crash-summary.json"), &summary);
    println!("{summary}");
    exit_code
}

#[allow(clippy::too_many_arguments)]
fn run_restart(
    args: &Args,
    exe: &Path,
    data_dir: &Path,
    restart_dir: &Path,
    oracle_path: &Path,
    restart: u64,
    start_index: u64,
    replay_index: Option<u64>,
    prior_max_seq: i64,
    chain: u64,
) -> RunAudit {
    let mut audit = RunAudit {
        chain,
        restart,
        data_dir: data_dir.display().to_string(),
        start_index,
        ..RunAudit::default()
    };

    let oracle_file = match OpenOptions::new()
        .create_new(true)
        .append(true)
        .open(oracle_path)
    {
        Ok(file) => file,
        Err(error) => {
            audit.violations.push(format!("oracle create: {error}"));
            audit.failed = true;
            return audit;
        }
    };
    let oracle_file = Arc::new(Mutex::new(oracle_file));
    {
        let mut log = oracle_file.lock().expect("oracle lock");
        let header = format!(
            "ORACLE {ORACLE_SCHEMA} {} {} {}\n",
            Uuid::new_v4().simple(),
            now_ms(),
            data_dir.display()
        );
        if log.write_all(header.as_bytes()).is_err() || log.sync_data().is_err() {
            audit.violations.push("oracle header write failed".into());
            audit.failed = true;
            return audit;
        }
    }

    let stderr_path = restart_dir.join("child-stderr.log");
    let stderr = match File::create(&stderr_path) {
        Ok(file) => file,
        Err(error) => {
            audit.violations.push(format!("child stderr: {error}"));
            audit.failed = true;
            return audit;
        }
    };
    let mut command = Command::new(exe);
    command
        .arg("--child")
        .arg("--dir")
        .arg(data_dir)
        .arg("--seed")
        .arg(args.seed.to_string())
        .arg("--start-index")
        .arg(start_index.to_string())
        .arg("--reclaim")
        .arg(args.reclaim.as_str())
        .arg("--completion")
        .arg(args.completion.as_str())
        .arg("--completion-batch")
        .arg(args.completion_batch.to_string())
        .arg("--max-admits")
        .arg(args.max_admits.to_string())
        .arg("--max-storage-mb")
        .arg(args.max_storage_mb.to_string())
        .arg("--max-identities")
        .arg(args.max_identities.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr));
    if restart > 0 || start_index > 0 {
        command.arg("--expect-existing");
    }
    if args.hammer {
        command.arg("--checkpoint-hammer");
    }
    if args.stress_reserve0 {
        command.arg("--stress-reserve0");
    }
    if let Some(replay) = replay_index {
        command.arg("--replay-index").arg(replay.to_string());
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            audit.violations.push(format!("spawn: {error}"));
            audit.failed = true;
            return audit;
        }
    };
    let _pid = child.id();
    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            audit.violations.push("child stdout missing".into());
            audit.failed = true;
            let _ = kill_and_prove(
                &mut child,
                Duration::from_secs(args.kill_timeout_s),
                &mut audit,
            );
            return audit;
        }
    };
    let ready = Arc::new(AtomicBool::new(false));
    let ack_count = Arc::new(AtomicU64::new(0));
    let done_count = Arc::new(AtomicU64::new(0));
    let invalid_count = Arc::new(AtomicU64::new(0));
    let reader = spawn_oracle_reader(
        stdout,
        oracle_file.clone(),
        ready.clone(),
        ack_count.clone(),
        done_count.clone(),
        invalid_count.clone(),
    );

    let ready_deadline = Instant::now() + Duration::from_secs(args.ready_timeout_s.max(1));
    while !ready.load(Ordering::SeqCst) && Instant::now() < ready_deadline {
        thread::sleep(Duration::from_millis(2));
    }
    if !ready.load(Ordering::SeqCst) {
        audit.violations.push("child readiness timeout".into());
        audit.failed = true;
        let _ = kill_and_prove(
            &mut child,
            Duration::from_secs(args.kill_timeout_s),
            &mut audit,
        );
        let _ = reader.join();
        return audit;
    }

    let ack_deadline = Instant::now() + Duration::from_secs(args.ack_timeout_s.max(1));
    while ack_count.load(Ordering::SeqCst) < args.kill_after_acks && Instant::now() < ack_deadline {
        if let Ok(Some(status)) = child.try_wait() {
            audit
                .violations
                .push(format!("child exited before kill (status {:?})", status));
            audit.failed = true;
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    if let Some(target_dones) = args.kill_after_dones {
        let done_deadline = Instant::now() + Duration::from_secs(args.ack_timeout_s.max(1));
        while done_count.load(Ordering::SeqCst) < target_dones && Instant::now() < done_deadline {
            thread::sleep(Duration::from_millis(2));
        }
    }
    if ack_count.load(Ordering::SeqCst) < args.min_acks {
        audit.violations.push(format!(
            "child produced {} acks, below minimum {}",
            ack_count.load(Ordering::SeqCst),
            args.min_acks
        ));
    }
    let delay = kill_delay(args, chain, restart);
    audit.kill_delay_ms = delay.as_millis() as u64;
    thread::sleep(delay);
    let kill_outcome = kill_and_prove(
        &mut child,
        Duration::from_secs(args.kill_timeout_s),
        &mut audit,
    );
    audit.kill_proven = kill_outcome;
    if kill_outcome {
        audit.proven_kill = true;
    }
    let _ = reader.join();
    {
        let log = oracle_file.lock().expect("oracle lock");
        let _ = log.sync_data();
    }
    audit.acks_at_kill = ack_count.load(Ordering::SeqCst);
    audit.normal_exit_before_kill = !kill_outcome;

    // Read the persisted log from disk, not the in-memory counters.
    let parsed = match read_oracle_log(oracle_path) {
        Ok(parsed) => parsed,
        Err(error) => {
            audit.violations.push(format!("oracle log parse: {error}"));
            audit.failed = true;
            return audit;
        }
    };
    audit.record_counts(&parsed);
    audit.log_valid = parsed.valid;
    if !parsed.valid {
        audit.violations.extend(parsed.errors.clone());
    }
    if parsed.child_errors > 0 {
        audit.violations.push(format!(
            "child reported {} ERROR records",
            parsed.child_errors
        ));
    }

    // Reopen the existing authority. This must never create a database, and
    // the audit aborts if it does.
    let db_path = data_dir.join("journal.db");
    if !db_path.exists() || file_size(&db_path) == 0 {
        audit
            .violations
            .push("journal database is missing/empty after SIGKILL".into());
        audit.failed = true;
        return audit;
    }
    let mut journal = match Journal::open_existing(journal_config(args, &db_path, false)) {
        Ok(journal) => journal,
        Err(error) => {
            audit.violations.push(format!("reopen failed: {error:?}"));
            audit.failed = true;
            return audit;
        }
    };
    if journal.open_report().created {
        audit
            .violations
            .push("reopen silently created a fresh database".into());
        audit.failed = true;
        return audit;
    }
    match journal.quick_check() {
        Ok(result) if result == "ok" => {}
        Ok(result) => audit.violations.push(format!("quick_check: {result}")),
        Err(error) => audit
            .violations
            .push(format!("quick_check failed: {error:?}")),
    }
    let diagnostic = match journal.diagnostic() {
        Ok(diagnostic) => Some(diagnostic),
        Err(error) => {
            audit
                .violations
                .push(format!("diagnostic failed: {error:?}"));
            None
        }
    };
    if let Some(diagnostic) = &diagnostic {
        audit.identity_rows = diagnostic.identity_rows as u64;
        audit.pending_rows = diagnostic.pending_rows as u64;
        if diagnostic.stream_counter_mismatches != 0 {
            audit.violations.push(format!(
                "{} stream counter mismatches",
                diagnostic.stream_counter_mismatches
            ));
        }
        if diagnostic.published_beyond_watermark != 0 {
            audit.violations.push(format!(
                "{} published rows beyond stream watermark",
                diagnostic.published_beyond_watermark
            ));
        }
        if diagnostic.meta_next_admission_seq != diagnostic.identity_rows + 1 {
            audit.violations.push(format!(
                "meta next_seq {} != identity_rows {} + 1",
                diagnostic.meta_next_admission_seq, diagnostic.identity_rows
            ));
        }
    }

    let recovered = match recover_all(&journal, args.max_discovery) {
        Ok(recovered) => recovered,
        Err(error) => {
            audit.violations.push(format!("pending discovery: {error}"));
            audit.failed = true;
            let _ = journal.close();
            return audit;
        }
    };
    audit.recovered_rows = recovered.rows.len() as u64;
    audit.max_recovered_seq = recovered.rows.keys().copied().max().unwrap_or(0);
    audit.discovery_truncated = recovered.truncated;
    if recovered.truncated {
        audit.violations.push(format!(
            "pending discovery truncated at {} rows",
            recovered.rows.len()
        ));
    }
    let audit_result = audit_recovered(&journal, &parsed, &recovered, args, prior_max_seq);
    audit.merge(audit_result);

    // Exact-scope retry after reopen: a duplicate must resolve the same
    // canonical row, and a conflicting payload must not mint a new identity.
    let before_next = journal.meta().next_admission_seq;
    let before_rows = diagnostic
        .as_ref()
        .map(|diagnostic| diagnostic.identity_rows)
        .unwrap_or(0);
    if let Some(index) = audit.max_acked_index {
        audit.retry_violations = retry_after_reopen(&mut journal, index, args.seed);
        if !audit.retry_violations.is_empty() {
            audit.violations.extend(audit.retry_violations.clone());
        }
    }
    let after_rows = journal
        .diagnostic()
        .map(|diagnostic| diagnostic.identity_rows)
        .unwrap_or(before_rows);
    if journal.meta().next_admission_seq != before_next || after_rows != before_rows {
        audit
            .violations
            .push("duplicate/conflict retry changed the identity set".into());
    }

    let _ = journal.close();
    if !audit.violations.is_empty() {
        audit.failed = true;
    }
    audit
}

fn spawn_oracle_reader(
    stdout: std::process::ChildStdout,
    oracle_file: Arc<Mutex<File>>,
    ready: Arc<AtomicBool>,
    ack_count: Arc<AtomicU64>,
    done_count: Arc<AtomicU64>,
    invalid_count: Arc<AtomicU64>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = line.trim_end();
                    if line.is_empty() {
                        continue;
                    }
                    let accepted = parse_child_line(line).is_ok();
                    let mut log = oracle_file.lock().expect("oracle lock");
                    if accepted {
                        if line.starts_with("READY ") {
                            ready.store(true, Ordering::SeqCst);
                        } else if line.starts_with("ACK ") {
                            ack_count.fetch_add(1, Ordering::SeqCst);
                        } else if line.starts_with("DONE ") {
                            done_count.fetch_add(1, Ordering::SeqCst);
                        }
                        let _ = writeln!(log, "{line}");
                    } else {
                        invalid_count.fetch_add(1, Ordering::SeqCst);
                        let escaped = line.replace('\n', " ");
                        let _ = writeln!(log, "INVALID {escaped}");
                    }
                    let _ = log.sync_data();
                }
            }
        }
    })
}

fn kill_and_prove(child: &mut Child, timeout: Duration, audit: &mut RunAudit) -> bool {
    // SAFETY: SIGKILL to the child pid is intentional and validated below.
    unsafe {
        libc::kill(child.id() as i32, libc::SIGKILL);
    }
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                use std::os::unix::process::ExitStatusExt;
                if status.signal() == Some(libc::SIGKILL) {
                    audit.exit = format!("sigkill({:?})", status.signal());
                    return true;
                }
                audit.violations.push(format!(
                    "child exit was not SIGKILL: {:?} code={:?} signal={:?}",
                    status,
                    status.code(),
                    status.signal()
                ));
                return false;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    audit
                        .violations
                        .push("SIGKILL termination was not proven before timeout".into());
                    return false;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => {
                audit
                    .violations
                    .push(format!("wait after SIGKILL failed: {error}"));
                return false;
            }
        }
    }
}

fn kill_delay(args: &Args, chain: u64, restart: u64) -> Duration {
    if args.kill_delay_max_ms <= args.kill_delay_min_ms {
        return Duration::from_millis(args.kill_delay_min_ms);
    }
    let span = args.kill_delay_max_ms - args.kill_delay_min_ms + 1;
    let value = splitmix64(
        args.seed
            ^ chain
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .wrapping_add(restart.wrapping_mul(0xD1B5_4A32_D192_ED03)),
    ) % span;
    Duration::from_millis(args.kill_delay_min_ms + value)
}

// ---------------------------------------------------------------------------
// oracle log schema
// ---------------------------------------------------------------------------

#[derive(Default, Clone)]
struct AckRecord {
    index: u64,
    admission_seq: i64,
    stream_seq: i64,
    canonical_timestamp_ms: i64,
    server: [u8; 16],
    fingerprint: [u8; 32],
    content_len: u64,
    content_sha256: [u8; 32],
    wall_ms: i64,
}

#[derive(Default, Clone)]
struct Milestone {
    admission_seq: i64,
    server: [u8; 16],
    fingerprint: [u8; 32],
    wall_ms: i64,
}

#[derive(Default, Clone)]
struct RetryRecord {
    index: u64,
    kind: String,
    result: String,
    admission_seq: i64,
    server: [u8; 16],
}

#[derive(Default)]
struct ParsedOracle {
    valid: bool,
    errors: Vec<String>,
    ready: bool,
    acks: Vec<AckRecord>,
    duplicates: Vec<AckRecord>,
    persisted: Vec<Milestone>,
    done: Vec<Milestone>,
    retries: Vec<RetryRecord>,
    reclaim_intents: u64,
    reclaim_batches: u64,
    child_errors: u64,
    unknown_lines: u64,
}

#[derive(Default, Clone)]
struct RunAudit {
    chain: u64,
    restart: u64,
    data_dir: String,
    start_index: u64,
    acks: u64,
    duplicates: u64,
    persisted: u64,
    published: u64,
    recovered_rows: u64,
    recovered_unacked: u64,
    recovered_completed_unacked: u64,
    reclaimed_observed: u64,
    identity_rows: u64,
    pending_rows: u64,
    acks_at_kill: u64,
    kill_proven: bool,
    proven_kill: bool,
    normal_exit_before_kill: bool,
    log_valid: bool,
    discovery_truncated: bool,
    failed: bool,
    max_acked_index: Option<u64>,
    max_acked_seq: Option<i64>,
    max_recovered_seq: i64,
    kill_delay_ms: u64,
    exit: String,
    violations: Vec<String>,
    retry_violations: Vec<String>,
    ack_uuid_mismatches: u64,
    payload_byte_mismatches: u64,
    completion_proof_missing: u64,
    second_canonical_ids: u64,
}

impl RunAudit {
    fn record_counts(&mut self, parsed: &ParsedOracle) {
        self.acks = parsed.acks.len() as u64;
        self.duplicates = parsed.duplicates.len() as u64;
        self.persisted = parsed.persisted.len() as u64;
        self.published = parsed.done.len() as u64;
        self.max_acked_index = parsed.acks.iter().map(|ack| ack.index).max();
        self.max_acked_seq = parsed.acks.iter().map(|ack| ack.admission_seq).max();
    }
    fn merge(&mut self, other: RunAudit) {
        self.recovered_unacked += other.recovered_unacked;
        self.recovered_completed_unacked += other.recovered_completed_unacked;
        self.reclaimed_observed += other.reclaimed_observed;
        self.ack_uuid_mismatches += other.ack_uuid_mismatches;
        self.payload_byte_mismatches += other.payload_byte_mismatches;
        self.completion_proof_missing += other.completion_proof_missing;
        self.second_canonical_ids += other.second_canonical_ids;
        self.violations.extend(other.violations);
        if other.failed {
            self.failed = true;
        }
    }
    fn to_json(&self, chain: u64, restart: u64) -> String {
        format!(
            "{{\"chain\":{chain},\"restart\":{restart},\"data_dir\":{},\"start_index\":{},\"acks\":{},\"duplicates\":{},\"persisted\":{},\"published\":{},\"recovered_rows\":{},\"recovered_unacked\":{},\"recovered_completed_unacked\":{},\"reclaimed_observed\":{},\"identity_rows\":{},\"pending_rows\":{},\"acks_at_kill\":{},\"kill_proven\":{},\"proven_kill\":{},\"normal_exit_before_kill\":{},\"log_valid\":{},\"discovery_truncated\":{},\"failed\":{},\"max_acked_index\":{},\"max_acked_seq\":{},\"kill_delay_ms\":{},\"exit\":{},\"ack_uuid_mismatches\":{},\"payload_byte_mismatches\":{},\"completion_proof_missing\":{},\"second_canonical_ids\":{},\"violations\":{},\"retry_violations\":{}}}",
            json_string(&self.data_dir),
            self.start_index,
            self.acks,
            self.duplicates,
            self.persisted,
            self.published,
            self.recovered_rows,
            self.recovered_unacked,
            self.recovered_completed_unacked,
            self.reclaimed_observed,
            self.identity_rows,
            self.pending_rows,
            self.acks_at_kill,
            self.kill_proven,
            self.proven_kill,
            self.normal_exit_before_kill,
            self.log_valid,
            self.discovery_truncated,
            self.failed,
            self.max_acked_index
                .map(|v| v.to_string())
                .unwrap_or_default(),
            self.max_acked_seq
                .map(|v| v.to_string())
                .unwrap_or_default(),
            self.kill_delay_ms,
            json_string(&self.exit),
            self.ack_uuid_mismatches,
            self.payload_byte_mismatches,
            self.completion_proof_missing,
            self.second_canonical_ids,
            string_array(&self.violations),
            string_array(&self.retry_violations),
        )
    }
}

#[derive(Default)]
struct Totals {
    acks: u64,
    duplicates: u64,
    persisted: u64,
    published: u64,
    recovered_unacked: u64,
    recovered_completed_unacked: u64,
    reclaimed_observed: u64,
    proven_kills: u64,
    failed_runs: u64,
    violations: u64,
    ack_uuid_mismatches: u64,
    payload_byte_mismatches: u64,
    completion_proof_missing: u64,
    second_canonical_ids: u64,
}

impl Totals {
    fn absorb(&mut self, audit: &RunAudit) {
        self.acks += audit.acks;
        self.duplicates += audit.duplicates;
        self.persisted += audit.persisted;
        self.published += audit.published;
        self.recovered_unacked += audit.recovered_unacked;
        self.recovered_completed_unacked += audit.recovered_completed_unacked;
        self.reclaimed_observed += audit.reclaimed_observed;
        if audit.proven_kill {
            self.proven_kills += 1;
        }
        if audit.failed {
            self.failed_runs += 1;
        }
        self.violations += audit.violations.len() as u64;
        self.ack_uuid_mismatches += audit.ack_uuid_mismatches;
        self.payload_byte_mismatches += audit.payload_byte_mismatches;
        self.completion_proof_missing += audit.completion_proof_missing;
        self.second_canonical_ids += audit.second_canonical_ids;
    }
}

fn parse_child_line(line: &str) -> Result<(), String> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    match parts.first().copied() {
        Some("READY") if parts.len() == 5 => {
            parts[1].parse::<u32>().map_err(|_| "READY pid")?;
            parts[2].parse::<u32>().map_err(|_| "READY schema")?;
            parts[3].parse::<u64>().map_err(|_| "READY start")?;
            parts[4].parse::<i64>().map_err(|_| "READY wall")?;
            Ok(())
        }
        Some("ACK") if parts.len() == 10 => {
            parts[1].parse::<u64>().map_err(|_| "ACK index")?;
            parts[2].parse::<i64>().map_err(|_| "ACK seq")?;
            parts[3].parse::<i64>().map_err(|_| "ACK stream")?;
            parts[4].parse::<i64>().map_err(|_| "ACK ts")?;
            decode_hex::<16>(parts[5])?;
            decode_hex::<32>(parts[6])?;
            parts[7].parse::<u64>().map_err(|_| "ACK len")?;
            decode_hex::<32>(parts[8])?;
            parts[9].parse::<i64>().map_err(|_| "ACK wall")?;
            Ok(())
        }
        Some("DUP") if parts.len() == 8 => {
            parts[1].parse::<u64>().map_err(|_| "DUP index")?;
            parts[2].parse::<i64>().map_err(|_| "DUP seq")?;
            parts[3].parse::<i64>().map_err(|_| "DUP stream")?;
            parts[4].parse::<i64>().map_err(|_| "DUP ts")?;
            decode_hex::<16>(parts[5])?;
            decode_hex::<32>(parts[6])?;
            parts[7].parse::<i64>().map_err(|_| "DUP wall")?;
            Ok(())
        }
        Some("PERSISTED") | Some("DONE") if parts.len() == 5 => {
            parts[1].parse::<i64>().map_err(|_| "milestone seq")?;
            decode_hex::<16>(parts[2])?;
            decode_hex::<32>(parts[3])?;
            parts[4].parse::<i64>().map_err(|_| "milestone wall")?;
            Ok(())
        }
        Some("RECLAIM_INTENT") | Some("RECLAIM_BATCH") if parts.len() == 3 => {
            parts[1].parse::<u64>().map_err(|_| "reclaim count")?;
            parts[2].parse::<i64>().map_err(|_| "reclaim wall")?;
            Ok(())
        }
        Some("RETRY") if parts.len() == 7 => {
            parts[1].parse::<u64>().map_err(|_| "RETRY index")?;
            if !matches!(parts[2], "duplicate" | "conflict") {
                return Err("RETRY kind".into());
            }
            if !matches!(parts[3], "ok" | "duplicate" | "accepted") {
                return Err("RETRY result".into());
            }
            parts[4].parse::<i64>().map_err(|_| "RETRY seq")?;
            decode_hex::<16>(parts[5])?;
            parts[6].parse::<i64>().map_err(|_| "RETRY wall")?;
            Ok(())
        }
        Some("ERROR") if parts.len() >= 3 => Ok(()),
        Some(_) => Err(format!("unknown record type: {}", parts[0])),
        None => Err("empty record".into()),
    }
}

fn read_oracle_log(path: &Path) -> Result<ParsedOracle, String> {
    let file = File::open(path).map_err(|error| error.to_string())?;
    let mut lines = BufReader::new(file).lines();
    let header = lines
        .next()
        .ok_or_else(|| "missing oracle header".to_string())?
        .map_err(|error| error.to_string())?;
    let parts: Vec<&str> = header.split_whitespace().collect();
    if parts.len() < 5
        || parts[0] != "ORACLE"
        || parts[1].parse::<u32>().ok() != Some(ORACLE_SCHEMA)
    {
        return Err(format!("bad oracle header: {header}"));
    }
    let mut parsed = ParsedOracle {
        valid: true,
        ..ParsedOracle::default()
    };
    let mut last_ack_seq = 0i64;
    let mut last_ack_index = 0u64;
    for (line_number, line) in lines.enumerate() {
        let line = line.map_err(|error| error.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        if line.starts_with("INVALID ") {
            parsed.valid = false;
            parsed.errors.push(format!(
                "line {}: child record rejected by strict schema",
                line_number + 2
            ));
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        let result = parse_child_line(&line);
        if let Err(error) = result {
            parsed.valid = false;
            parsed
                .errors
                .push(format!("line {}: {error}", line_number + 2));
            continue;
        }
        match parts[0] {
            "READY" => parsed.ready = true,
            "ACK" => {
                let ack = AckRecord {
                    index: parts[1].parse().unwrap(),
                    admission_seq: parts[2].parse().unwrap(),
                    stream_seq: parts[3].parse().unwrap(),
                    canonical_timestamp_ms: parts[4].parse().unwrap(),
                    server: decode_hex::<16>(parts[5]).unwrap(),
                    fingerprint: decode_hex::<32>(parts[6]).unwrap(),
                    content_len: parts[7].parse().unwrap(),
                    content_sha256: decode_hex::<32>(parts[8]).unwrap(),
                    wall_ms: parts[9].parse().unwrap(),
                };
                if ack.admission_seq <= last_ack_seq {
                    parsed.valid = false;
                    parsed.errors.push(format!(
                        "ACK sequence not strictly increasing: {} after {}",
                        ack.admission_seq, last_ack_seq
                    ));
                }
                if ack.index <= last_ack_index && !parsed.acks.is_empty() {
                    parsed.valid = false;
                    parsed.errors.push(format!(
                        "ACK index not strictly increasing: {} after {}",
                        ack.index, last_ack_index
                    ));
                }
                last_ack_seq = ack.admission_seq;
                last_ack_index = ack.index;
                parsed.acks.push(ack);
            }
            "DUP" => parsed.duplicates.push(AckRecord {
                index: parts[1].parse().unwrap(),
                admission_seq: parts[2].parse().unwrap(),
                stream_seq: parts[3].parse().unwrap(),
                canonical_timestamp_ms: parts[4].parse().unwrap(),
                server: decode_hex::<16>(parts[5]).unwrap(),
                fingerprint: decode_hex::<32>(parts[6]).unwrap(),
                wall_ms: parts[7].parse().unwrap(),
                ..AckRecord::default()
            }),
            "PERSISTED" => parsed.persisted.push(Milestone {
                admission_seq: parts[1].parse().unwrap(),
                server: decode_hex::<16>(parts[2]).unwrap(),
                fingerprint: decode_hex::<32>(parts[3]).unwrap(),
                wall_ms: parts[4].parse().unwrap(),
            }),
            "DONE" => parsed.done.push(Milestone {
                admission_seq: parts[1].parse().unwrap(),
                server: decode_hex::<16>(parts[2]).unwrap(),
                fingerprint: decode_hex::<32>(parts[3]).unwrap(),
                wall_ms: parts[4].parse().unwrap(),
            }),
            "RECLAIM_INTENT" => parsed.reclaim_intents += parts[1].parse::<u64>().unwrap(),
            "RECLAIM_BATCH" => parsed.reclaim_batches += parts[1].parse::<u64>().unwrap(),
            "RETRY" => parsed.retries.push(RetryRecord {
                index: parts[1].parse().unwrap(),
                kind: parts[2].to_string(),
                result: parts[3].to_string(),
                admission_seq: parts[4].parse().unwrap(),
                server: decode_hex::<16>(parts[5]).unwrap(),
            }),
            "ERROR" => parsed.child_errors += 1,
            other => {
                parsed.valid = false;
                parsed
                    .errors
                    .push(format!("line {}: unknown record {other}", line_number + 2));
            }
        }
    }
    Ok(parsed)
}

// ---------------------------------------------------------------------------
// recovery audit
// ---------------------------------------------------------------------------

struct Recovered {
    rows: HashMap<i64, sqlite_journal::journal::PendingEnvelope>,
    by_scope: HashMap<String, i64>,
    truncated: bool,
}

fn recover_all(journal: &Journal, max_rows: u64) -> Result<Recovered, String> {
    let mut rows = HashMap::new();
    let mut by_scope = HashMap::new();
    let mut after = 0i64;
    let mut truncated = false;
    loop {
        let page = journal
            .pending_page(after, 1_024)
            .map_err(|error| format!("{error:?}"))?;
        if page.rows.is_empty() {
            break;
        }
        for row in page.rows {
            if rows.len() as u64 >= max_rows {
                truncated = true;
                break;
            }
            by_scope.insert(scope_key(&row), row.admission_seq);
            rows.insert(row.admission_seq, row);
        }
        if truncated {
            break;
        }
        match page.next_after_seq {
            Some(next) => after = next,
            None => break,
        }
    }
    Ok(Recovered {
        rows,
        by_scope,
        truncated,
    })
}

fn audit_recovered(
    journal: &Journal,
    parsed: &ParsedOracle,
    recovered: &Recovered,
    args: &Args,
    prior_max_seq: i64,
) -> RunAudit {
    let mut audit = RunAudit::default();
    let wl = workload(args);
    let mut acked = BTreeMap::new();
    for ack in &parsed.acks {
        acked.insert(ack.admission_seq, ack);
    }
    let done_set: HashMap<i64, &Milestone> =
        parsed.done.iter().map(|m| (m.admission_seq, m)).collect();
    let persisted_set: HashMap<i64, &Milestone> = parsed
        .persisted
        .iter()
        .map(|m| (m.admission_seq, m))
        .collect();

    for ack in &parsed.acks {
        let request = request_for_with(ack.index, &wl);
        let Some(row) = recovered.rows.get(&ack.admission_seq) else {
            audit
                .violations
                .push(format!("ack {} is not recoverable", ack.admission_seq));
            continue;
        };
        let expected_content = &request.content;
        let expected_fp = request.payload_fingerprint.unwrap_or([0u8; 32]);
        if ack.fingerprint != expected_fp || row.payload_fingerprint != expected_fp {
            audit
                .violations
                .push(format!("ack {} fingerprint mismatch", ack.admission_seq));
        }
        if ack.server != row.server_message_id {
            audit.ack_uuid_mismatches += 1;
            audit
                .violations
                .push(format!("ack {} UUID mismatch", ack.admission_seq));
        }
        if ack.stream_seq != row.stream_seq {
            audit
                .violations
                .push(format!("ack {} stream_seq mismatch", ack.admission_seq));
        }
        if ack.canonical_timestamp_ms != row.canonical_timestamp_ms {
            audit.violations.push(format!(
                "ack {} canonical timestamp mismatch",
                ack.admission_seq
            ));
        }
        if ack.content_len != expected_content.len() as u64 {
            audit.payload_byte_mismatches += 1;
            audit
                .violations
                .push(format!("ack {} content length mismatch", ack.admission_seq));
        }
        let request_sha = sha256_bytes(expected_content);
        if request_sha != ack.content_sha256 {
            audit.payload_byte_mismatches += 1;
            audit.violations.push(format!(
                "ack {} persisted content digest differs from request",
                ack.admission_seq
            ));
        }
        if row.project_id != request.project_id
            || row.sender_id != request.sender_id
            || row.kind != request.kind
            || row.destination_id != request.destination_id
            || row.client_message_id != request.client_message_id
        {
            audit
                .violations
                .push(format!("ack {} exact scope mismatch", ack.admission_seq));
        }
        if let Some(envelope) = &row.envelope {
            if envelope != expected_content {
                audit.payload_byte_mismatches += 1;
                audit.violations.push(format!(
                    "ack {} recovered payload bytes differ from request",
                    ack.admission_seq
                ));
            }
            if row.payload_bytes != envelope.len() as i64 {
                audit
                    .violations
                    .push(format!("ack {} payload_bytes mismatch", ack.admission_seq));
            }
        } else if row.state != 3i64 {
            audit.violations.push(format!(
                "ack {} lost its envelope while state {} is not published",
                ack.admission_seq, row.state
            ));
        } else if args.reclaim == ReclaimMode::None {
            audit.payload_byte_mismatches += 1;
            audit.violations.push(format!(
                "ack {} was reclaimed in non-reclaim mode",
                ack.admission_seq
            ));
        } else if !done_set.contains_key(&ack.admission_seq) {
            // The payload is gone, so the fingerprint alone is not proof. The
            // external oracle must have a prior DONE record for this exact row
            // before an absent payload is allowed.
            audit.completion_proof_missing += 1;
            audit.violations.push(format!(
                "ack {} payload is absent without an independent completion proof",
                ack.admission_seq
            ));
        } else {
            audit.reclaimed_observed += 1;
        }
        if let Some(milestone) = persisted_set.get(&ack.admission_seq)
            && (row.state < 2i64
                || row.server_message_id != milestone.server
                || row.payload_fingerprint != milestone.fingerprint)
        {
            audit.completion_proof_missing += 1;
            audit.violations.push(format!(
                "persisted proof missing for ack {}",
                ack.admission_seq
            ));
        }
        if let Some(milestone) = done_set.get(&ack.admission_seq)
            && (row.state < 3i64
                || row.server_message_id != milestone.server
                || row.payload_fingerprint != milestone.fingerprint)
        {
            audit.completion_proof_missing += 1;
            audit.violations.push(format!(
                "published proof missing for ack {}",
                ack.admission_seq
            ));
        }
        let by_scope = journal
            .lookup_scope(
                &request.project_id,
                &request.sender_id,
                request.kind,
                &request.destination_id,
                &request.client_message_id,
            )
            .ok()
            .flatten();
        match by_scope {
            Some(scope)
                if scope.admission_seq == ack.admission_seq
                    && scope.server_message_id == ack.server
                    && scope.stream_seq == ack.stream_seq
                    && scope.canonical_timestamp_ms == ack.canonical_timestamp_ms => {}
            _ => {
                audit.second_canonical_ids += 1;
                audit.violations.push(format!(
                    "ack {} exact scope does not resolve to the same canonical row",
                    ack.admission_seq
                ));
            }
        }
    }
    // Duplicate reports are also checked for UUID and scope, but they are not
    // new admissions.
    for dup in &parsed.duplicates {
        let request = request_for_with(dup.index, &wl);
        let Some(row) = recovered.rows.get(&dup.admission_seq) else {
            audit.violations.push(format!(
                "duplicate {} is not recoverable",
                dup.admission_seq
            ));
            continue;
        };
        if row.server_message_id != dup.server || row.stream_seq != dup.stream_seq {
            audit.violations.push(format!(
                "duplicate {} canonical row changed",
                dup.admission_seq
            ));
        }
        if let Some(fp) = request.payload_fingerprint
            && row.payload_fingerprint != fp
        {
            audit.violations.push(format!(
                "duplicate {} fingerprint mismatch",
                dup.admission_seq
            ));
        }
    }
    // Retry records are part of the oracle, not parent memory: a duplicate
    // after reopen must resolve the same row and a conflict must not mint one.
    for retry in &parsed.retries {
        let request = request_for_with(retry.index, &wl);
        if retry.kind == "duplicate" {
            if retry.result == "accepted" {
                audit.violations.push(format!(
                    "retry of acked index {} was accepted as a new admission",
                    retry.index
                ));
                continue;
            }
            match recovered.rows.get(&retry.admission_seq) {
                Some(row) if row.server_message_id == retry.server => {}
                Some(_) => audit.violations.push(format!(
                    "retry duplicate index {} resolved a different row",
                    retry.index
                )),
                None => audit.violations.push(format!(
                    "retry duplicate index {} has no recovered row",
                    retry.index
                )),
            }
        } else {
            // Conflict must leave the canonical row untouched.
            if let Some(fp) = request.payload_fingerprint {
                let row = recovered
                    .rows
                    .values()
                    .find(|row| row.client_message_id == request.client_message_id);
                if let Some(row) = row
                    && row.payload_fingerprint != fp
                {
                    audit.violations.push(format!(
                        "conflicting retry changed the stored fingerprint for index {}",
                        retry.index
                    ));
                }
            }
        }
    }
    // Completion milestones without an ACK are allowed (the ack may have been
    // lost with the process), but the durable row must prove them.
    for milestone in &parsed.persisted {
        match recovered.rows.get(&milestone.admission_seq) {
            Some(row)
                if row.state >= 2i64
                    && row.server_message_id == milestone.server
                    && row.payload_fingerprint == milestone.fingerprint => {}
            _ => {
                audit.completion_proof_missing += 1;
                audit.violations.push(format!(
                    "PERSISTED milestone {} has no recovered proof",
                    milestone.admission_seq
                ));
            }
        }
    }
    for milestone in &parsed.done {
        match recovered.rows.get(&milestone.admission_seq) {
            Some(row)
                if row.state >= 3i64
                    && row.server_message_id == milestone.server
                    && row.payload_fingerprint == milestone.fingerprint => {}
            _ => {
                audit.completion_proof_missing += 1;
                audit.violations.push(format!(
                    "DONE milestone {} has no recovered proof",
                    milestone.admission_seq
                ));
            }
        }
    }
    // Unknown committed-unacked rows are allowed; count them and verify their
    // un-published envelopes survived.
    let acked_set: std::collections::HashSet<i64> =
        parsed.acks.iter().map(|a| a.admission_seq).collect();
    let done_set_seq: std::collections::HashSet<i64> =
        parsed.done.iter().map(|m| m.admission_seq).collect();
    for (seq, row) in &recovered.rows {
        if acked_set.contains(seq) || *seq <= prior_max_seq {
            continue;
        }
        audit.recovered_unacked += 1;
        if row.state >= 3i64 {
            audit.recovered_completed_unacked += 1;
        }
        if row.state < 3i64 && row.envelope.is_none() {
            audit
                .violations
                .push(format!("unacked row {seq} lost its un-published envelope"));
        }
        if row.state >= 3i64 && !done_set_seq.contains(seq) {
            // Completion proof may have been lost with the ack; the durable
            // state itself is proof. This is recorded, not a violation.
        }
        if row.state >= 3i64 && row.envelope.is_none() {
            audit.reclaimed_observed += 1;
            if args.reclaim == ReclaimMode::None {
                audit
                    .violations
                    .push(format!("unacked row {seq} reclaimed in non-reclaim mode"));
            } else if parsed.reclaim_intents == 0 && parsed.reclaim_batches == 0 {
                audit.payload_byte_mismatches += 1;
                audit.violations.push(format!(
                    "unacked row {seq} lost payload without a reclaim intent"
                ));
            }
        }
    }
    if parsed.reclaim_batches > 0 {
        audit.reclaimed_observed = audit.reclaimed_observed.max(parsed.reclaim_batches);
    }
    if args.reclaim == ReclaimMode::Simulator
        && parsed.reclaim_batches > 0
        && parsed.reclaim_intents == 0
    {
        audit
            .violations
            .push("reclaim batch without a durable intent".into());
    }
    let _ = &recovered.by_scope;
    let _ = journal;
    audit
}

fn retry_after_reopen(journal: &mut Journal, index: u64, seed: u64) -> Vec<String> {
    let mut violations = Vec::new();
    let config = WorkloadConfig {
        seed,
        ..WorkloadConfig::default()
    };
    let request = request_for_with(index, &config);
    let before = journal.meta().next_admission_seq;
    match journal.admit(request.clone()) {
        Ok(AdmitOutcome::Duplicate(admission)) => {
            // The recovered row audit compares the canonical UUID. Here only
            // the identity outcome matters.
            let _ = admission;
        }
        Ok(AdmitOutcome::Accepted(admission)) => {
            violations.push(format!(
                "retry of acked index {index} minted a new admission {}",
                admission.admission_seq
            ));
        }
        Err(error) => violations.push(format!("retry of acked index {index} failed: {error:?}")),
    }
    let conflicting = conflicting_request_with(index, &config);
    match journal.admit(conflicting) {
        Err(JournalError::Conflict { .. }) => {}
        other => violations.push(format!(
            "conflicting retry of index {index} did not return Conflict: {other:?}"
        )),
    }
    if journal.meta().next_admission_seq != before {
        violations.push(format!(
            "retry of index {index} changed next_admission_seq {} -> {}",
            before,
            journal.meta().next_admission_seq
        ));
    }
    violations
}

// ---------------------------------------------------------------------------
// utilities
// ---------------------------------------------------------------------------

fn scope_key(row: &sqlite_journal::journal::PendingEnvelope) -> String {
    format!(
        "{}\u{0}{}\u{0}{}\u{0}{}\u{0}{}",
        row.project_id,
        row.sender_id,
        row.kind,
        row.destination_id,
        hex(&row.client_message_id)
    )
}

fn decode_hex<const N: usize>(value: &str) -> Result<[u8; N], String> {
    if value.len() != N * 2 {
        return Err(format!("hex length {} != {}", value.len(), N * 2));
    }
    let mut out = [0u8; N];
    for index in 0..N {
        out[index] = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16)
            .map_err(|_| "invalid hex".to_string())?;
    }
    Ok(out)
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex(&sha256_bytes(bytes))
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn sha256_file(path: &Path) -> String {
    match fs::read(path) {
        Ok(bytes) => hex(&sha256_bytes(&bytes)),
        Err(_) => String::new(),
    }
}

fn source_hashes(repo: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for relative in [
        "sqlite-journal/Cargo.toml",
        "sqlite-journal/Cargo.lock",
        "sqlite-journal/.gitignore",
    ] {
        let path = repo.join(relative);
        if path.is_file() {
            out.insert(relative.to_string(), sha256_file(&path));
        }
    }
    for relative in [
        "docs/sqlite/CHECKPOINT_POLICY.md",
        "docs/sqlite/EVALUATION_GATES.json",
        "docs/sqlite/ARCHITECTURE.md",
    ] {
        let path = repo.join(relative);
        if path.is_file() {
            out.insert(relative.to_string(), sha256_file(&path));
        }
    }
    for directory in [
        "sqlite-journal/src",
        "sqlite-journal/tests",
        "sqlite-journal/scripts",
    ] {
        walk_hashes(&repo.join(directory), repo, &mut out);
    }
    out
}

fn walk_hashes(path: &Path, base: &Path, out: &mut BTreeMap<String, String>) {
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let child = entry.path();
        let name = entry.file_name();
        if name == "target" || name == "harness-data" || name == "prereg" {
            continue;
        }
        if child.is_dir() {
            walk_hashes(&child, base, out);
        } else if child.is_file() {
            let relative = child
                .strip_prefix(base)
                .map(|path| path.display().to_string())
                .unwrap_or_else(|_| child.display().to_string());
            out.insert(relative, sha256_file(&child));
        }
    }
}

fn source_manifest_digest(hashes: &BTreeMap<String, String>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"peroxo.source-manifest.v1\0");
    for (path, digest) in hashes {
        hasher.update(path.as_bytes());
        hasher.update(b"\0");
        hasher.update(digest.as_bytes());
        hasher.update(b"\0");
    }
    hex(&hasher.finalize())
}

fn source_hashes_json(hashes: &BTreeMap<String, String>) -> String {
    let mut out = String::from("{");
    for (index, (path, digest)) in hashes.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&format!("{}:{}", json_string(path), json_string(digest)));
    }
    out.push('}');
    out
}

fn file_size(path: &Path) -> u64 {
    fs::metadata(path)
        .map(|metadata| metadata.len())
        .unwrap_or(0)
}

fn sqlite_source_id() -> String {
    let Ok(connection) = Connection::open_in_memory() else {
        return String::new();
    };
    connection
        .query_row("SELECT sqlite_source_id()", [], |row| {
            row.get::<_, String>(0)
        })
        .unwrap_or_default()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn repo_root() -> PathBuf {
    let mut current = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    loop {
        if current.join(".git").exists() {
            return current;
        }
        if !current.pop() {
            return std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        }
    }
}

fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn string_array(values: &[String]) -> String {
    let mut out = String::from("[");
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&json_string(value));
    }
    out.push(']');
    out
}

struct Prereg {
    path: PathBuf,
    sha256: String,
    approved: bool,
    engineering_approved: bool,
    min_restarts: u64,
    min_acks: u64,
    source_manifest_sha256: Option<String>,
    crash_oracle_binary_sha256: Option<String>,
}

fn load_prereg(path: &Path) -> Result<Prereg, String> {
    let text = fs::read_to_string(path).map_err(|error| error.to_string())?;
    Ok(Prereg {
        path: path.to_path_buf(),
        sha256: hex(&sha256_bytes(text.as_bytes())),
        approved: json_bool(&text, "approved").unwrap_or(false)
            || json_token(&text, "crash_approved")
                .map(|value| value == "true")
                .unwrap_or(false),
        min_restarts: json_u64(&text, "crash_min_restarts").unwrap_or(1),
        engineering_approved: json_bool(&text, "engineering_approved").unwrap_or(false),
        min_acks: json_u64(&text, "crash_min_acks").unwrap_or(1),
        source_manifest_sha256: json_token(&text, "source_manifest_sha256")
            .map(|value| value.to_string()),
        crash_oracle_binary_sha256: json_token(&text, "crash_oracle_binary_sha256")
            .map(|value| value.to_string()),
    })
}

fn json_token<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\"");
    let mut search = text;
    while let Some(index) = search.find(&needle) {
        let after = &search[index + needle.len()..];
        let after = after.trim_start();
        if let Some(rest) = after.strip_prefix(':') {
            let rest = rest.trim_start();
            if let Some(stripped) = rest.strip_prefix('"') {
                let end = stripped.find('"')?;
                return Some(&stripped[..end]);
            }
            let end = rest.find([',', '}']).unwrap_or(rest.len());
            return Some(rest[..end].trim());
        }
        search = after;
    }
    None
}

fn json_u64(text: &str, key: &str) -> Option<u64> {
    json_token(text, key)?.parse().ok()
}

fn json_bool(text: &str, key: &str) -> Option<bool> {
    match json_token(text, key)? {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}
