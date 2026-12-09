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
//! `boundary-stage` adds deterministic external fences at existing harness
//! return points: READY, after `admit`, after the ACK line, after
//! `mark_persisted`, after the PERSISTED line, after publication, after
//! reclamation, and after restart recovery. The child emits a `STAGE` record,
//! flushes it, and parks; the parent kills it only after that record is
//! durable in the oracle log. These fences prove a termination at an
//! external after-return boundary. They do **not** prove a termination inside
//! SQLite's COMMIT, WAL write, checkpoint, or storage check; those remain
//! explicitly unhit and require an in-core fault contract.
//!
//! Every journal chain also carries a cumulative external oracle in the
//! parent. It retains every observed ACK and DONE expectation and the last
//! recovered row observation, then re-audits all of them after each restart:
//! exact scope, server UUID, payload fingerprint, and full payload bytes while
//! the row still requires bytes. A missing payload is accepted only with
//! exact published state plus durable publication/reclaim proof, never from a
//! numeric state comparison that would count quarantine as completion.
//! Publication committed before DONE is recorded as durable publication
//! evidence; the oracle never invents a DONE event. The chain oracle is capped
//! at `MAX_CHAIN_ROWS`; exceeding the cap is a hard harness failure.
//!
//! The opt-in `--wal-pwrite-seam` mode runs the evaluation-only
//! `scripts/fixtures/crash-wal-pwrite.c` preload in the isolated child. The
//! parent validates the marker and the 24-byte WAL commit-frame-header offset,
//! then kills that owned child. This is exactly one in-flight WAL point
//! (header written, page data not submitted), not every inside-commit phase.
//! It accepts only the repository fixture `.so`, a new synthetic directory
//! under `harness-data/`, and an inherited marker pipe owned by the parent.
//!
//! The unconditional TRUNCATE hammer and reserve-0 runs are separate stress
//! cells. They are labelled and must not be cited as evidence for the normal
//! checkpoint policy.

#![allow(dead_code)]
#![allow(clippy::too_many_arguments)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::io::RawFd;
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
use sqlite_journal::journal::{
    AdmissionRequest, AdmitOutcome, IntegrityReport, Journal, JournalError, PendingEnvelope,
    sleep_retry,
};
use sqlite_journal::schema::{STATE_ADMITTED, STATE_PERSISTED, STATE_PUBLISHED, STATE_QUARANTINED};
use sqlite_journal::workload::{
    WorkloadConfig, conflicting_request_with, request_for_with, splitmix64,
};

const ORACLE_SCHEMA: u32 = 4;
const HARNESS_VERSION: &str = "sqlite-journal-crash-oracle/5";
const MAX_DISCOVERY_DEFAULT: u64 = 200_000;
const DEFAULT_STAGE_HOLD_MS: u64 = 5_000;
/// Hard memory guard for cumulative chain expectations. At this size the
/// ACK/DONE/observed-row maps are roughly 90 MiB including BTreeMap overhead;
/// exceeding the cap is a hard harness failure, never silent truncation.
const MAX_CHAIN_ROWS: usize = 200_000;

/// Boundaries that this process-external oracle deliberately does not claim.
/// They live inside SQLite/core calls, so an after-return fence is not a
/// termination inside them. A future in-core contract must name the exact
/// call site and the pre/post state it intends to test.
const CORE_ONLY_BOUNDARIES: &[&str] = &[
    "core:sqlite-commit-inflight",
    "core:sqlite-wal-write-inflight",
    "core:background-checkpoint-and-wal-reset",
    "core:disk-reserve-check",
    "core:startup-initialize-and-schema",
    "core:recovery-transaction-inflight",
];

/// Return-point windows that the current stage set does not fence yet. They
/// are external, so they can be added without modifying the core; they are
/// listed here rather than being silently counted as covered.
const UNFENCED_EXTERNAL_BOUNDARIES: &[&str] = &[
    "external:open-existing-vs-initialize",
    "external:recovery-persist-transition",
    "external:recovery-publish-transition",
    "external:duplicate-and-conflict-response",
];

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
    Stage,
    WalPwrite,
}

impl Boundary {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "random" => Some(Self::Random),
            "count" => Some(Self::Count),
            "exact" => Some(Self::Exact),
            "stage" => Some(Self::Stage),
            "wal-pwrite" => Some(Self::WalPwrite),
            _ => None,
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::Random => "boundary-random",
            Self::Count => "boundary-count",
            Self::Exact => "boundary-exact",
            Self::Stage => "boundary-stage-external",
            Self::WalPwrite => "boundary-wal-pwrite-seam",
        }
    }
}

/// Deterministic external fences. Each name says what has already returned
/// and what has not happened yet. It never names an in-SQLite window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum StageBoundary {
    Ready,
    PostAdmit,
    PostAck,
    PostPersist,
    PostPublish,
    PostReclaim,
    PostRecovery,
}

impl StageBoundary {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "ready" => Some(Self::Ready),
            "post-admit" => Some(Self::PostAdmit),
            "post-ack" => Some(Self::PostAck),
            "post-persist" => Some(Self::PostPersist),
            "post-publish" => Some(Self::PostPublish),
            "post-reclaim" => Some(Self::PostReclaim),
            "post-recovery" => Some(Self::PostRecovery),
            _ => None,
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::PostAdmit => "post-admit",
            Self::PostAck => "post-ack",
            Self::PostPersist => "post-persist",
            Self::PostPublish => "post-publish",
            Self::PostReclaim => "post-reclaim",
            Self::PostRecovery => "post-recovery",
        }
    }
    fn context(self) -> &'static str {
        match self {
            Self::Ready => "startup",
            Self::PostAdmit | Self::PostAck => "admit",
            Self::PostPersist | Self::PostPublish | Self::PostReclaim => "settle",
            Self::PostRecovery => "recovery",
        }
    }
    fn scope(self) -> &'static str {
        match self {
            Self::Ready | Self::PostRecovery => "process_fence",
            Self::PostAdmit | Self::PostAck => "single_admission",
            Self::PostPersist | Self::PostPublish | Self::PostReclaim => "sampled_batch_first_row",
        }
    }
    fn min_state(self) -> Option<i64> {
        match self {
            Self::Ready | Self::PostRecovery => None,
            Self::PostAdmit | Self::PostAck => Some(1),
            Self::PostPersist => Some(2),
            Self::PostPublish | Self::PostReclaim => Some(3),
        }
    }
    fn requires_completion(self) -> bool {
        matches!(
            self,
            Self::PostPersist | Self::PostPublish | Self::PostReclaim
        )
    }
    fn requires_published_completion(self) -> bool {
        matches!(self, Self::PostPublish | Self::PostReclaim)
    }
    fn requires_reclaim_simulator(self) -> bool {
        matches!(self, Self::PostReclaim)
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
    crash_stages: Vec<StageBoundary>,
    stage_hold_ms: u64,
    wal_pwrite_seam: bool,
    wal_pwrite_preload: Option<PathBuf>,
    wal_pwrite_timeout_ms: u64,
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
            crash_stages: Vec::new(),
            stage_hold_ms: DEFAULT_STAGE_HOLD_MS,
            wal_pwrite_seam: false,
            wal_pwrite_preload: None,
            wal_pwrite_timeout_ms: 10_000,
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
            "--crash-stage" => {
                for part in value()?.split(',') {
                    let part = part.trim();
                    if part.is_empty() {
                        continue;
                    }
                    let stage = StageBoundary::parse(part)
                        .ok_or_else(|| format!("bad --crash-stage value {part}"))?;
                    if args.crash_stages.contains(&stage) {
                        return Err(format!("duplicate --crash-stage value {part}"));
                    }
                    args.crash_stages.push(stage);
                }
            }
            "--stage-hold-ms" => {
                args.stage_hold_ms = value()?.parse().map_err(|_| "bad --stage-hold-ms")?
            }
            "--wal-pwrite-seam" => args.wal_pwrite_seam = true,
            "--wal-pwrite-preload" => args.wal_pwrite_preload = Some(PathBuf::from(value()?)),
            "--wal-pwrite-timeout-ms" => {
                args.wal_pwrite_timeout_ms = value()?
                    .parse()
                    .map_err(|_| "bad --wal-pwrite-timeout-ms")?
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
    if args.stage_hold_ms == 0 {
        return Err("--stage-hold-ms must be >= 1".into());
    }
    if !args.crash_stages.is_empty() {
        if args.hammer || args.stress_reserve0 {
            return Err("--crash-stage is not combined with stress cells".into());
        }
        match args.boundary {
            Boundary::Random => args.boundary = Boundary::Stage,
            Boundary::Stage => {}
            _ => return Err("--crash-stage requires --boundary stage".into()),
        }
    }
    if args.boundary == Boundary::Stage && args.crash_stages.is_empty() {
        return Err("--boundary stage requires --crash-stage".into());
    }
    if args.wal_pwrite_timeout_ms == 0 {
        return Err("--wal-pwrite-timeout-ms must be >= 1".into());
    }
    if args.wal_pwrite_seam && args.wal_pwrite_timeout_ms < 2_000 {
        return Err("--wal-pwrite-timeout-ms must be >= 2000 in seam mode".into());
    }
    if args.wal_pwrite_seam {
        if args.hammer || args.stress_reserve0 || args.acceptance {
            return Err(
                "--wal-pwrite-seam is evaluation-only and not acceptance/stress evidence".into(),
            );
        }
        if !args.crash_stages.is_empty() {
            return Err("--wal-pwrite-seam is mutually exclusive with --crash-stage".into());
        }
        if args.directory.is_some() {
            return Err(
                "--wal-pwrite-seam owns a new synthetic --out-dir; --dir is refused".into(),
            );
        }
        if args.max_admits == 0 {
            return Err("--wal-pwrite-seam needs at least one admission".into());
        }
        match args.boundary {
            Boundary::Random => args.boundary = Boundary::WalPwrite,
            Boundary::WalPwrite => {}
            _ => return Err("--wal-pwrite-seam requires --boundary wal-pwrite".into()),
        }
    } else {
        if args.boundary == Boundary::WalPwrite {
            return Err("--boundary wal-pwrite requires --wal-pwrite-seam".into());
        }
        if args.wal_pwrite_preload.is_some() {
            return Err("--wal-pwrite-preload requires --wal-pwrite-seam".into());
        }
    }
    for stage in &args.crash_stages {
        if stage.requires_completion() && args.completion == CompletionMode::None {
            return Err(format!(
                "--crash-stage {} requires a completion mode",
                stage.as_str()
            ));
        }
        if stage.requires_published_completion() && args.completion != CompletionMode::Published {
            return Err(format!(
                "--crash-stage {} requires --completion published",
                stage.as_str()
            ));
        }
        if stage.requires_reclaim_simulator() && args.reclaim != ReclaimMode::Simulator {
            return Err(format!(
                "--crash-stage {} requires --reclaim simulator",
                stage.as_str()
            ));
        }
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
    // Linux-only orphan guard: if the parent oracle dies, the writer receives
    // SIGKILL instead of surviving as an orphan. This is best-effort process
    // cleanup, not a cgroup/session guarantee.
    #[cfg(target_os = "linux")]
    unsafe {
        let parent_pid = libc::getppid();
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
            eprintln!("CHILD-ERROR prctl(PR_SET_PDEATHSIG) failed");
            return 70;
        }
        if libc::getppid() != parent_pid {
            eprintln!("CHILD-ERROR parent exited before orphan guard was installed");
            return 70;
        }
    }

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

    if !stage_fence(&mut out, args, StageBoundary::Ready, "startup", None) {
        return 70;
    }

    if !recover_completion(&mut journal, &mut out, args) {
        return 70;
    }

    if !stage_fence(
        &mut out,
        args,
        StageBoundary::PostRecovery,
        "recovery",
        None,
    ) {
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
                if !stage_fence(
                    &mut out,
                    args,
                    StageBoundary::PostAdmit,
                    "admit",
                    Some((admission.admission_seq, index, admission.server_message_id)),
                ) {
                    return 70;
                }
                if !write_ack(&mut out, index, &admission, &request) {
                    return 70;
                }
                if !stage_fence(
                    &mut out,
                    args,
                    StageBoundary::PostAck,
                    "admit",
                    Some((admission.admission_seq, index, admission.server_message_id)),
                ) {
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

/// Emit a durable external fence and park so the parent can SIGKILL exactly
/// after this return point. A surviving child exits 70; the parent must prove
/// SIGKILL, never infer it.
fn stage_fence(
    out: &mut impl Write,
    args: &Args,
    stage: StageBoundary,
    context: &str,
    target: Option<(i64, u64, [u8; 16])>,
) -> bool {
    let Some(selected) = args.crash_stages.first().copied() else {
        return true;
    };
    if selected != stage {
        return true;
    }
    let (seq, index, server) = target.unwrap_or((0, u64::MAX, [0u8; 16]));
    let index_field = if index == u64::MAX {
        "-".to_string()
    } else {
        index.to_string()
    };
    let server_field = if server == [0u8; 16] {
        "-".to_string()
    } else {
        hex(&server)
    };
    let line = format!(
        "STAGE {} {} {} {} {} {}\n",
        stage.as_str(),
        context,
        seq,
        index_field,
        server_field,
        now_ms()
    );
    if out.write_all(line.as_bytes()).is_err() || out.flush().is_err() {
        return false;
    }
    // Give the parent's reader time to persist and fsync the STAGE record
    // before the parent sends SIGKILL. The parent kills; this sleep only
    // prevents the child from advancing past the fence if the parent fails.
    thread::sleep(Duration::from_millis(args.stage_hold_ms));
    eprintln!(
        "CHILD-ERROR stage {} survived its hold window",
        stage.as_str()
    );
    let _ = writeln!(out, "ERROR 70 stage-survived {}", stage.as_str());
    let _ = out.flush();
    false
}

struct SeamMarker {
    offset: i64,
}

struct MarkerPipe {
    read_fd: RawFd,
    write_fd: Option<RawFd>,
}

impl MarkerPipe {
    fn new() -> Result<Self, String> {
        let mut fds = [0 as RawFd; 2];
        // SAFETY: pipe2 creates a fresh close-on-exec pipe. Both fds are owned
        // by this struct until the child inherits the write end.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(format!("marker pipe2: {}", std::io::Error::last_os_error()));
        }
        let flags = unsafe { libc::fcntl(fds[1], libc::F_GETFD) };
        if flags < 0 || unsafe { libc::fcntl(fds[1], libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0
        {
            let error = std::io::Error::last_os_error();
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            return Err(format!("marker pipe fd flags: {error}"));
        }
        Ok(Self {
            read_fd: fds[0],
            write_fd: Some(fds[1]),
        })
    }

    fn write_fd(&self) -> RawFd {
        self.write_fd.expect("marker write end exists before spawn")
    }

    fn close_write(&mut self) {
        if let Some(fd) = self.write_fd.take() {
            unsafe {
                libc::close(fd);
            }
        }
    }

    fn read_marker(&self, timeout: Duration) -> Result<Option<SeamMarker>, String> {
        let deadline = Instant::now() + timeout;
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 256];
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
            let mut pollfd = libc::pollfd {
                fd: self.read_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: pollfd points at one valid fd for the call duration.
            let ready = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
            if ready < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(format!("marker poll: {error}"));
            }
            if ready == 0 {
                return Ok(None);
            }
            if pollfd.revents & libc::POLLIN == 0 {
                return Ok(None);
            }
            // SAFETY: chunk is valid writable storage.
            let count = unsafe { libc::read(self.read_fd, chunk.as_mut_ptr().cast(), chunk.len()) };
            if count < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(format!("marker read: {error}"));
            }
            if count == 0 {
                return Ok(None);
            }
            bytes.extend_from_slice(&chunk[..count as usize]);
            if bytes.len() > 512 {
                return Err("marker record too long".into());
            }
            if let Some(end) = bytes.iter().position(|byte| *byte == b'\n') {
                return parse_seam_marker(&bytes[..end]).map(Some);
            }
        }
    }
}

impl Drop for MarkerPipe {
    fn drop(&mut self) {
        self.close_write();
        // SAFETY: read_fd is owned by this struct and closed once.
        unsafe {
            libc::close(self.read_fd);
        }
    }
}

fn parse_seam_marker(line: &[u8]) -> Result<SeamMarker, String> {
    let line = std::str::from_utf8(line).map_err(|_| "marker is not UTF-8".to_string())?;
    let line = line.trim_end_matches(|character| character == '\r' || character == '\n');
    let rest = line
        .strip_prefix("CRASH_SEAM_WAL_HEADER_PARKED offset=")
        .ok_or_else(|| format!("unexpected marker: {line}"))?;
    let offset_text = rest
        .strip_suffix(" wrote=24")
        .ok_or_else(|| format!("marker lacks wrote=24: {line}"))?;
    let offset = offset_text
        .parse::<i64>()
        .map_err(|_| format!("bad marker offset: {offset_text}"))?;
    if offset < 32 {
        return Err(format!("marker offset {offset} is before the WAL header"));
    }
    Ok(SeamMarker { offset })
}

fn validate_wal_marker_offset(wal_path: &Path, offset: i64) -> Result<(), String> {
    let mut file = File::open(wal_path)
        .map_err(|error| format!("open canonical WAL {}: {error}", wal_path.display()))?;
    let mut header = [0u8; 32];
    file.read_exact(&mut header)
        .map_err(|error| format!("read WAL header: {error}"))?;
    let magic = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    if magic != 0x377f_0682 && magic != 0x377f_0683 {
        return Err(format!("unexpected WAL magic {magic:#x}"));
    }
    let page_size = u32::from_be_bytes([header[8], header[9], header[10], header[11]]) as i64;
    if !(512..=65_536).contains(&page_size) || page_size & (page_size - 1) != 0 {
        return Err(format!("invalid WAL page size {page_size}"));
    }
    let frame_size = page_size + 24;
    let relative = offset - 32;
    if relative < 0 || relative % frame_size != 0 {
        return Err(format!(
            "marker offset {offset} is not a 24-byte frame-header offset for page size {page_size}"
        ));
    }
    let length = file
        .metadata()
        .map_err(|error| format!("WAL metadata: {error}"))?
        .len();
    if length < (offset + 24) as u64 {
        return Err(format!(
            "WAL length {length} is shorter than marker header end {}",
            offset + 24
        ));
    }
    file.seek(SeekFrom::Start(offset as u64))
        .map_err(|error| format!("seek WAL frame header: {error}"))?;
    let mut frame_header = [0u8; 24];
    file.read_exact(&mut frame_header)
        .map_err(|error| format!("read WAL frame header: {error}"))?;
    let page_no = u32::from_be_bytes([
        frame_header[0],
        frame_header[1],
        frame_header[2],
        frame_header[3],
    ]);
    let commit_pages = u32::from_be_bytes([
        frame_header[4],
        frame_header[5],
        frame_header[6],
        frame_header[7],
    ]);
    if page_no == 0 || commit_pages == 0 {
        return Err(format!(
            "marker target is not a commit frame header (page_no={page_no}, commit_pages={commit_pages})"
        ));
    }
    Ok(())
}

fn wal_pwrite_preload_path(args: &Args) -> Result<PathBuf, String> {
    let expected = repo_root().join("sqlite-journal/scripts/fixtures/libcrash-wal-pwrite.so");
    let expected = fs::canonicalize(&expected).map_err(|error| {
        format!(
            "evaluation fixture not built at {} ({error}); build scripts/fixtures/crash-wal-pwrite.c first",
            expected.display()
        )
    })?;
    let provided = match &args.wal_pwrite_preload {
        Some(path) => fs::canonicalize(path)
            .map_err(|error| format!("canonicalize --wal-pwrite-preload: {error}"))?,
        None => expected.clone(),
    };
    if provided != expected {
        return Err(format!(
            "--wal-pwrite-preload must be the repository fixture {}; refused {}",
            expected.display(),
            provided.display()
        ));
    }
    if !provided.is_file() {
        return Err(format!(
            "--wal-pwrite-preload is not a regular file: {}",
            provided.display()
        ));
    }
    Ok(provided)
}

fn terminate_child_cleanup(child: &mut Child, timeout: Duration) -> bool {
    match child.try_wait() {
        Ok(Some(_)) => return true,
        Ok(None) => {}
        Err(_) => return false,
    }
    let _ = child.kill();
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {
                if Instant::now() >= deadline {
                    return false;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return false,
        }
    }
}

fn prepare_seam_data(
    args: &Args,
    exe: &Path,
    data_dir: &Path,
    chain_dir: &Path,
    chain_state: &mut ChainState,
) -> Result<(u64, Option<u64>), String> {
    let prepare_dir = chain_dir.join("prepare");
    fs::create_dir_all(&prepare_dir)
        .map_err(|error| format!("prepare dir {}: {error}", prepare_dir.display()))?;
    let canonical_data = fs::canonicalize(data_dir)
        .map_err(|error| format!("canonicalize synthetic data dir: {error}"))?;
    let raw_stdout = prepare_dir.join("child-stdout.raw");
    let stdout = File::create(&raw_stdout).map_err(|error| format!("prepare stdout: {error}"))?;
    let stderr = File::create(prepare_dir.join("child-stderr.log"))
        .map_err(|error| format!("prepare stderr: {error}"))?;
    let prepare_admits = args.completion_batch.max(1).min(64);
    let mut command = Command::new(exe);
    command
        .env_remove("LD_PRELOAD")
        .env_remove("SQLITE_WAL_CRASH_ENABLE")
        .env_remove("SQLITE_WAL_CRASH_PATH")
        .env_remove("SQLITE_WAL_CRASH_FD")
        .env_remove("SQLITE_WAL_CRASH_TIMEOUT_MS")
        .arg("--child")
        .arg("--dir")
        .arg(&canonical_data)
        .arg("--seed")
        .arg(args.seed.to_string())
        .arg("--start-index")
        .arg("0")
        .arg("--completion")
        .arg(args.completion.as_str())
        .arg("--reclaim")
        .arg(args.reclaim.as_str())
        .arg("--completion-batch")
        .arg(args.completion_batch.to_string())
        .arg("--max-admits")
        .arg(prepare_admits.to_string())
        .arg("--max-storage-mb")
        .arg(args.max_storage_mb.to_string())
        .arg("--max-identities")
        .arg(args.max_identities.to_string())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    let mut child = command
        .spawn()
        .map_err(|error| format!("prepare spawn: {error}"))?;
    let deadline = Instant::now() + Duration::from_secs(args.ready_timeout_s.max(30));
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(status)) => {
                return Err(format!("prepare child exited with {status:?}"));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = terminate_child_cleanup(
                        &mut child,
                        Duration::from_secs(args.kill_timeout_s.max(1)),
                    );
                    return Err("prepare child timed out".into());
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(format!("prepare wait: {error}")),
        }
    }

    if !canonical_data.join("journal.db").is_file() {
        return Err("prepare child did not create journal.db".into());
    }
    let oracle_path = prepare_dir.join("oracle.log");
    let raw = fs::read(&raw_stdout)
        .map_err(|error| format!("read prepare stdout {}: {error}", raw_stdout.display()))?;
    let mut oracle =
        File::create(&oracle_path).map_err(|error| format!("prepare oracle create: {error}"))?;
    let header = format!(
        "ORACLE {ORACLE_SCHEMA} {} {} {}\n",
        Uuid::new_v4().simple(),
        now_ms(),
        canonical_data.display()
    );
    oracle
        .write_all(header.as_bytes())
        .map_err(|error| format!("prepare oracle header: {error}"))?;
    oracle
        .write_all(&raw)
        .map_err(|error| format!("prepare oracle body: {error}"))?;
    oracle
        .sync_data()
        .map_err(|error| format!("prepare oracle fsync: {error}"))?;
    let parsed =
        read_oracle_log(&oracle_path).map_err(|error| format!("prepare oracle parse: {error}"))?;
    if !parsed.valid || parsed.child_errors > 0 {
        return Err("prepare oracle log is invalid or contains child errors".into());
    }
    let mut merge_audit = RunAudit::default();
    chain_state.merge_parsed(&parsed, &mut merge_audit);
    if !merge_audit.violations.is_empty() {
        return Err(format!(
            "prepare expectations conflict: {}",
            merge_audit.violations.join("; ")
        ));
    }
    let next_start = parsed
        .acks
        .iter()
        .map(|ack| ack.index)
        .max()
        .map(|index| index.saturating_add(1))
        .unwrap_or(0);
    let last_acked = parsed.acks.iter().map(|ack| ack.index).max();
    Ok((next_start, last_acked))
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
                        "RECOVERED_DONE {} {} {} {}",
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
                if !stage_fence(
                    out,
                    args,
                    StageBoundary::PostPersist,
                    "settle",
                    Some((batch[0].0, u64::MAX, batch[0].1)),
                ) {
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
    if !stage_fence(
        out,
        args,
        StageBoundary::PostPersist,
        "settle",
        Some((batch[0].0, u64::MAX, batch[0].1)),
    ) {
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
    if !stage_fence(
        out,
        args,
        StageBoundary::PostPublish,
        "settle",
        Some((batch[0].0, u64::MAX, batch[0].1)),
    ) {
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
                if !stage_fence(
                    out,
                    args,
                    StageBoundary::PostReclaim,
                    "settle",
                    Some((batch[0].0, u64::MAX, batch[0].1)),
                ) {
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

fn boundary_scope(boundary: Boundary) -> &'static str {
    match boundary {
        Boundary::Stage => "external_after_return_fence_only",
        Boundary::WalPwrite => "synthetic_child_in_flight_wal_commit_frame_header_before_page_data",
        Boundary::Random | Boundary::Count => "random_or_counted_external_kill",
        Boundary::Exact => "exact_hook_not_available",
    }
}

fn stage_for_restart(args: &Args, chain: u64, restart: u64) -> Option<StageBoundary> {
    if args.crash_stages.is_empty() {
        return None;
    }
    let ordinal = chain.saturating_mul(args.restarts).saturating_add(restart) as usize;
    Some(args.crash_stages[ordinal % args.crash_stages.len()])
}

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
    if args.wal_pwrite_seam {
        let harness = repo_root().join("sqlite-journal/harness-data");
        let absolute = if out_dir.is_absolute() {
            out_dir.clone()
        } else {
            repo_root().join(&out_dir)
        };
        let escapes = absolute
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir));
        if escapes || !absolute.starts_with(&harness) {
            eprintln!(
                "crash_oracle: WAL seam out dir must be a new directory under {} (got {})",
                harness.display(),
                absolute.display()
            );
            return 2;
        }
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
    let repo = repo_root();
    let source_hashes = source_hashes(&repo);
    let seam_preload = if args.wal_pwrite_seam {
        match wal_pwrite_preload_path(args) {
            Ok(path) => Some(path),
            Err(error) => {
                eprintln!("crash_oracle: {error}");
                return 2;
            }
        }
    } else {
        None
    };
    let seam_fixture_source = repo.join("sqlite-journal/scripts/fixtures/crash-wal-pwrite.c");
    let cwd = std::env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let command_line = std::env::args().collect::<Vec<_>>();
    let manifest = format!(
        "{{\"harness_version\":{},\"generated_at_ms\":{},\"cwd\":{},\"repo_root\":{},\"command_line\":{},\"source_manifest_sha256\":{},\"source_identity\":\"source_manifest_sha256\",\"binary_sha256\":{},\"runtime_sqlite_version\":{},\"runtime_sqlite_version_number\":{},\"runtime_sqlite_source_id\":{},\"source_files\":{},\"prereg_sha256\":{},\"prereg\":{},\"hammer\":{},\"stress_reserve0\":{},\"reclaim\":{},\"completion\":{},\"runs\":{},\"restarts\":{},\"seed\":{},\"boundary\":{},\"boundary_scope\":{},\"wal_pwrite_seam\":{},\"wal_pwrite_preload\":{},\"wal_pwrite_preload_sha256\":{},\"wal_pwrite_fixture_source_sha256\":{},\"wal_pwrite_timeout_ms\":{},\"wal_pwrite_label\":\"in_flight_wal_commit_frame_header_before_page_data\",\"stage_boundaries\":{},\"unfenced_external_boundaries\":{},\"core_only_boundaries\":{},\"inside_sqlite_commit_covered\":false,\"exact_boundary_available\":false,\"checkpoint_hammer_label\":\"wal_reset_stress_not_production_policy\",\"completion_proof\":\"mark_persisted_then_simulate_publish_admissions\"}}",
        json_string(HARNESS_VERSION),
        now_ms(),
        json_string(&cwd),
        json_string(&repo.display().to_string()),
        string_array(&command_line),
        json_string(&source_manifest_digest(&source_hashes)),
        json_string(&sha256_file(&exe)),
        json_string(rusqlite::version()),
        rusqlite::version_number(),
        json_string(&sqlite_source_id()),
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
        json_string(boundary_scope(args.boundary)),
        args.wal_pwrite_seam,
        seam_preload
            .as_ref()
            .map(|path| json_string(&path.display().to_string()))
            .unwrap_or_else(|| "null".to_string()),
        seam_preload
            .as_ref()
            .map(|path| json_string(&sha256_file(path)))
            .unwrap_or_else(|| "null".to_string()),
        json_string(&sha256_file(&seam_fixture_source)),
        args.wal_pwrite_timeout_ms,
        string_array(
            &args
                .crash_stages
                .iter()
                .map(|stage| stage.as_str().to_string())
                .collect::<Vec<_>>(),
        ),
        string_array(
            &UNFENCED_EXTERNAL_BOUNDARIES
                .iter()
                .map(|boundary| boundary.to_string())
                .collect::<Vec<_>>(),
        ),
        string_array(
            &CORE_ONLY_BOUNDARIES
                .iter()
                .map(|boundary| boundary.to_string())
                .collect::<Vec<_>>(),
        ),
    );
    if let Err(error) = fs::write(out_dir.join("manifest.json"), manifest) {
        eprintln!("crash_oracle: manifest write failed: {error}");
        return 2;
    }
    let mut total = Totals::default();
    let mut chain_summaries: Vec<String> = Vec::new();
    let requested_stages: BTreeSet<String> = args
        .crash_stages
        .iter()
        .map(|stage| stage.as_str().to_string())
        .collect();
    let mut covered_stages: BTreeSet<String> = BTreeSet::new();
    let mut run_failed = false;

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
        let mut chain_state = ChainState::default();
        let mut next_start = 0u64;
        let mut last_acked: Option<u64> = None;
        let data_dir = if args.wal_pwrite_seam {
            match prepare_seam_data(args, &exe, &data_dir, &chain_dir, &mut chain_state) {
                Ok((prepared_next, prepared_acked)) => {
                    next_start = prepared_next;
                    last_acked = prepared_acked;
                }
                Err(error) => {
                    eprintln!("crash_oracle: WAL seam prepare failed: {error}");
                    return 2;
                }
            }
            match fs::canonicalize(&data_dir) {
                Ok(path) => path,
                Err(error) => {
                    eprintln!("crash_oracle: canonicalize seam data dir: {error}");
                    return 2;
                }
            }
        } else {
            data_dir
        };
        let mut known_max_seq = 0i64;
        for restart in 0..args.restarts {
            let restart_dir = chain_dir.join(format!("restart-{restart:02}"));
            if let Err(error) = fs::create_dir_all(&restart_dir) {
                eprintln!("crash_oracle: restart dir: {error}");
                return 2;
            }
            let oracle_path = restart_dir.join("oracle.log");
            let stage = stage_for_restart(args, chain, restart);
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
                stage,
                seam_preload.as_deref(),
                &mut chain_state,
            );
            total.absorb(&audit);
            if audit.stage_hit
                && audit.stage_kill_proven
                && audit.stage_state_ok
                && audit.violations.is_empty()
                && let Some(stage) = stage
            {
                covered_stages.insert(stage.as_str().to_string());
            }
            if let Err(error) = fs::write(
                restart_dir.join("audit.json"),
                audit.to_json(chain, restart),
            ) {
                eprintln!("crash_oracle: audit write failed: {error}");
                return 2;
            }
            if audit.failed || !audit.kill_proven || audit.normal_exit_before_kill {
                run_failed = true;
                break;
            }
            known_max_seq = known_max_seq.max(audit.max_recovered_seq);
            if let Some(max_index) = audit.max_acked_index {
                next_start = max_index.saturating_add(1);
                last_acked = Some(max_index);
            } else {
                // No ack means the run is invalid; do not silently advance.
                next_start = next_start.max(args.start_index);
            }
        }
        if let Err(error) = fs::write(
            chain_dir.join("chain-oracle.json"),
            format!(
                "{{\"chain\":{chain},\"expected_acks\":{},\"expected_done\":{},\"observed_rows\":{},\"budget_exceeded\":{},\"max_chain_rows\":{},\"expectations_sha256\":{}}}",
                chain_state.acks.len(),
                chain_state.done.len(),
                chain_state.observed.len(),
                chain_state.budget_exceeded,
                MAX_CHAIN_ROWS,
                json_string(&chain_state.expectations_digest()),
            ),
        ) {
            eprintln!("crash_oracle: chain-oracle write failed: {error}");
            return 2;
        }
        chain_summaries.push(format!(
            "{{\"chain\":{chain},\"next_start\":{next_start},\"restarts\":{},\"expected_acks\":{},\"expected_done\":{},\"observed_rows\":{}}}",
            args.restarts,
            chain_state.acks.len(),
            chain_state.done.len(),
            chain_state.observed.len(),
        ));
        if run_failed {
            break;
        }
    }

    let boundary_exact_available = false;
    let unhit_stages: Vec<String> = requested_stages
        .difference(&covered_stages)
        .cloned()
        .collect();
    let stage_coverage_complete = !requested_stages.is_empty() && unhit_stages.is_empty();
    let mut unhit_boundaries = unhit_stages
        .iter()
        .map(|stage| format!("stage:{stage}"))
        .collect::<Vec<_>>();
    unhit_boundaries.extend(
        UNFENCED_EXTERNAL_BOUNDARIES
            .iter()
            .map(|boundary| boundary.to_string()),
    );
    unhit_boundaries.extend(
        CORE_ONLY_BOUNDARIES
            .iter()
            .map(|boundary| boundary.to_string()),
    );
    let status = if total.violations > 0 || total.failed_runs > 0 {
        "fail"
    } else if args.boundary == Boundary::Stage {
        if args.acceptance || !stage_coverage_complete {
            "incomplete_boundary_exact"
        } else {
            "exploratory_stage_fences"
        }
    } else if args.boundary == Boundary::WalPwrite {
        if total.wal_seam_runs > 0
            && total.wal_seam_hits == total.wal_seam_runs
            && total.wal_seam_sigkills == total.wal_seam_runs
        {
            "exploratory_wal_pwrite_seam"
        } else {
            "incomplete_wal_pwrite_seam"
        }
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
        "pass"
        | "stress_pass_not_policy_evidence"
        | "exploratory"
        | "exploratory_stage_fences"
        | "exploratory_wal_pwrite_seam" => 0,
        "incomplete" | "incomplete_boundary_exact" | "incomplete_wal_pwrite_seam" => 2,
        _ => 1,
    };
    let summary = format!(
        "{{\"engine\":\"sqlite-journal\",\"harness_version\":{},\"status\":{},\"boundary_label\":{},\"boundary_scope\":{},\"exact_boundary_coverage\":{},\"boundary_exact_available\":{},\"hammer\":{},\"stress_reserve0\":{},\"reclaim\":{},\"completion\":{},\"runs\":{},\"restarts_per_run\":{},\"seed\":{},\"stage_expected\":{},\"stage_covered\":{},\"stage_unhit\":{},\"unhit_boundaries\":{},\"inside_sqlite_commit_covered\":false,\"stage_runs\":{},\"stage_hits\":{},\"stage_kills\":{},\"stage_state_violations\":{},\"stage_coverage_note\":\"post-persist/post-publish/post-reclaim are sampled batch targets, not whole-batch proof\",\"chains\":[{}],\"acks\":{},\"duplicates\":{},\"persisted\":{},\"published\":{},\"recovered_unacked\":{},\"recovered_completed_unacked\":{},\"reclaimed_observed\":{},\"proven_kills\":{},\"failed_runs\":{},\"violations\":{},\"ack_uuid_mismatches\":{},\"payload_byte_mismatches\":{},\"completion_proof_missing\":{},\"second_canonical_ids\":{},\"cumulative_acks\":{},\"cumulative_done\":{},\"cumulative_observed_rows\":{},\"cumulative_acks_audited\":{},\"cumulative_done_audited\":{},\"prior_rows_reaudited\":{},\"durable_published_evidence\":{},\"payload_reverified\":{},\"payload_reclaimed_with_proof\":{},\"payload_missing_without_proof\":{},\"quarantined_acked\":{},\"quarantined_unacked\":{},\"acked_not_completed\":{},\"unacked_recovered_commits\":{},\"prior_observation_violations\":{},\"recovery_done_observed\":{},\"recovery_done_proof_missing\":{},\"wal_seam_label\":\"in_flight_wal_commit_frame_header_before_page_data\",\"wal_seam_runs\":{},\"wal_seam_hits\":{},\"wal_seam_sigkills\":{},\"wal_seam_fixture_timeout_86\":{},\"wal_seam_missing_marker\":{},\"chain_budget_exceeded\":{},\"exact_boundary_note\":\"stage fences are external after-return boundaries; wal-pwrite-seam covers one actual in-flight WAL 24-byte commit-frame-header write before page data only, not every inside-commit/WAL phase; random/count kills are labelled and exact coverage remains incomplete\"}}",
        json_string(HARNESS_VERSION),
        json_string(status),
        json_string(args.boundary.as_str()),
        json_string(boundary_scope(args.boundary)),
        args.boundary == Boundary::Exact && boundary_exact_available,
        boundary_exact_available,
        args.hammer,
        args.stress_reserve0,
        json_string(args.reclaim.as_str()),
        json_string(args.completion.as_str()),
        args.runs,
        args.restarts,
        args.seed,
        string_array(
            &requested_stages
                .iter()
                .map(|stage| stage.to_string())
                .collect::<Vec<_>>(),
        ),
        string_array(
            &covered_stages
                .iter()
                .map(|stage| stage.to_string())
                .collect::<Vec<_>>(),
        ),
        string_array(&unhit_stages),
        string_array(&unhit_boundaries),
        total.stage_runs,
        total.stage_hits,
        total.stage_kills,
        total.stage_state_violations,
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
        total.cumulative_acks,
        total.cumulative_done,
        total.cumulative_observed_rows,
        total.cumulative_acks_audited,
        total.cumulative_done_audited,
        total.prior_rows_reaudited,
        total.durable_published_evidence,
        total.payload_reverified,
        total.payload_reclaimed_with_proof,
        total.payload_missing_without_proof,
        total.quarantined_acked,
        total.quarantined_unacked,
        total.acked_not_completed,
        total.unacked_recovered_commits,
        total.prior_observation_violations,
        total.recovery_done_observed,
        total.recovery_done_proof_missing,
        total.wal_seam_runs,
        total.wal_seam_hits,
        total.wal_seam_sigkills,
        total.wal_seam_fixture_timeout_86,
        total.wal_seam_missing_marker,
        total.chain_budget_exceeded,
    );
    if let Err(error) = fs::write(out_dir.join("crash-summary.json"), &summary) {
        eprintln!("crash_oracle: crash-summary write failed: {error}");
        return 2;
    }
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
    stage: Option<StageBoundary>,
    seam_preload: Option<&Path>,
    chain_state: &mut ChainState,
) -> RunAudit {
    let mut audit = RunAudit {
        chain,
        restart,
        data_dir: data_dir.display().to_string(),
        start_index,
        stage_expected: stage.map(|stage| stage.as_str().to_string()),
        ..RunAudit::default()
    };
    let seam_mode = seam_preload.is_some();
    if seam_mode {
        audit.wal_seam_attempted = true;
    }
    let mut seam_pipe = if seam_mode {
        match MarkerPipe::new() {
            Ok(pipe) => Some(pipe),
            Err(error) => {
                audit
                    .violations
                    .push(format!("WAL seam marker pipe: {error}"));
                audit.wal_seam_result = Some("marker_pipe_failed".into());
                audit.failed = true;
                return audit;
            }
        }
    } else {
        None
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
    if let (Some(preload), Some(pipe)) = (seam_preload, seam_pipe.as_ref()) {
        let wal_path = data_dir.join("journal.db-wal");
        let fixture_timeout_ms = args.wal_pwrite_timeout_ms.saturating_sub(1_000).max(1);
        for key in [
            "SQLITE_WAL_CRASH_ENABLE",
            "SQLITE_WAL_CRASH_PATH",
            "SQLITE_WAL_CRASH_FD",
            "SQLITE_WAL_CRASH_TIMEOUT_MS",
        ] {
            command.env_remove(key);
        }
        command
            .env_remove("LD_PRELOAD")
            .env("LD_PRELOAD", preload.as_os_str())
            .env("SQLITE_WAL_CRASH_ENABLE", "1")
            .env("SQLITE_WAL_CRASH_PATH", wal_path.as_os_str())
            .env("SQLITE_WAL_CRASH_FD", pipe.write_fd().to_string())
            .env(
                "SQLITE_WAL_CRASH_TIMEOUT_MS",
                fixture_timeout_ms.to_string(),
            );
    }
    if let Some(stage) = stage {
        command
            .arg("--crash-stage")
            .arg(stage.as_str())
            .arg("--stage-hold-ms")
            .arg(args.stage_hold_ms.to_string());
    }
    if restart > 0 || start_index > 0 || seam_mode {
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
    if let Some(pipe) = seam_pipe.as_mut() {
        // The child owns the write end; closing ours makes hang-up meaningful.
        pipe.close_write();
    }
    let _pid = child.id();
    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            audit.violations.push("child stdout missing".into());
            audit.failed = true;
            let kill_outcome = kill_and_prove(
                &mut child,
                Duration::from_secs(args.kill_timeout_s),
                &mut audit,
            );
            audit.kill_proven = kill_outcome;
            if kill_outcome {
                audit.proven_kill = true;
            }
            return audit;
        }
    };
    let ready = Arc::new(AtomicBool::new(false));
    let stage_synced = Arc::new(AtomicBool::new(false));
    let log_failed = Arc::new(AtomicBool::new(false));
    let ack_count = Arc::new(AtomicU64::new(0));
    let done_count = Arc::new(AtomicU64::new(0));
    let invalid_count = Arc::new(AtomicU64::new(0));
    let reader = spawn_oracle_reader(
        stdout,
        oracle_file.clone(),
        ready.clone(),
        stage_synced.clone(),
        log_failed.clone(),
        ack_count.clone(),
        done_count.clone(),
        invalid_count.clone(),
    );

    if !seam_mode {
        let ready_deadline = Instant::now() + Duration::from_secs(args.ready_timeout_s.max(1));
        while !ready.load(Ordering::SeqCst)
            && !log_failed.load(Ordering::SeqCst)
            && Instant::now() < ready_deadline
        {
            thread::sleep(Duration::from_millis(2));
        }
        if log_failed.load(Ordering::SeqCst) {
            audit
                .violations
                .push("oracle log write/fsync failed before child readiness".into());
            audit.failed = true;
            let kill_outcome = kill_and_prove(
                &mut child,
                Duration::from_secs(args.kill_timeout_s),
                &mut audit,
            );
            audit.kill_proven = kill_outcome;
            if kill_outcome {
                audit.proven_kill = true;
                let _ = reader.join();
            }
            return audit;
        }
        if !ready.load(Ordering::SeqCst) {
            audit.violations.push("child readiness timeout".into());
            audit.failed = true;
            let kill_outcome = kill_and_prove(
                &mut child,
                Duration::from_secs(args.kill_timeout_s),
                &mut audit,
            );
            audit.kill_proven = kill_outcome;
            if kill_outcome {
                audit.proven_kill = true;
                let _ = reader.join();
            }
            return audit;
        }
    }

    if seam_mode {
        let pipe = seam_pipe.as_ref().expect("seam pipe");
        let marker_result = pipe.read_marker(Duration::from_millis(args.wal_pwrite_timeout_ms));
        let marker = match marker_result {
            Ok(Some(marker)) => marker,
            other => {
                let error = match other {
                    Err(error) => Some(error),
                    _ => None,
                };
                let status = child.try_wait().ok().flatten();
                let exit_code = status.as_ref().and_then(|status| status.code());
                let result = if exit_code == Some(86) {
                    audit.wal_seam_fixture_exit86 = true;
                    "fixture_timeout_exit_86"
                } else if status.is_some() {
                    "child_exit_before_marker"
                } else {
                    audit.wal_seam_missing_marker = true;
                    "missing_marker_timeout"
                };
                audit.wal_seam_result = Some(result.to_string());
                audit.violations.push(match error {
                    Some(error) => format!("WAL seam marker error: {error}"),
                    None => format!(
                        "WAL seam marker not observed ({}); not a crash result",
                        result
                    ),
                });
                audit.failed = true;
                let reaped = terminate_child_cleanup(
                    &mut child,
                    Duration::from_secs(args.kill_timeout_s.max(1)),
                );
                if reaped {
                    let _ = reader.join();
                }
                return audit;
            }
        };
        let wal_path = data_dir.join("journal.db-wal");
        if let Err(error) = validate_wal_marker_offset(&wal_path, marker.offset) {
            audit.wal_seam_result = Some("marker_invalid".into());
            audit
                .violations
                .push(format!("WAL seam marker validation failed: {error}"));
            audit.failed = true;
            let reaped = terminate_child_cleanup(
                &mut child,
                Duration::from_secs(args.kill_timeout_s.max(1)),
            );
            if reaped {
                let _ = reader.join();
            }
            return audit;
        }
        audit.wal_seam_marker_offset = Some(marker.offset);
        audit.wal_seam_marker_valid = true;
        audit.wal_seam_hit = true;
        audit.wal_seam_ready_observed = ready.load(Ordering::SeqCst);
        audit.wal_seam_ack_observed = ack_count.load(Ordering::SeqCst) > 0;
        audit.wal_seam_result = Some("hit_sigkill_pending".into());
        audit.kill_delay_ms = 0;
    } else if let Some(stage) = stage {
        let stage_deadline = Instant::now() + Duration::from_secs(args.ack_timeout_s.max(1));
        while !stage_synced.load(Ordering::SeqCst)
            && !log_failed.load(Ordering::SeqCst)
            && Instant::now() < stage_deadline
        {
            if let Ok(Some(status)) = child.try_wait() {
                audit.violations.push(format!(
                    "child exited before stage kill (status {:?})",
                    status
                ));
                audit.failed = true;
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        if !stage_synced.load(Ordering::SeqCst) && !log_failed.load(Ordering::SeqCst) {
            audit.violations.push(format!(
                "stage fence {} was not observed before timeout",
                stage.as_str()
            ));
            audit.failed = true;
        }
        // The fence record is durable in the oracle log and the child is parked
        // there. Kill immediately; a kill delay would blur the boundary.
        audit.kill_delay_ms = 0;
    } else {
        let ack_deadline = Instant::now() + Duration::from_secs(args.ack_timeout_s.max(1));
        while ack_count.load(Ordering::SeqCst) < args.kill_after_acks
            && !log_failed.load(Ordering::SeqCst)
            && Instant::now() < ack_deadline
        {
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
            while done_count.load(Ordering::SeqCst) < target_dones
                && !log_failed.load(Ordering::SeqCst)
                && Instant::now() < done_deadline
            {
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
    }
    if log_failed.load(Ordering::SeqCst) {
        if seam_mode {
            audit.wal_seam_result = Some("log_failed_before_kill".into());
        }
        audit
            .violations
            .push("oracle log write/fsync failed while the child was running".into());
        audit.failed = true;
        let kill_outcome = kill_and_prove(
            &mut child,
            Duration::from_secs(args.kill_timeout_s),
            &mut audit,
        );
        audit.kill_proven = kill_outcome;
        if kill_outcome {
            audit.proven_kill = true;
            let _ = reader.join();
        }
        return audit;
    }
    if stage.is_some() && ack_count.load(Ordering::SeqCst) < args.min_acks {
        audit.violations.push(format!(
            "child produced {} acks, below minimum {}",
            ack_count.load(Ordering::SeqCst),
            args.min_acks
        ));
    }
    let kill_outcome = kill_and_prove(
        &mut child,
        Duration::from_secs(args.kill_timeout_s),
        &mut audit,
    );
    audit.kill_proven = kill_outcome;
    if seam_mode {
        audit.wal_seam_sigkill_proven = kill_outcome;
        audit.wal_seam_result = Some(
            if kill_outcome {
                "hit_sigkill"
            } else {
                "hit_sigkill_unproven"
            }
            .to_string(),
        );
    }
    if !kill_outcome {
        audit.failed = true;
        audit.normal_exit_before_kill = true;
        // Termination is unproven. Do not join the stdout reader, sync, parse,
        // reopen, or audit: the child may still own the authority. The parent
        // aborts the campaign so PR_SET_PDEATHSIG can reclaim the child.
        return audit;
    }
    audit.proven_kill = true;
    let _ = reader.join();
    {
        let log = oracle_file.lock().expect("oracle lock");
        if log.sync_data().is_err() {
            audit
                .violations
                .push("oracle log final fsync failed".into());
            audit.failed = true;
            return audit;
        }
    }
    if log_failed.load(Ordering::SeqCst) {
        audit
            .violations
            .push("oracle log write/fsync failed during the run".into());
        audit.failed = true;
        return audit;
    }
    audit.acks_at_kill = ack_count.load(Ordering::SeqCst);
    audit.normal_exit_before_kill = false;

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
    if seam_mode {
        audit.wal_seam_ready_observed = parsed.ready;
        audit.wal_seam_ack_observed = !parsed.acks.is_empty();
    }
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
    let audit_result = audit_recovered(
        &journal,
        &diagnostic,
        &parsed,
        &recovered,
        args,
        prior_max_seq,
        chain_state,
    );
    audit.merge(audit_result);
    audit_stage(&parsed, &recovered, stage, args, &mut audit);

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
    stage_synced: Arc<AtomicBool>,
    log_failed: Arc<AtomicBool>,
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
                    let persisted = {
                        let mut log = oracle_file.lock().expect("oracle lock");
                        let write_result = if accepted {
                            writeln!(log, "{line}")
                        } else {
                            invalid_count.fetch_add(1, Ordering::SeqCst);
                            let escaped = line.replace('\n', " ");
                            writeln!(log, "INVALID {escaped}")
                        };
                        write_result.and_then(|()| log.sync_data())
                    };
                    if persisted.is_err() {
                        log_failed.store(true, Ordering::SeqCst);
                        break;
                    }
                    if accepted {
                        if line.starts_with("READY ") {
                            ready.store(true, Ordering::SeqCst);
                        } else if line.starts_with("ACK ") {
                            ack_count.fetch_add(1, Ordering::SeqCst);
                        } else if line.starts_with("DONE ") {
                            done_count.fetch_add(1, Ordering::SeqCst);
                        } else if line.starts_with("STAGE ") {
                            // Released only after the record was written and
                            // fsync'd above.
                            stage_synced.store(true, Ordering::SeqCst);
                        }
                    }
                }
            }
        }
    })
}

fn kill_and_prove(child: &mut Child, timeout: Duration, audit: &mut RunAudit) -> bool {
    use std::os::unix::process::ExitStatusExt;

    // Never signal a child that this process has already reaped. `try_wait`
    // owns the wait status; only a still-running Child may receive `kill`.
    match child.try_wait() {
        Ok(Some(status)) => {
            audit.exit = format!("exit({:?})", status.code());
            if status.code() == Some(86) {
                audit.wal_seam_fixture_exit86 = true;
            }
            audit.violations.push(format!(
                "child exited before SIGKILL was sent (status {:?})",
                status
            ));
            return false;
        }
        Ok(None) => {}
        Err(error) => {
            audit
                .violations
                .push(format!("wait before SIGKILL failed: {error}"));
            return false;
        }
    }

    // Use the owned Child handle, never a raw numeric PID. On Linux this is
    // still a `kill(2)` under the hood, but std owns the pid/status pairing and
    // we only call it while `try_wait` reports None.
    if let Err(error) = child.kill() {
        match child.try_wait() {
            Ok(Some(status)) => {
                audit.violations.push(format!(
                    "child exited before SIGKILL delivery (status {:?})",
                    status
                ));
            }
            Ok(None) => audit.violations.push(format!(
                "owned Child::kill failed while the child was still running: {error}"
            )),
            Err(wait_error) => audit.violations.push(format!(
                "owned Child::kill failed and wait failed: {error}; {wait_error}"
            )),
        }
        return false;
    }

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.signal() == Some(libc::SIGKILL) {
                    audit.exit = format!("sigkill({:?})", status.signal());
                    return true;
                }
                audit.exit = format!("exit({:?})", status.code());
                if status.code() == Some(86) {
                    audit.wal_seam_fixture_exit86 = true;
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

#[derive(Default, Clone, PartialEq, Eq)]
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

#[derive(Default, Clone, PartialEq, Eq)]
struct Milestone {
    admission_seq: i64,
    server: [u8; 16],
    fingerprint: [u8; 32],
    wall_ms: i64,
}

#[derive(Clone)]
struct ObservedRow {
    state: i64,
    stream_seq: i64,
    server: [u8; 16],
    fingerprint: [u8; 32],
    scope_digest: [u8; 32],
    payload_sha256: Option<[u8; 32]>,
    payload_len: Option<u64>,
}

/// Cumulative external expectations for one journal chain. The parent keeps
/// this across restarts so every earlier ACK/DONE is re-audited against the
/// reopened authority, not just the records from the latest child.
#[derive(Default)]
struct ChainState {
    acks: BTreeMap<i64, AckRecord>,
    done: BTreeMap<i64, Milestone>,
    observed: BTreeMap<i64, ObservedRow>,
    budget_exceeded: bool,
}

impl ChainState {
    fn merge_parsed(&mut self, parsed: &ParsedOracle, audit: &mut RunAudit) {
        for ack in &parsed.acks {
            if let Some(previous) = self.acks.get(&ack.admission_seq) {
                if previous != ack {
                    audit.prior_observation_violations += 1;
                    audit.violations.push(format!(
                        "cumulative ACK {} changed across restarts",
                        ack.admission_seq
                    ));
                }
                continue;
            }
            if self.acks.len() >= MAX_CHAIN_ROWS {
                self.note_budget(audit);
                continue;
            }
            self.acks.insert(ack.admission_seq, ack.clone());
        }
        for milestone in &parsed.done {
            if let Some(previous) = self.done.get(&milestone.admission_seq) {
                if previous != milestone {
                    audit.prior_observation_violations += 1;
                    audit.violations.push(format!(
                        "cumulative DONE {} changed across restarts",
                        milestone.admission_seq
                    ));
                }
                continue;
            }
            if self.done.len() >= MAX_CHAIN_ROWS {
                self.note_budget(audit);
                continue;
            }
            self.done.insert(milestone.admission_seq, milestone.clone());
        }
    }

    fn observe_recovered(&mut self, recovered: &Recovered, audit: &mut RunAudit) {
        for (seq, row) in &recovered.rows {
            if !self.observed.contains_key(seq) && self.observed.len() >= MAX_CHAIN_ROWS {
                self.note_budget(audit);
                continue;
            }
            self.observed.insert(*seq, ObservedRow::from_row(row));
        }
    }

    fn note_budget(&mut self, audit: &mut RunAudit) {
        if !self.budget_exceeded {
            self.budget_exceeded = true;
            audit.chain_budget_exceeded = true;
            audit.violations.push(format!(
                "cumulative chain oracle exceeded {} rows; refusing to truncate expectations",
                MAX_CHAIN_ROWS
            ));
        }
    }

    fn expectations_digest(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"peroxo.crash-chain-expectations.v1\0ack\0");
        for (seq, ack) in &self.acks {
            hasher.update(seq.to_string().as_bytes());
            hasher.update(b"\0");
            hasher.update(ack.index.to_string().as_bytes());
            hasher.update(b"\0");
            hasher.update(ack.stream_seq.to_string().as_bytes());
            hasher.update(b"\0");
            hasher.update(ack.canonical_timestamp_ms.to_string().as_bytes());
            hasher.update(b"\0");
            hasher.update(&ack.server);
            hasher.update(&ack.fingerprint);
            hasher.update(ack.content_len.to_string().as_bytes());
            hasher.update(b"\0");
            hasher.update(&ack.content_sha256);
        }
        hasher.update(b"\0done\0");
        for (seq, done) in &self.done {
            hasher.update(seq.to_string().as_bytes());
            hasher.update(b"\0");
            hasher.update(&done.server);
            hasher.update(&done.fingerprint);
        }
        hasher.update(b"\0observed\0");
        for (seq, row) in &self.observed {
            hasher.update(seq.to_string().as_bytes());
            hasher.update(b"\0");
            hasher.update(row.state.to_string().as_bytes());
            hasher.update(b"\0");
            hasher.update(row.stream_seq.to_string().as_bytes());
            hasher.update(b"\0");
            hasher.update(&row.server);
            hasher.update(&row.fingerprint);
            hasher.update(&row.scope_digest);
            if let Some(payload) = row.payload_sha256 {
                hasher.update(&payload);
            } else {
                hasher.update(b"reclaimed\0");
            }
            if let Some(length) = row.payload_len {
                hasher.update(length.to_string().as_bytes());
            }
        }
        hex(&hasher.finalize())
    }
}

impl ObservedRow {
    fn from_row(row: &PendingEnvelope) -> Self {
        Self {
            state: row.state,
            stream_seq: row.stream_seq,
            server: row.server_message_id,
            fingerprint: row.payload_fingerprint,
            scope_digest: row_scope_digest(row),
            payload_sha256: row.envelope.as_ref().map(|bytes| sha256_bytes(bytes)),
            payload_len: row.envelope.as_ref().map(|bytes| bytes.len() as u64),
        }
    }
}

#[derive(Default, Clone)]
struct RetryRecord {
    index: u64,
    kind: String,
    result: String,
    admission_seq: i64,
    server: [u8; 16],
}

#[derive(Default, Clone)]
struct StageRecord {
    stage: String,
    context: String,
    target_seq: i64,
    target_index: Option<u64>,
    server: Option<[u8; 16]>,
    wall_ms: i64,
}

#[derive(Default)]
struct ParsedOracle {
    valid: bool,
    errors: Vec<String>,
    ready: bool,
    stage: Option<StageRecord>,
    acks: Vec<AckRecord>,
    duplicates: Vec<AckRecord>,
    persisted: Vec<Milestone>,
    done: Vec<Milestone>,
    recovered_done: Vec<Milestone>,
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
    stage_expected: Option<String>,
    stage_observed: Option<String>,
    stage_context: Option<String>,
    stage_scope: Option<String>,
    stage_target_seq: Option<i64>,
    stage_target_index: Option<u64>,
    stage_target_state: Option<i64>,
    stage_hit: bool,
    stage_state_ok: bool,
    stage_kill_proven: bool,
    violations: Vec<String>,
    retry_violations: Vec<String>,
    ack_uuid_mismatches: u64,
    payload_byte_mismatches: u64,
    completion_proof_missing: u64,
    second_canonical_ids: u64,
    cumulative_acks: u64,
    cumulative_done: u64,
    cumulative_observed_rows: u64,
    cumulative_acks_audited: u64,
    cumulative_done_audited: u64,
    prior_rows_reaudited: u64,
    durable_published_evidence: u64,
    payload_reverified: u64,
    payload_reclaimed_with_proof: u64,
    payload_missing_without_proof: u64,
    quarantined_acked: u64,
    quarantined_unacked: u64,
    acked_not_completed: u64,
    unacked_recovered_commits: u64,
    prior_observation_violations: u64,
    recovery_done_observed: u64,
    recovery_done_proof_missing: u64,
    wal_seam_attempted: bool,
    wal_seam_hit: bool,
    wal_seam_marker_offset: Option<i64>,
    wal_seam_marker_valid: bool,
    wal_seam_sigkill_proven: bool,
    wal_seam_fixture_exit86: bool,
    wal_seam_missing_marker: bool,
    wal_seam_ready_observed: bool,
    wal_seam_ack_observed: bool,
    wal_seam_result: Option<String>,
    chain_budget_exceeded: bool,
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
        self.cumulative_acks += other.cumulative_acks;
        self.cumulative_done += other.cumulative_done;
        self.cumulative_observed_rows += other.cumulative_observed_rows;
        self.cumulative_acks_audited += other.cumulative_acks_audited;
        self.cumulative_done_audited += other.cumulative_done_audited;
        self.prior_rows_reaudited += other.prior_rows_reaudited;
        self.durable_published_evidence += other.durable_published_evidence;
        self.payload_reverified += other.payload_reverified;
        self.payload_reclaimed_with_proof += other.payload_reclaimed_with_proof;
        self.payload_missing_without_proof += other.payload_missing_without_proof;
        self.quarantined_acked += other.quarantined_acked;
        self.quarantined_unacked += other.quarantined_unacked;
        self.acked_not_completed += other.acked_not_completed;
        self.unacked_recovered_commits += other.unacked_recovered_commits;
        self.prior_observation_violations += other.prior_observation_violations;
        self.recovery_done_observed += other.recovery_done_observed;
        self.recovery_done_proof_missing += other.recovery_done_proof_missing;
        self.wal_seam_attempted |= other.wal_seam_attempted;
        self.wal_seam_hit |= other.wal_seam_hit;
        self.wal_seam_marker_valid |= other.wal_seam_marker_valid;
        self.wal_seam_sigkill_proven |= other.wal_seam_sigkill_proven;
        self.wal_seam_fixture_exit86 |= other.wal_seam_fixture_exit86;
        self.wal_seam_missing_marker |= other.wal_seam_missing_marker;
        self.wal_seam_ready_observed |= other.wal_seam_ready_observed;
        self.wal_seam_ack_observed |= other.wal_seam_ack_observed;
        if self.wal_seam_marker_offset.is_none() {
            self.wal_seam_marker_offset = other.wal_seam_marker_offset;
        }
        if self.wal_seam_result.is_none() {
            self.wal_seam_result = other.wal_seam_result;
        }
        self.chain_budget_exceeded |= other.chain_budget_exceeded;
        self.violations.extend(other.violations);
        if other.failed {
            self.failed = true;
        }
    }
    fn to_json(&self, chain: u64, restart: u64) -> String {
        format!(
            "{{\"chain\":{chain},\"restart\":{restart},\"data_dir\":{},\"start_index\":{},\"acks\":{},\"duplicates\":{},\"persisted\":{},\"published\":{},\"recovered_rows\":{},\"recovered_unacked\":{},\"recovered_completed_unacked\":{},\"reclaimed_observed\":{},\"identity_rows\":{},\"pending_rows\":{},\"acks_at_kill\":{},\"kill_proven\":{},\"proven_kill\":{},\"normal_exit_before_kill\":{},\"log_valid\":{},\"discovery_truncated\":{},\"failed\":{},\"max_acked_index\":{},\"max_acked_seq\":{},\"kill_delay_ms\":{},\"exit\":{},\"stage_expected\":{},\"stage_observed\":{},\"stage_context\":{},\"stage_scope\":{},\"stage_target_seq\":{},\"stage_target_index\":{},\"stage_target_state\":{},\"stage_hit\":{},\"stage_state_ok\":{},\"stage_kill_proven\":{},\"ack_uuid_mismatches\":{},\"payload_byte_mismatches\":{},\"completion_proof_missing\":{},\"second_canonical_ids\":{},\"cumulative_acks\":{},\"cumulative_done\":{},\"cumulative_observed_rows\":{},\"cumulative_acks_audited\":{},\"cumulative_done_audited\":{},\"prior_rows_reaudited\":{},\"durable_published_evidence\":{},\"payload_reverified\":{},\"payload_reclaimed_with_proof\":{},\"payload_missing_without_proof\":{},\"quarantined_acked\":{},\"quarantined_unacked\":{},\"acked_not_completed\":{},\"unacked_recovered_commits\":{},\"prior_observation_violations\":{},\"recovery_done_observed\":{},\"recovery_done_proof_missing\":{},\"wal_seam_attempted\":{},\"wal_seam_hit\":{},\"wal_seam_marker_offset\":{},\"wal_seam_marker_valid\":{},\"wal_seam_sigkill_proven\":{},\"wal_seam_fixture_exit86\":{},\"wal_seam_missing_marker\":{},\"wal_seam_ready_observed\":{},\"wal_seam_ack_observed\":{},\"wal_seam_result\":{},\"chain_budget_exceeded\":{},\"violations\":{},\"retry_violations\":{}}}",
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
            json_opt_u64(self.max_acked_index),
            json_opt_i64(self.max_acked_seq),
            self.kill_delay_ms,
            json_string(&self.exit),
            json_opt_string(self.stage_expected.as_deref()),
            json_opt_string(self.stage_observed.as_deref()),
            json_opt_string(self.stage_context.as_deref()),
            json_opt_string(self.stage_scope.as_deref()),
            json_opt_i64(self.stage_target_seq),
            json_opt_u64(self.stage_target_index),
            json_opt_i64(self.stage_target_state),
            self.stage_hit,
            self.stage_state_ok,
            self.stage_kill_proven,
            self.ack_uuid_mismatches,
            self.payload_byte_mismatches,
            self.completion_proof_missing,
            self.second_canonical_ids,
            self.cumulative_acks,
            self.cumulative_done,
            self.cumulative_observed_rows,
            self.cumulative_acks_audited,
            self.cumulative_done_audited,
            self.prior_rows_reaudited,
            self.durable_published_evidence,
            self.payload_reverified,
            self.payload_reclaimed_with_proof,
            self.payload_missing_without_proof,
            self.quarantined_acked,
            self.quarantined_unacked,
            self.acked_not_completed,
            self.unacked_recovered_commits,
            self.prior_observation_violations,
            self.recovery_done_observed,
            self.recovery_done_proof_missing,
            self.wal_seam_attempted,
            self.wal_seam_hit,
            json_opt_i64(self.wal_seam_marker_offset),
            self.wal_seam_marker_valid,
            self.wal_seam_sigkill_proven,
            self.wal_seam_fixture_exit86,
            self.wal_seam_missing_marker,
            self.wal_seam_ready_observed,
            self.wal_seam_ack_observed,
            json_opt_string(self.wal_seam_result.as_deref()),
            self.chain_budget_exceeded,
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
    stage_runs: u64,
    stage_hits: u64,
    stage_kills: u64,
    stage_state_violations: u64,
    failed_runs: u64,
    violations: u64,
    ack_uuid_mismatches: u64,
    payload_byte_mismatches: u64,
    completion_proof_missing: u64,
    second_canonical_ids: u64,
    cumulative_acks: u64,
    cumulative_done: u64,
    cumulative_observed_rows: u64,
    cumulative_acks_audited: u64,
    cumulative_done_audited: u64,
    prior_rows_reaudited: u64,
    durable_published_evidence: u64,
    payload_reverified: u64,
    payload_reclaimed_with_proof: u64,
    payload_missing_without_proof: u64,
    quarantined_acked: u64,
    quarantined_unacked: u64,
    acked_not_completed: u64,
    unacked_recovered_commits: u64,
    prior_observation_violations: u64,
    recovery_done_observed: u64,
    recovery_done_proof_missing: u64,
    wal_seam_runs: u64,
    wal_seam_hits: u64,
    wal_seam_sigkills: u64,
    wal_seam_fixture_timeout_86: u64,
    wal_seam_missing_marker: u64,
    chain_budget_exceeded: u64,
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
        if audit.stage_expected.is_some() {
            self.stage_runs += 1;
        }
        if audit.stage_hit {
            self.stage_hits += 1;
        }
        if audit.stage_hit && audit.stage_kill_proven {
            self.stage_kills += 1;
        }
        if audit.stage_expected.is_some() && !audit.stage_state_ok {
            self.stage_state_violations += 1;
        }
        if audit.failed {
            self.failed_runs += 1;
        }
        self.violations += audit.violations.len() as u64;
        self.ack_uuid_mismatches += audit.ack_uuid_mismatches;
        self.payload_byte_mismatches += audit.payload_byte_mismatches;
        self.completion_proof_missing += audit.completion_proof_missing;
        self.second_canonical_ids += audit.second_canonical_ids;
        self.cumulative_acks += audit.cumulative_acks;
        self.cumulative_done += audit.cumulative_done;
        self.cumulative_observed_rows += audit.cumulative_observed_rows;
        self.cumulative_acks_audited += audit.cumulative_acks_audited;
        self.cumulative_done_audited += audit.cumulative_done_audited;
        self.prior_rows_reaudited += audit.prior_rows_reaudited;
        self.durable_published_evidence += audit.durable_published_evidence;
        self.payload_reverified += audit.payload_reverified;
        self.payload_reclaimed_with_proof += audit.payload_reclaimed_with_proof;
        self.payload_missing_without_proof += audit.payload_missing_without_proof;
        self.quarantined_acked += audit.quarantined_acked;
        self.quarantined_unacked += audit.quarantined_unacked;
        self.acked_not_completed += audit.acked_not_completed;
        self.unacked_recovered_commits += audit.unacked_recovered_commits;
        self.prior_observation_violations += audit.prior_observation_violations;
        self.recovery_done_observed += audit.recovery_done_observed;
        self.recovery_done_proof_missing += audit.recovery_done_proof_missing;
        if audit.wal_seam_attempted {
            self.wal_seam_runs += 1;
        }
        if audit.wal_seam_hit {
            self.wal_seam_hits += 1;
        }
        if audit.wal_seam_sigkill_proven {
            self.wal_seam_sigkills += 1;
        }
        if audit.wal_seam_attempted && audit.wal_seam_fixture_exit86 {
            self.wal_seam_fixture_timeout_86 += 1;
        }
        if audit.wal_seam_attempted && audit.wal_seam_missing_marker {
            self.wal_seam_missing_marker += 1;
        }
        if audit.chain_budget_exceeded {
            self.chain_budget_exceeded += 1;
        }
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
        Some("PERSISTED") | Some("DONE") | Some("RECOVERED_DONE") if parts.len() == 5 => {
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
        Some("STAGE") if parts.len() == 7 => {
            StageBoundary::parse(parts[1]).ok_or_else(|| "STAGE boundary".to_string())?;
            if parts[2].is_empty() || !parts[2].chars().all(|c| c.is_ascii_lowercase() || c == '-')
            {
                return Err("STAGE context".into());
            }
            parts[3].parse::<i64>().map_err(|_| "STAGE target seq")?;
            if parts[4] != "-" {
                parts[4].parse::<u64>().map_err(|_| "STAGE target index")?;
            }
            if parts[5] != "-" {
                decode_hex::<16>(parts[5])?;
            }
            parts[6].parse::<i64>().map_err(|_| "STAGE wall")?;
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
            "STAGE" => {
                if parsed.stage.is_some() {
                    parsed.valid = false;
                    parsed
                        .errors
                        .push(format!("line {}: duplicate STAGE record", line_number + 2));
                    continue;
                }
                parsed.stage = Some(StageRecord {
                    stage: parts[1].to_string(),
                    context: parts[2].to_string(),
                    target_seq: parts[3].parse().unwrap(),
                    target_index: if parts[4] == "-" {
                        None
                    } else {
                        Some(parts[4].parse().unwrap())
                    },
                    server: if parts[5] == "-" {
                        None
                    } else {
                        Some(decode_hex::<16>(parts[5]).unwrap())
                    },
                    wall_ms: parts[6].parse().unwrap(),
                });
            }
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
            "RECOVERED_DONE" => parsed.recovered_done.push(Milestone {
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
    diagnostic: &Option<IntegrityReport>,
    parsed: &ParsedOracle,
    recovered: &Recovered,
    args: &Args,
    prior_max_seq: i64,
    chain: &mut ChainState,
) -> RunAudit {
    let mut audit = RunAudit::default();
    let before_acks = chain.acks.len();
    let before_done = chain.done.len();
    let before_observed = chain.observed.len();
    chain.merge_parsed(parsed, &mut audit);
    let publication_integrity = diagnostic
        .as_ref()
        .map(|report| {
            report.published_beyond_watermark == 0 && report.stream_counter_mismatches == 0
        })
        .unwrap_or(false);

    audit_expectations(
        journal,
        recovered,
        args,
        publication_integrity,
        chain,
        &mut audit,
    );
    audit_recovered_done(
        parsed,
        recovered,
        journal,
        args,
        publication_integrity,
        &mut audit,
    );
    audit_persisted_milestones(parsed, recovered, &mut audit);
    audit_duplicates(parsed, recovered, args, &mut audit);
    audit_retries(parsed, recovered, args, &mut audit);
    audit_unacked(
        journal,
        recovered,
        args,
        prior_max_seq,
        publication_integrity,
        chain,
        &mut audit,
    );
    audit_prior_observations(
        journal,
        recovered,
        args,
        publication_integrity,
        chain,
        &mut audit,
    );
    chain.observe_recovered(recovered, &mut audit);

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
    audit.cumulative_acks = chain.acks.len().saturating_sub(before_acks) as u64;
    audit.cumulative_done = chain.done.len().saturating_sub(before_done) as u64;
    audit.cumulative_observed_rows = chain.observed.len().saturating_sub(before_observed) as u64;
    audit.cumulative_acks_audited = chain.acks.len() as u64;
    audit.cumulative_done_audited = chain.done.len() as u64;
    audit
}

fn audit_expectations(
    journal: &Journal,
    recovered: &Recovered,
    args: &Args,
    publication_integrity: bool,
    chain: &ChainState,
    audit: &mut RunAudit,
) {
    let wl = workload(args);
    for (seq, ack) in &chain.acks {
        let request = request_for_with(ack.index, &wl);
        let Some(row) = recovered.rows.get(seq) else {
            audit
                .violations
                .push(format!("cumulative ack {seq} is not recoverable"));
            continue;
        };
        audit_ack_row(
            journal,
            row,
            ack,
            &request,
            args,
            publication_integrity,
            chain,
            audit,
        );
    }
    for (seq, milestone) in &chain.done {
        let Some(row) = recovered.rows.get(seq) else {
            audit
                .violations
                .push(format!("cumulative DONE {seq} is not recoverable"));
            continue;
        };
        if row.state != STATE_PUBLISHED {
            audit.completion_proof_missing += 1;
            audit.violations.push(format!(
                "cumulative DONE {seq} recovered in state {} not published",
                row.state
            ));
        }
        if row.server_message_id != milestone.server
            || row.payload_fingerprint != milestone.fingerprint
        {
            audit.completion_proof_missing += 1;
            audit
                .violations
                .push(format!("cumulative DONE {seq} binding mismatch"));
        }
        if row.envelope.is_none() {
            if !payload_shape_ok(None, row.payload_bytes) {
                audit.payload_byte_mismatches += 1;
                audit.violations.push(format!(
                    "cumulative DONE {seq} has no envelope but payload_bytes {} != 0",
                    row.payload_bytes
                ));
            }
            if args.reclaim == ReclaimMode::None {
                audit.payload_byte_mismatches += 1;
                audit.violations.push(format!(
                    "cumulative DONE {seq} payload is absent in non-reclaim mode"
                ));
            } else if !publication_proof(journal, row, publication_integrity) {
                audit.payload_missing_without_proof += 1;
                audit.violations.push(format!(
                    "cumulative DONE {seq} payload absent without publication proof"
                ));
            }
        } else if let Some(envelope) = &row.envelope {
            if !payload_shape_ok(Some(envelope), row.payload_bytes) {
                audit.payload_byte_mismatches += 1;
                audit.violations.push(format!(
                    "cumulative DONE {seq} payload_bytes disagrees with its envelope"
                ));
            }
        }
    }
}

fn audit_ack_row(
    journal: &Journal,
    row: &PendingEnvelope,
    ack: &AckRecord,
    request: &AdmissionRequest,
    args: &Args,
    publication_integrity: bool,
    chain: &ChainState,
    audit: &mut RunAudit,
) {
    let seq = ack.admission_seq;
    if row.admission_seq != seq {
        audit
            .violations
            .push(format!("cumulative ack {seq} row key mismatch"));
    }
    let expected_fp = request.payload_fingerprint.unwrap_or([0u8; 32]);
    if ack.fingerprint != expected_fp || row.payload_fingerprint != expected_fp {
        audit
            .violations
            .push(format!("cumulative ack {seq} fingerprint mismatch"));
    }
    if ack.server != row.server_message_id {
        audit.ack_uuid_mismatches += 1;
        audit
            .violations
            .push(format!("cumulative ack {seq} UUID mismatch"));
    }
    if ack.stream_seq != row.stream_seq {
        audit
            .violations
            .push(format!("cumulative ack {seq} stream_seq mismatch"));
    }
    if ack.canonical_timestamp_ms != row.canonical_timestamp_ms {
        audit
            .violations
            .push(format!("cumulative ack {seq} canonical timestamp mismatch"));
    }
    if ack.content_len != request.content.len() as u64 {
        audit.payload_byte_mismatches += 1;
        audit
            .violations
            .push(format!("cumulative ack {seq} content length mismatch"));
    }
    let request_sha = sha256_bytes(&request.content);
    if request_sha != ack.content_sha256 {
        audit.payload_byte_mismatches += 1;
        audit.violations.push(format!(
            "cumulative ack {seq} observed content digest differs from request"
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
            .push(format!("cumulative ack {seq} exact scope mismatch"));
    }

    match row.state {
        STATE_ADMITTED | STATE_PERSISTED => audit.acked_not_completed += 1,
        STATE_PUBLISHED => {}
        STATE_QUARANTINED => {
            audit.quarantined_acked += 1;
            audit.violations.push(format!(
                "cumulative ack {seq} is quarantined, not a completed publication"
            ));
        }
        other => audit
            .violations
            .push(format!("cumulative ack {seq} has unknown state {other}")),
    }

    match &row.envelope {
        Some(envelope) => {
            audit.payload_reverified += 1;
            if envelope != &request.content {
                audit.payload_byte_mismatches += 1;
                audit.violations.push(format!(
                    "cumulative ack {seq} recovered payload bytes differ from request"
                ));
            }
            if !payload_shape_ok(Some(envelope), row.payload_bytes) {
                audit.payload_byte_mismatches += 1;
                audit
                    .violations
                    .push(format!("cumulative ack {seq} envelope length mismatch"));
            }
            if envelope.len() as u64 != ack.content_len {
                audit.payload_byte_mismatches += 1;
                audit.violations.push(format!(
                    "cumulative ack {seq} envelope length differs from observed ACK length"
                ));
            }
        }
        None => {
            if !payload_shape_ok(None, row.payload_bytes) {
                audit.payload_byte_mismatches += 1;
                audit.violations.push(format!(
                    "cumulative ack {seq} has no envelope but payload_bytes {} != 0",
                    row.payload_bytes
                ));
            }
            match row.state {
                STATE_PUBLISHED => {
                    if args.reclaim == ReclaimMode::None {
                        audit.payload_byte_mismatches += 1;
                        audit.violations.push(format!(
                            "cumulative ack {seq} was reclaimed in non-reclaim mode"
                        ));
                    } else if publication_proof(journal, row, publication_integrity) {
                        audit.payload_reclaimed_with_proof += 1;
                    } else {
                        audit.payload_missing_without_proof += 1;
                        audit.completion_proof_missing += 1;
                        audit.violations.push(format!(
                            "cumulative ack {seq} payload absent without publication/reclaim proof"
                        ));
                    }
                }
                STATE_QUARANTINED => {
                    audit.quarantined_acked += 1;
                    audit.violations.push(format!(
                        "cumulative ack {seq} is quarantined with no envelope"
                    ));
                }
                _ => {
                    audit.payload_missing_without_proof += 1;
                    audit.violations.push(format!(
                        "cumulative ack {seq} lost its envelope before publication"
                    ));
                }
            }
        }
    }

    if !chain.done.contains_key(&seq) && row.state == STATE_PUBLISHED {
        if publication_proof(journal, row, publication_integrity) {
            audit.durable_published_evidence += 1;
        } else {
            audit.completion_proof_missing += 1;
            audit.violations.push(format!(
                "cumulative ack {seq} is published without durable publication proof"
            ));
        }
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
                "cumulative ack {seq} exact scope does not resolve to the same canonical row"
            ));
        }
    }
}

fn audit_recovered_done(
    parsed: &ParsedOracle,
    recovered: &Recovered,
    journal: &Journal,
    args: &Args,
    publication_integrity: bool,
    audit: &mut RunAudit,
) {
    for milestone in &parsed.recovered_done {
        audit.recovery_done_observed += 1;
        let seq = milestone.admission_seq;
        let Some(row) = recovered.rows.get(&seq) else {
            audit.recovery_done_proof_missing += 1;
            audit
                .violations
                .push(format!("recovery DONE {seq} has no recovered row"));
            continue;
        };
        if row.state != STATE_PUBLISHED {
            audit.recovery_done_proof_missing += 1;
            audit.violations.push(format!(
                "recovery DONE {seq} recovered in state {} not published",
                row.state
            ));
        }
        if row.server_message_id != milestone.server
            || row.payload_fingerprint != milestone.fingerprint
        {
            audit.recovery_done_proof_missing += 1;
            audit
                .violations
                .push(format!("recovery DONE {seq} binding mismatch"));
        }
        match &row.envelope {
            Some(envelope) => {
                if !payload_shape_ok(Some(envelope), row.payload_bytes) {
                    audit.recovery_done_proof_missing += 1;
                    audit.violations.push(format!(
                        "recovery DONE {seq} payload_bytes disagrees with its envelope"
                    ));
                }
            }
            None => {
                if !payload_shape_ok(None, row.payload_bytes) {
                    audit.recovery_done_proof_missing += 1;
                    audit.violations.push(format!(
                        "recovery DONE {seq} has no envelope but payload_bytes {} != 0",
                        row.payload_bytes
                    ));
                }
                if args.reclaim == ReclaimMode::None
                    || !publication_proof(journal, row, publication_integrity)
                {
                    audit.recovery_done_proof_missing += 1;
                    audit.violations.push(format!(
                        "recovery DONE {seq} payload absent without legal reclaim proof"
                    ));
                }
            }
        }
    }
}

fn audit_persisted_milestones(parsed: &ParsedOracle, recovered: &Recovered, audit: &mut RunAudit) {
    for milestone in &parsed.persisted {
        match recovered.rows.get(&milestone.admission_seq) {
            Some(row)
                if matches!(row.state, STATE_PERSISTED | STATE_PUBLISHED)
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
}

fn audit_duplicates(
    parsed: &ParsedOracle,
    recovered: &Recovered,
    args: &Args,
    audit: &mut RunAudit,
) {
    let wl = workload(args);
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
        if let Some(fingerprint) = request.payload_fingerprint
            && row.payload_fingerprint != fingerprint
        {
            audit.violations.push(format!(
                "duplicate {} fingerprint mismatch",
                dup.admission_seq
            ));
        }
    }
}

fn audit_retries(parsed: &ParsedOracle, recovered: &Recovered, args: &Args, audit: &mut RunAudit) {
    let wl = workload(args);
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
        } else if let Some(fingerprint) = request.payload_fingerprint {
            let row = recovered
                .rows
                .values()
                .find(|row| row.client_message_id == request.client_message_id);
            if let Some(row) = row
                && row.payload_fingerprint != fingerprint
            {
                audit.violations.push(format!(
                    "conflicting retry changed the stored fingerprint for index {}",
                    retry.index
                ));
            }
        }
    }
}

fn audit_unacked(
    journal: &Journal,
    recovered: &Recovered,
    args: &Args,
    prior_max_seq: i64,
    publication_integrity: bool,
    chain: &ChainState,
    audit: &mut RunAudit,
) {
    for (seq, row) in &recovered.rows {
        if chain.acks.contains_key(seq) {
            continue;
        }
        let is_new = *seq > prior_max_seq && !chain.observed.contains_key(seq);
        if is_new {
            audit.recovered_unacked += 1;
            audit.unacked_recovered_commits += 1;
        }
        match row.state {
            STATE_ADMITTED | STATE_PERSISTED => {
                if let Some(envelope) = &row.envelope {
                    audit.payload_reverified += 1;
                    if !payload_shape_ok(Some(envelope), row.payload_bytes) {
                        audit.violations.push(format!(
                            "unacked row {seq} payload_bytes disagrees with its envelope"
                        ));
                    }
                } else {
                    if !payload_shape_ok(None, row.payload_bytes) {
                        audit.payload_byte_mismatches += 1;
                        audit.violations.push(format!(
                            "unacked row {seq} has no envelope but payload_bytes {} != 0",
                            row.payload_bytes
                        ));
                    }
                    audit.payload_missing_without_proof += 1;
                    audit
                        .violations
                        .push(format!("unacked row {seq} lost its un-published envelope"));
                }
            }
            STATE_PUBLISHED => {
                if publication_proof(journal, row, publication_integrity) {
                    if is_new {
                        audit.recovered_completed_unacked += 1;
                    }
                    if !chain.done.contains_key(seq) {
                        audit.durable_published_evidence += 1;
                    }
                    match &row.envelope {
                        Some(envelope) => {
                            audit.payload_reverified += 1;
                            if !payload_shape_ok(Some(envelope), row.payload_bytes) {
                                audit.violations.push(format!(
                                    "unacked row {seq} payload_bytes disagrees with its envelope"
                                ));
                            }
                        }
                        None => {
                            if !payload_shape_ok(None, row.payload_bytes) {
                                audit.payload_byte_mismatches += 1;
                                audit.violations.push(format!(
                                    "unacked row {seq} has no envelope but payload_bytes {} != 0",
                                    row.payload_bytes
                                ));
                            }
                            if args.reclaim == ReclaimMode::None {
                                audit.payload_byte_mismatches += 1;
                                audit.violations.push(format!(
                                    "unacked row {seq} reclaimed in non-reclaim mode"
                                ));
                            } else {
                                audit.payload_reclaimed_with_proof += 1;
                            }
                        }
                    }
                } else {
                    audit.payload_missing_without_proof += 1;
                    audit.completion_proof_missing += 1;
                    audit.violations.push(format!(
                        "unacked row {seq} is published without durable publication proof"
                    ));
                }
            }
            STATE_QUARANTINED => {
                audit.quarantined_unacked += 1;
                audit.violations.push(format!(
                    "unacked row {seq} is quarantined; this workload does not intentionally quarantine"
                ));
                match &row.envelope {
                    Some(envelope) if !payload_shape_ok(Some(envelope), row.payload_bytes) => {
                        audit.violations.push(format!(
                            "quarantined unacked row {seq} payload_bytes disagrees with its envelope"
                        ));
                    }
                    None if !payload_shape_ok(None, row.payload_bytes) => {
                        audit.violations.push(format!(
                            "quarantined unacked row {seq} has no envelope but payload_bytes {} != 0",
                            row.payload_bytes
                        ));
                    }
                    _ => {}
                }
            }
            other => audit
                .violations
                .push(format!("unacked row {seq} has unknown state {other}")),
        }
    }
}

fn audit_prior_observations(
    journal: &Journal,
    recovered: &Recovered,
    args: &Args,
    publication_integrity: bool,
    chain: &ChainState,
    audit: &mut RunAudit,
) {
    for (seq, prior) in &chain.observed {
        audit.prior_rows_reaudited += 1;
        let Some(row) = recovered.rows.get(seq) else {
            audit.prior_observation_violations += 1;
            audit
                .violations
                .push(format!("prior observed row {seq} disappeared"));
            continue;
        };
        let before = audit.violations.len();
        if row.admission_seq != *seq {
            audit
                .violations
                .push(format!("prior observed row {seq} key mismatch"));
        }
        if row_scope_digest(row) != prior.scope_digest {
            audit
                .violations
                .push(format!("prior observed row {seq} exact scope changed"));
        }
        if row.server_message_id != prior.server || row.payload_fingerprint != prior.fingerprint {
            audit.violations.push(format!(
                "prior observed row {seq} server id or fingerprint changed"
            ));
        }
        if row.stream_seq != prior.stream_seq {
            audit
                .violations
                .push(format!("prior observed row {seq} stream_seq changed"));
        }
        if !allowed_state_transition(prior.state, row.state) {
            audit.violations.push(format!(
                "prior observed row {seq} state {} -> {} is not a legal transition",
                prior.state, row.state
            ));
        }
        if row.state == STATE_QUARANTINED && prior.state != STATE_QUARANTINED {
            if chain.acks.contains_key(seq) || chain.done.contains_key(seq) {
                audit.quarantined_acked += 1;
                audit.violations.push(format!(
                    "prior acked/completed row {seq} became quarantined"
                ));
            } else {
                audit.quarantined_unacked += 1;
            }
        }
        match (prior.payload_sha256, &row.envelope) {
            (Some(expected), Some(envelope)) => {
                if sha256_bytes(envelope) != expected {
                    audit
                        .violations
                        .push(format!("prior observed row {seq} payload bytes changed"));
                }
                if !payload_shape_ok(Some(envelope), row.payload_bytes) {
                    audit.violations.push(format!(
                        "prior observed row {seq} payload_bytes disagrees with its envelope"
                    ));
                }
            }
            (Some(_), None) => {
                if !payload_shape_ok(None, row.payload_bytes) {
                    audit.violations.push(format!(
                        "prior observed row {seq} has no envelope but payload_bytes {} != 0",
                        row.payload_bytes
                    ));
                }
                if row.state == STATE_PUBLISHED
                    && args.reclaim != ReclaimMode::None
                    && publication_proof(journal, row, publication_integrity)
                {
                    audit.payload_reclaimed_with_proof += 1;
                } else {
                    audit.payload_missing_without_proof += 1;
                    audit.violations.push(format!(
                        "prior observed row {seq} payload disappeared without legal publication/reclaim proof"
                    ));
                }
            }
            (None, Some(envelope)) => {
                if !payload_shape_ok(Some(envelope), row.payload_bytes) {
                    audit.violations.push(format!(
                        "prior observed row {seq} payload_bytes disagrees with its envelope"
                    ));
                }
                audit.violations.push(format!(
                    "prior observed row {seq} payload reappeared after observed reclamation"
                ));
            }
            (None, None) => {
                if !payload_shape_ok(None, row.payload_bytes) {
                    audit.violations.push(format!(
                        "prior reclaimed row {seq} has payload_bytes {} != 0",
                        row.payload_bytes
                    ));
                }
                if row.state != STATE_PUBLISHED
                    || args.reclaim == ReclaimMode::None
                    || !publication_proof(journal, row, publication_integrity)
                {
                    audit.payload_missing_without_proof += 1;
                    audit.violations.push(format!(
                        "prior reclaimed row {seq} lacks durable publication/reclaim proof"
                    ));
                }
            }
        }
        if row.envelope.is_some()
            && let Some(prior_len) = prior.payload_len
            && row.payload_bytes as u64 != prior_len
        {
            audit
                .violations
                .push(format!("prior observed row {seq} payload length changed"));
        }
        if audit.violations.len() > before {
            audit.prior_observation_violations += 1;
        }
    }
}

/// Present payload must match its envelope length; legally absent payload must
/// carry exactly `payload_bytes = 0`. This is the reclaim-shape invariant used
/// by every recovered-row audit path.
fn payload_shape_ok(envelope: Option<&Vec<u8>>, payload_bytes: i64) -> bool {
    match envelope {
        Some(bytes) => payload_bytes == bytes.len() as i64,
        None => payload_bytes == 0,
    }
}

fn post_reclaim_target_ok(envelope_present: bool, payload_bytes: i64) -> bool {
    !envelope_present && payload_bytes == 0
}

fn publication_proof(journal: &Journal, row: &PendingEnvelope, integrity: bool) -> bool {
    if row.state != STATE_PUBLISHED || !integrity {
        return false;
    }
    match journal.lookup_scope(
        &row.project_id,
        &row.sender_id,
        row.kind,
        &row.destination_id,
        &row.client_message_id,
    ) {
        Ok(Some(scope)) => {
            scope.admission_seq == row.admission_seq
                && scope.server_message_id == row.server_message_id
                && scope.stream_seq == row.stream_seq
                && scope.status == STATE_PUBLISHED
        }
        _ => false,
    }
}

fn stage_state_satisfies(state: i64, expected: i64) -> bool {
    match expected {
        1 => state == STATE_ADMITTED,
        2 => state == STATE_PERSISTED,
        3 => state == STATE_PUBLISHED,
        _ => false,
    }
}

fn allowed_state_transition(prior: i64, current: i64) -> bool {
    match prior {
        STATE_ADMITTED => matches!(
            current,
            STATE_ADMITTED | STATE_PERSISTED | STATE_PUBLISHED | STATE_QUARANTINED
        ),
        STATE_PERSISTED => matches!(
            current,
            STATE_PERSISTED | STATE_PUBLISHED | STATE_QUARANTINED
        ),
        STATE_PUBLISHED => current == STATE_PUBLISHED,
        STATE_QUARANTINED => current == STATE_QUARANTINED,
        _ => false,
    }
}

fn row_scope_digest(row: &PendingEnvelope) -> [u8; 32] {
    sha256_bytes(scope_key(row).as_bytes())
}

fn audit_stage(
    parsed: &ParsedOracle,
    recovered: &Recovered,
    stage: Option<StageBoundary>,
    args: &Args,
    audit: &mut RunAudit,
) {
    let Some(expected) = stage else {
        return;
    };
    audit.stage_expected = Some(expected.as_str().to_string());
    audit.stage_kill_proven = audit.proven_kill;
    let mut ok = true;

    let Some(record) = parsed.stage.as_ref() else {
        audit.violations.push(format!(
            "stage fence {} was not recorded",
            expected.as_str()
        ));
        audit.stage_state_ok = false;
        return;
    };
    audit.stage_hit = true;
    audit.stage_observed = Some(record.stage.clone());
    audit.stage_context = Some(record.context.clone());
    audit.stage_scope = Some(expected.scope().to_string());
    audit.stage_target_seq = if record.target_seq == 0 {
        None
    } else {
        Some(record.target_seq)
    };
    audit.stage_target_index = record.target_index;

    if record.stage != expected.as_str() {
        audit.violations.push(format!(
            "stage fence expected {} but observed {}",
            expected.as_str(),
            record.stage
        ));
        ok = false;
    }
    if record.context != expected.context() {
        audit.violations.push(format!(
            "stage fence {} observed in context {} not {}",
            expected.as_str(),
            record.context,
            expected.context()
        ));
        ok = false;
    }
    if !audit.proven_kill {
        audit.violations.push(format!(
            "stage fence {} recorded but SIGKILL was not proven",
            expected.as_str()
        ));
        ok = false;
    }

    if let Some(min_state) = expected.min_state() {
        if record.target_seq == 0 {
            audit.violations.push(format!(
                "stage fence {} did not name a target admission",
                expected.as_str()
            ));
            ok = false;
        } else if let Some(row) = recovered.rows.get(&record.target_seq) {
            audit.stage_target_state = Some(row.state);
            if !stage_state_satisfies(row.state, min_state) {
                audit.violations.push(format!(
                    "stage fence {} target {} recovered in state {} that does not satisfy {}",
                    expected.as_str(),
                    record.target_seq,
                    row.state,
                    min_state
                ));
                ok = false;
            }
            if expected == StageBoundary::PostReclaim
                && !post_reclaim_target_ok(row.envelope.is_some(), row.payload_bytes)
            {
                if row.envelope.is_some() {
                    audit.violations.push(format!(
                        "post-reclaim target {} still has an envelope",
                        record.target_seq
                    ));
                }
                if !payload_shape_ok(None, row.payload_bytes) {
                    audit.violations.push(format!(
                        "post-reclaim target {} has payload_bytes {} != 0",
                        record.target_seq, row.payload_bytes
                    ));
                }
                ok = false;
            }
            if let Some(server) = record.server
                && row.server_message_id != server
            {
                audit.violations.push(format!(
                    "stage fence {} target {} UUID mismatch",
                    expected.as_str(),
                    record.target_seq
                ));
                ok = false;
            }
            if let Some(index) = record.target_index {
                let request = request_for_with(index, &workload(args));
                if row.client_message_id != request.client_message_id {
                    audit.violations.push(format!(
                        "stage fence {} target {} client key mismatch for index {}",
                        expected.as_str(),
                        record.target_seq,
                        index
                    ));
                    ok = false;
                }
                if let Some(fingerprint) = request.payload_fingerprint
                    && row.payload_fingerprint != fingerprint
                {
                    audit.violations.push(format!(
                        "stage fence {} target {} fingerprint mismatch for index {}",
                        expected.as_str(),
                        record.target_seq,
                        index
                    ));
                    ok = false;
                }
            }
        } else {
            audit.violations.push(format!(
                "stage fence {} target {} is not recoverable",
                expected.as_str(),
                record.target_seq
            ));
            ok = false;
        }
    } else if record.target_seq != 0 || record.target_index.is_some() || record.server.is_some() {
        audit.violations.push(format!(
            "stage fence {} unexpectedly named a target",
            expected.as_str()
        ));
        ok = false;
    }

    audit.stage_state_ok = ok;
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

fn json_opt_string(value: Option<&str>) -> String {
    value.map(json_string).unwrap_or_else(|| "null".to_string())
}

fn json_opt_i64(value: Option<i64>) -> String {
    value
        .map(|value| value.to_string())
        .unwrap_or_else(|| "null".to_string())
}

fn json_opt_u64(value: Option<u64>) -> String {
    value
        .map(|value| value.to_string())
        .unwrap_or_else(|| "null".to_string())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quarantine_never_satisfies_a_completion_stage() {
        assert!(!stage_state_satisfies(STATE_QUARANTINED, 1));
        assert!(!stage_state_satisfies(STATE_QUARANTINED, 2));
        assert!(!stage_state_satisfies(STATE_QUARANTINED, 3));
        assert!(stage_state_satisfies(STATE_ADMITTED, 1));
        assert!(stage_state_satisfies(STATE_PERSISTED, 2));
        assert!(stage_state_satisfies(STATE_PUBLISHED, 3));
    }

    #[test]
    fn published_and_quarantine_are_not_interchangeable() {
        assert!(!allowed_state_transition(
            STATE_PUBLISHED,
            STATE_QUARANTINED
        ));
        assert!(!allowed_state_transition(
            STATE_QUARANTINED,
            STATE_PUBLISHED
        ));
        assert!(allowed_state_transition(STATE_ADMITTED, STATE_PUBLISHED));
        assert!(allowed_state_transition(STATE_PERSISTED, STATE_PUBLISHED));
        assert!(allowed_state_transition(STATE_PUBLISHED, STATE_PUBLISHED));
        assert!(allowed_state_transition(
            STATE_QUARANTINED,
            STATE_QUARANTINED
        ));
    }

    #[test]
    fn payload_shape_distinguishes_present_and_reclaimed() {
        let bytes = b"payload".to_vec();
        assert!(payload_shape_ok(Some(&bytes), bytes.len() as i64));
        assert!(!payload_shape_ok(Some(&bytes), 0));
        assert!(!payload_shape_ok(Some(&bytes), bytes.len() as i64 + 1));
        assert!(payload_shape_ok(None, 0));
        assert!(!payload_shape_ok(None, bytes.len() as i64));
    }

    #[test]
    fn wal_marker_offset_must_be_a_commit_frame_header() {
        let dir =
            std::env::temp_dir().join(format!("crash-wal-seam-test-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("journal.db-wal");
        let mut bytes = vec![0u8; 32 + 24];
        bytes[0..4].copy_from_slice(&0x377f_0682u32.to_be_bytes());
        bytes[8..12].copy_from_slice(&4096u32.to_be_bytes());
        bytes[32..36].copy_from_slice(&1u32.to_be_bytes());
        bytes[36..40].copy_from_slice(&1u32.to_be_bytes());
        fs::write(&path, &bytes).expect("write wal fixture");
        assert!(validate_wal_marker_offset(&path, 32).is_ok());
        assert!(validate_wal_marker_offset(&path, 33).is_err());
        assert!(validate_wal_marker_offset(&path, 32 + 4096 + 24).is_err());
        fs::remove_dir_all(&dir).expect("remove temp dir");
    }

    #[test]
    fn seam_marker_requires_exact_offset_and_wrote_24() {
        let marker = parse_seam_marker(b"CRASH_SEAM_WAL_HEADER_PARKED offset=56 wrote=24\n")
            .expect("valid marker");
        assert_eq!(marker.offset, 56);
        assert!(parse_seam_marker(b"CRASH_SEAM_WAL_HEADER_PARKED offset=56 wrote=23\n").is_err());
        assert!(parse_seam_marker(b"CRASH_SEAM_WAL_HEADER_PARKED offset=24 wrote=24\n").is_err());
        assert!(parse_seam_marker(b"WRONG offset=56 wrote=24\n").is_err());
    }

    #[test]
    fn kill_and_prove_refuses_an_already_reaped_child() {
        let mut child = std::process::Command::new("true")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn true");
        let _ = child.wait().expect("reap true");
        let mut audit = RunAudit::default();
        assert!(!kill_and_prove(
            &mut child,
            std::time::Duration::from_millis(10),
            &mut audit
        ));
        assert!(!audit.violations.is_empty());
    }

    #[test]
    fn post_reclaim_target_requires_actual_absence_and_zero_bytes() {
        assert!(post_reclaim_target_ok(false, 0));
        assert!(!post_reclaim_target_ok(true, 0));
        assert!(!post_reclaim_target_ok(false, 7));
        assert!(!post_reclaim_target_ok(true, 7));
    }

    #[test]
    fn recovery_done_does_not_enter_external_done() {
        let mut parsed = ParsedOracle::default();
        parsed.recovered_done.push(Milestone {
            admission_seq: 11,
            server: [3u8; 16],
            fingerprint: [4u8; 32],
            wall_ms: 1,
        });
        let mut chain = ChainState::default();
        let mut audit = RunAudit::default();
        chain.merge_parsed(&parsed, &mut audit);
        assert!(chain.done.is_empty());
        assert_eq!(audit.cumulative_done, 0);
        assert!(audit.violations.is_empty());
    }

    #[test]
    fn settle_stage_scope_is_labelled_sampled() {
        assert_eq!(
            StageBoundary::PostPersist.scope(),
            "sampled_batch_first_row"
        );
        assert_eq!(
            StageBoundary::PostPublish.scope(),
            "sampled_batch_first_row"
        );
        assert_eq!(
            StageBoundary::PostReclaim.scope(),
            "sampled_batch_first_row"
        );
        assert_eq!(StageBoundary::PostAdmit.scope(), "single_admission");
        assert_eq!(StageBoundary::Ready.scope(), "process_fence");
    }

    #[test]
    fn cumulative_ack_conflict_is_reported() {
        let mut chain = ChainState::default();
        let mut parsed = ParsedOracle::default();
        let mut ack = AckRecord {
            admission_seq: 7,
            index: 1,
            server: [1u8; 16],
            fingerprint: [2u8; 32],
            ..AckRecord::default()
        };
        parsed.acks.push(ack.clone());
        let mut audit = RunAudit::default();
        chain.merge_parsed(&parsed, &mut audit);
        assert!(audit.violations.is_empty());
        assert_eq!(chain.acks.len(), 1);

        ack.index = 9;
        parsed.acks.clear();
        parsed.acks.push(ack);
        chain.merge_parsed(&parsed, &mut audit);
        assert_eq!(audit.prior_observation_violations, 1);
        assert!(!audit.violations.is_empty());
    }

    #[test]
    fn chain_budget_is_a_hard_failure_not_truncation() {
        let mut chain = ChainState::default();
        let mut audit = RunAudit::default();
        chain.note_budget(&mut audit);
        assert!(audit.chain_budget_exceeded);
        assert!(chain.budget_exceeded);
        assert!(
            audit
                .violations
                .iter()
                .any(|violation| violation.contains("exceeded"))
        );
    }
}
