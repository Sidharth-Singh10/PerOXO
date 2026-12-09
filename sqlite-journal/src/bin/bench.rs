//! Sustained admission benchmark and evidence collector for the SQLite journal.
//!
//! Design rules that are deliberately stronger than the first draft:
//! * raw per-message evidence is streamed through a bounded queue to a writer
//!   thread; no `Vec` of every request survives the run;
//! * admission latency is reported only for accepted admissions in the
//!   intended-send cohort, duplicates and rejections get their own counters and
//!   distributions instead of being called successes;
//! * queue-enqueue blocking, dequeue wait, admission time and end-to-end
//!   latency are separate fields so coordinated omission is visible;
//! * checkpoint overlap is classified from `[begin, end]` against the actual
//!   checkpoint intervals, not from the finish timestamp alone;
//! * completion latency is measured per message from the scheduled persistence
//!   eligibility time, not from the batch's CPU time;
//! * a settle error never silently clears work. The batch is retried, then
//!   reconciled by lookup; if it still cannot be proven the run fails with the
//!   targets still outstanding;
//! * resource peaks (main/WAL/SHM/payload/identities) are sampled while the run
//!   is live, so a post-checkpoint WAL size is not mistaken for the peak;
//! * provenance is written before measurement and acceptance is refused unless
//!   the tree is clean and an approved, at-least-as-strict preregistration is
//!   present.
//!
//! This binary does not and cannot prove an acceptance result by itself. When
//! `--acceptance` is absent the run is labelled `exploratory`; the gate report
//! is still produced but is explicitly not an acceptance claim.

#![allow(dead_code)]
#![allow(clippy::too_many_arguments)]

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use sqlite_journal::checkpoint::CheckpointEvent;
use sqlite_journal::config::{CheckpointPolicy, JournalConfig};
use sqlite_journal::journal::{
    Admission, AdmissionRequest, AdmitOutcome, Journal, JournalError, SettleBinding, sleep_retry,
};
use sqlite_journal::schema::{STATE_PERSISTED, STATE_PUBLISHED};
use sqlite_journal::workload::{
    SizeMode, WorkloadConfig, fixture_manifest, intended_offset_ns, request_for_with,
};

const HARNESS_VERSION: &str = "sqlite-journal-eval/4";
const CONFIG_BUNDLE_SCHEMA: &str = "peroxo.config-bundle.v2";

/// Provisional absolute gates. They are never relaxed by this harness or by a
/// preregistration file; a preregistration may only be stricter.
const GATE_P50_NS: u64 = 500_000; // 0.5 ms
const GATE_P95_NS: u64 = 1_000_000; // 1 ms
const GATE_P99_NS: u64 = 2_000_000; // 2 ms
const REQUIRED_RATE: u64 = 1_000;
const REQUIRED_DURATION_S: u64 = 1_800;
// The approved policy, every prior preregistration and the sustained wrapper
// all use a 30 s warmup. A preregistration may still demand a longer one; the
// effective value is max(prereg, this floor).
const REQUIRED_WARMUP_S: u64 = 30;
// M-18 allows the physical file high-water to exceed physical_hard by the
// preregistered diagnostic margin. This is not a new threshold: it is the
// existing 256 MiB + 8 MiB ceiling expressed once.
const M18_PHYSICAL_MARGIN_BYTES: u64 = 8 * 1024 * 1024;
// The required M-18 cell is the frozen policy cell, not whatever limits a
// focused diagnostic happens to pass. A focused cell may report telemetry, but
// it cannot satisfy the gate.
const M18_REQUIRED_PHYSICAL_SOFT_MB: u64 = 64;
const M18_REQUIRED_PHYSICAL_HARD_MB: u64 = 256;
const M18_POLICY_PHYSICAL_HARD_BYTES: u64 = 256 * 1024 * 1024;

const OUT_ACCEPTED: u8 = 1;
const OUT_DUPLICATE: u8 = 2;
const OUT_REJECTED: u8 = 3;

const REASON_NONE: u8 = 0;
const REASON_BUSY_EXHAUSTED: u8 = 1;
const REASON_STORAGE_PRESSURE: u8 = 2;
const REASON_WAL_PRESSURE: u8 = 3;
const REASON_STORAGE_CAP: u8 = 4;
const REASON_CONFLICT: u8 = 5;
const REASON_INVALID_INPUT: u8 = 6;
const REASON_AMBIGUOUS: u8 = 7;
const REASON_IO: u8 = 8;
const REASON_OTHER: u8 = 9;
const REASON_BACKLOG_PRESSURE: u8 = 10;
const REASON_STORAGE_UNKNOWN: u8 = 11;
const REASON_IDENTITY_CAP: u8 = 12;

const REASON_NAMES: [&str; 13] = [
    "none",
    "busy_exhausted",
    "storage_pressure",
    "wal_pressure",
    "storage_cap",
    "conflict",
    "invalid_input",
    "ambiguous_commit",
    "io",
    "other",
    "backlog_pressure",
    "storage_unknown",
    "identity_cap",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompletionMode {
    None,
    Balanced,
    Heavy,
    Backlog,
}

impl CompletionMode {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "none" => Some(Self::None),
            "balanced" => Some(Self::Balanced),
            "heavy" => Some(Self::Heavy),
            "backlog" => Some(Self::Backlog),
            _ => None,
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Balanced => "balanced",
            Self::Heavy => "heavy",
            Self::Backlog => "backlog",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReaderMode {
    Hold,
    Starvation,
}

impl ReaderMode {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "hold" => Some(Self::Hold),
            "starvation" => Some(Self::Starvation),
            _ => None,
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::Hold => "hold",
            Self::Starvation => "starvation",
        }
    }
}

struct Args {
    directory: Option<PathBuf>,
    artifacts_root: Option<PathBuf>,
    run_id: Option<String>,
    out_dir: Option<PathBuf>,
    rate: u64,
    warmup_s: u64,
    duration_s: u64,
    seed: u64,
    producers: usize,
    queue_capacity: usize,
    sample_queue_capacity: usize,
    size_mode: SizeMode,
    duplicate_per_mille: u64,
    duplicate_lag: u64,
    completion_mode: CompletionMode,
    completion_batch: Option<usize>,
    completion_delay_ms: Option<u64>,
    completion_max_batches: Option<usize>,
    publish_delay_ms: u64,
    two_phase: bool,
    maintenance_interval_ms: u64,
    reclaim: bool,
    reclaim_batch: usize,
    backlog_interval_ms: u64,
    idle_interval_ms: u64,
    soft_backlog_mb: u64,
    hard_backlog_mb: u64,
    resume_backlog_mb: u64,
    physical_soft_mb: u64,
    physical_hard_mb: u64,
    journal_size_limit_mb: u64,
    checkpoint_busy_timeout_ms: u64,
    writer_busy_timeout_ms: u64,
    storage_check_interval: u64,
    completion_reserve_mb: u64,
    overshoot_mb: u64,
    max_identities: u64,
    max_outstanding_targets: u64,
    expect_capacity_rejection: bool,
    preload: Option<u64>,
    print_provenance: bool,
    campaign_id: String,
    readers: usize,
    reader_hold_ms: u64,
    reader_mode: ReaderMode,
    max_storage_mb: u64,
    disk_reserve_mb: u64,
    cache_kib: i64,
    resource_interval_ms: u64,
    resource_detail_every: u64,
    wal_meta_probe: bool,
    baseline_s: u64,
    drain_timeout_s: u64,
    busy_retries: u32,
    /// Maximum completion settle retries after the first attempt. Preserves
    /// the original `--settle-retries` meaning; total attempts are this value
    /// plus one, bounded again by the deadline.
    settle_retries: u32,
    /// Explicit total completion settle attempts. Mutually exclusive with
    /// `--settle-retries`; when set, the first attempt is included.
    settle_attempts: Option<u32>,
    settle_retry_deadline_ms: u64,
    vacuum_after: Option<u64>,
    prereg: Option<PathBuf>,
    acceptance: bool,
    allow_dirty: bool,
    allow_external_data: bool,
    dump_fixture: Option<u64>,
    probe: Option<u64>,
    recover_only: bool,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            directory: None,
            artifacts_root: None,
            run_id: None,
            out_dir: None,
            rate: REQUIRED_RATE,
            warmup_s: 30,
            duration_s: 10,
            seed: 42,
            producers: 8,
            queue_capacity: 1_024,
            sample_queue_capacity: 65_536,
            size_mode: SizeMode::Mix,
            duplicate_per_mille: 20,
            duplicate_lag: 1,
            completion_mode: CompletionMode::Balanced,
            completion_batch: None,
            completion_delay_ms: None,
            completion_max_batches: None,
            publish_delay_ms: 0,
            two_phase: false,
            maintenance_interval_ms: 250,
            reclaim: true,
            reclaim_batch: 256,
            backlog_interval_ms: 100,
            idle_interval_ms: 500,
            soft_backlog_mb: 8,
            hard_backlog_mb: 64,
            resume_backlog_mb: 32,
            physical_soft_mb: 64,
            physical_hard_mb: 256,
            journal_size_limit_mb: 64,
            checkpoint_busy_timeout_ms: 100,
            writer_busy_timeout_ms: 50,
            storage_check_interval: 256,
            completion_reserve_mb: 128,
            overshoot_mb: 64,
            max_identities: 3_000_000,
            max_outstanding_targets: 4_096,
            expect_capacity_rejection: false,
            preload: None,
            print_provenance: false,
            campaign_id: "ACC-2026-12-08-001".to_string(),
            readers: 0,
            reader_hold_ms: 0,
            reader_mode: ReaderMode::Hold,
            max_storage_mb: 8192,
            disk_reserve_mb: 640,
            cache_kib: 16 * 1024,
            resource_interval_ms: 1_000,
            resource_detail_every: 5,
            wal_meta_probe: false,
            baseline_s: 1,
            drain_timeout_s: 60,
            busy_retries: 2,
            settle_retries: 15,
            settle_attempts: None,
            settle_retry_deadline_ms: 2_000,
            vacuum_after: None,
            prereg: None,
            acceptance: false,
            allow_dirty: false,
            allow_external_data: false,
            dump_fixture: None,
            probe: None,
            recover_only: false,
        }
    }
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args::default();
    let mut iter = std::env::args().skip(1);
    let mut settle_retries_seen = false;
    let mut settle_attempts_seen = false;
    while let Some(flag) = iter.next() {
        let mut value = || iter.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--dir" => args.directory = Some(PathBuf::from(value()?)),
            "--artifacts-root" => args.artifacts_root = Some(PathBuf::from(value()?)),
            "--run-id" => args.run_id = Some(value()?),
            "--out-dir" => args.out_dir = Some(PathBuf::from(value()?)),
            "--rate" => args.rate = value()?.parse().map_err(|_| "bad --rate")?,
            "--warmup" => args.warmup_s = value()?.parse().map_err(|_| "bad --warmup")?,
            "--duration" => args.duration_s = value()?.parse().map_err(|_| "bad --duration")?,
            "--seed" => args.seed = value()?.parse().map_err(|_| "bad --seed")?,
            "--producers" => {
                args.producers = value()?.parse().map_err(|_| "bad --producers")?;
                if args.producers == 0 {
                    return Err("--producers must be >= 1".into());
                }
            }
            "--queue-capacity" => {
                args.queue_capacity = value()?.parse().map_err(|_| "bad --queue-capacity")?
            }
            "--sample-queue-capacity" => {
                args.sample_queue_capacity = value()?
                    .parse()
                    .map_err(|_| "bad --sample-queue-capacity")?
            }
            "--size-mode" => {
                args.size_mode =
                    SizeMode::parse(&value()?).ok_or_else(|| "bad --size-mode".to_string())?
            }
            "--duplicate-per-mille" => {
                args.duplicate_per_mille =
                    value()?.parse().map_err(|_| "bad --duplicate-per-mille")?
            }
            "--duplicate-lag" => {
                args.duplicate_lag = value()?.parse().map_err(|_| "bad --duplicate-lag")?
            }
            "--completion-mode" => {
                args.completion_mode =
                    CompletionMode::parse(&value()?).ok_or("bad --completion-mode")?
            }
            "--completion-batch" => {
                args.completion_batch =
                    Some(value()?.parse().map_err(|_| "bad --completion-batch")?)
            }
            "--completion-delay-ms" => {
                args.completion_delay_ms =
                    Some(value()?.parse().map_err(|_| "bad --completion-delay-ms")?)
            }
            "--completion-max-batches" => {
                args.completion_max_batches = Some(
                    value()?
                        .parse()
                        .map_err(|_| "bad --completion-max-batches")?,
                )
            }
            "--publish-delay-ms" => {
                args.publish_delay_ms = value()?.parse().map_err(|_| "bad --publish-delay-ms")?
            }
            "--two-phase" => args.two_phase = true,
            "--maintenance-interval-ms" => {
                args.maintenance_interval_ms = value()?
                    .parse()
                    .map_err(|_| "bad --maintenance-interval-ms")?
            }
            "--no-reclaim" => args.reclaim = false,
            "--reclaim" => args.reclaim = true,
            "--reclaim-batch" => {
                args.reclaim_batch = value()?.parse().map_err(|_| "bad --reclaim-batch")?
            }
            "--backlog-interval-ms" | "--checkpoint-interval-ms" => {
                args.backlog_interval_ms =
                    value()?.parse().map_err(|_| "bad --backlog-interval-ms")?
            }
            "--idle-interval-ms" => {
                args.idle_interval_ms = value()?.parse().map_err(|_| "bad --idle-interval-ms")?
            }
            "--soft-backlog-mb" => {
                args.soft_backlog_mb = value()?.parse().map_err(|_| "bad --soft-backlog-mb")?
            }
            "--hard-backlog-mb" => {
                args.hard_backlog_mb = value()?.parse().map_err(|_| "bad --hard-backlog-mb")?
            }
            "--resume-backlog-mb" => {
                args.resume_backlog_mb = value()?.parse().map_err(|_| "bad --resume-backlog-mb")?
            }
            "--physical-soft-mb" | "--soft-wal-mb" => {
                args.physical_soft_mb = value()?.parse().map_err(|_| "bad --physical-soft-mb")?
            }
            "--physical-hard-mb" | "--hard-wal-mb" => {
                args.physical_hard_mb = value()?.parse().map_err(|_| "bad --physical-hard-mb")?
            }
            "--journal-size-limit-mb" => {
                args.journal_size_limit_mb = value()?
                    .parse()
                    .map_err(|_| "bad --journal-size-limit-mb")?
            }
            "--checkpoint-busy-timeout-ms" => {
                args.checkpoint_busy_timeout_ms = value()?
                    .parse()
                    .map_err(|_| "bad --checkpoint-busy-timeout-ms")?
            }
            "--writer-busy-timeout-ms" => {
                args.writer_busy_timeout_ms = value()?
                    .parse()
                    .map_err(|_| "bad --writer-busy-timeout-ms")?
            }
            "--storage-check-interval" => {
                args.storage_check_interval = value()?
                    .parse()
                    .map_err(|_| "bad --storage-check-interval")?
            }
            "--completion-reserve-mb" => {
                args.completion_reserve_mb = value()?
                    .parse()
                    .map_err(|_| "bad --completion-reserve-mb")?
            }
            "--overshoot-mb" => {
                args.overshoot_mb = value()?.parse().map_err(|_| "bad --overshoot-mb")?
            }
            "--max-identities" => {
                args.max_identities = value()?.parse().map_err(|_| "bad --max-identities")?
            }
            "--max-outstanding-targets" => {
                args.max_outstanding_targets = value()?
                    .parse()
                    .map_err(|_| "bad --max-outstanding-targets")?
            }
            "--expect-capacity-rejection" => args.expect_capacity_rejection = true,
            "--preload" => args.preload = Some(value()?.parse().map_err(|_| "bad --preload")?),
            "--print-provenance" => args.print_provenance = true,
            "--campaign-id" => args.campaign_id = value()?,
            "--readers" => args.readers = value()?.parse().map_err(|_| "bad --readers")?,
            "--reader-hold-ms" => {
                args.reader_hold_ms = value()?.parse().map_err(|_| "bad --reader-hold-ms")?
            }
            "--reader-mode" => {
                args.reader_mode =
                    ReaderMode::parse(&value()?).ok_or_else(|| "bad --reader-mode".to_string())?
            }
            "--max-storage-mb" => {
                args.max_storage_mb = value()?.parse().map_err(|_| "bad --max-storage-mb")?
            }
            "--disk-reserve-mb" => {
                args.disk_reserve_mb = value()?.parse().map_err(|_| "bad --disk-reserve-mb")?
            }
            "--cache-kib" => args.cache_kib = value()?.parse().map_err(|_| "bad --cache-kib")?,
            "--resource-interval-ms" => {
                args.resource_interval_ms =
                    value()?.parse().map_err(|_| "bad --resource-interval-ms")?
            }
            "--resource-detail-every" => {
                args.resource_detail_every = value()?
                    .parse()
                    .map_err(|_| "bad --resource-detail-every")?
            }
            "--wal-meta-probe" => args.wal_meta_probe = true,
            "--baseline-s" => args.baseline_s = value()?.parse().map_err(|_| "bad --baseline-s")?,
            "--drain-timeout-s" => {
                args.drain_timeout_s = value()?.parse().map_err(|_| "bad --drain-timeout-s")?
            }
            "--busy-retries" => {
                args.busy_retries = value()?.parse().map_err(|_| "bad --busy-retries")?
            }
            "--settle-retries" => {
                settle_retries_seen = true;
                args.settle_retries = value()?.parse().map_err(|_| "bad --settle-retries")?
            }
            "--settle-attempts" => {
                settle_attempts_seen = true;
                args.settle_attempts = Some(value()?.parse().map_err(|_| "bad --settle-attempts")?)
            }
            "--settle-retry-deadline-ms" => {
                args.settle_retry_deadline_ms = value()?
                    .parse()
                    .map_err(|_| "bad --settle-retry-deadline-ms")?
            }
            "--vacuum-after" => {
                args.vacuum_after = Some(value()?.parse().map_err(|_| "bad --vacuum-after")?)
            }
            "--prereg" => args.prereg = Some(PathBuf::from(value()?)),
            "--acceptance" => args.acceptance = true,
            "--allow-dirty" => args.allow_dirty = true,
            "--allow-external-data" => args.allow_external_data = true,
            "--dump-fixture" => {
                args.dump_fixture = Some(value()?.parse().map_err(|_| "bad --dump-fixture")?)
            }
            "--probe" => args.probe = Some(value()?.parse().map_err(|_| "bad --probe")?),
            "--recover-only" => args.recover_only = true,
            other => return Err(format!("unknown flag {other}")),
        }
    }
    if settle_retries_seen && settle_attempts_seen {
        return Err("--settle-retries and --settle-attempts are mutually exclusive".into());
    }
    if args.completion_delay_ms.unwrap_or(0) > 0 && args.completion_mode == CompletionMode::None {
        args.completion_mode = CompletionMode::Backlog;
    }
    Ok(args)
}

fn completion_settings(args: &Args) -> (usize, u64, usize) {
    let (batch, delay, batches) = match args.completion_mode {
        CompletionMode::None => (0, 0, 0),
        CompletionMode::Balanced => (64, 0, 1),
        CompletionMode::Heavy => (16, 0, 4),
        CompletionMode::Backlog => (4_096, 500, 1),
    };
    (
        args.completion_batch.unwrap_or(batch),
        args.completion_delay_ms.unwrap_or(delay),
        args.completion_max_batches.unwrap_or(batches),
    )
}

fn workload_config(args: &Args) -> WorkloadConfig {
    WorkloadConfig {
        seed: args.seed,
        size_mode: args.size_mode,
        duplicate_per_mille: args.duplicate_per_mille,
        duplicate_lag: args.duplicate_lag,
    }
}

fn journal_config(args: &Args, db_path: &Path, start_checkpoint: bool) -> JournalConfig {
    let mut config = JournalConfig::new(db_path, [0x33; 16], 11);
    config.cache_kib = args.cache_kib;
    config.start_checkpoint = start_checkpoint;
    config.max_storage_bytes = args.max_storage_mb.saturating_mul(1024 * 1024);
    config.disk_reserve_bytes = args.disk_reserve_mb.saturating_mul(1024 * 1024);
    config.completion_reserve_bytes = args.completion_reserve_mb.saturating_mul(1024 * 1024);
    config.admission_overshoot_bytes = args.overshoot_mb.saturating_mul(1024 * 1024);
    config.storage_check_interval = args.storage_check_interval.max(1);
    config.max_identities = args.max_identities;
    config.reclaim_batch = args.reclaim_batch;
    config.writer_busy_timeout_ms = args.writer_busy_timeout_ms;
    config.checkpoint_busy_timeout_ms = args.checkpoint_busy_timeout_ms;
    if let Some(vacuum) = args.vacuum_after {
        config.vacuum_after_reclaimed = vacuum;
    }
    config.checkpoint = CheckpointPolicy {
        backlog_interval: Duration::from_millis(args.backlog_interval_ms.max(1)),
        idle_interval: Duration::from_millis(args.idle_interval_ms.max(1)),
        soft_backlog_bytes: args.soft_backlog_mb.saturating_mul(1024 * 1024),
        hard_backlog_bytes: args.hard_backlog_mb.saturating_mul(1024 * 1024),
        resume_backlog_bytes: args.resume_backlog_mb.saturating_mul(1024 * 1024),
        physical_soft_bytes: args.physical_soft_mb.saturating_mul(1024 * 1024),
        physical_hard_bytes: args.physical_hard_mb.saturating_mul(1024 * 1024),
        journal_size_limit_bytes: args.journal_size_limit_mb.saturating_mul(1024 * 1024),
        ..CheckpointPolicy::default()
    };
    config
}

fn main() {
    let args = match parse_args() {
        Ok(args) => args,
        Err(error) => {
            eprintln!("bench: {error}");
            std::process::exit(2);
        }
    };
    if args.print_provenance {
        print_provenance(&args);
        return;
    }
    if let Some(count) = args.dump_fixture {
        dump_fixture(&args, count);
        return;
    }
    if let Some(count) = args.preload {
        std::process::exit(preload(&args, count));
    }
    if let Some(count) = args.probe {
        std::process::exit(probe(&args, count));
    }
    if args.recover_only {
        std::process::exit(recover_only(&args));
    }
    let code = run_measured(args);
    std::process::exit(code);
}

// ---------------------------------------------------------------------------
// bounded queue
// ---------------------------------------------------------------------------

struct QueueState<T> {
    items: VecDeque<T>,
    closed: bool,
}

struct BoundedQueue<T> {
    state: Mutex<QueueState<T>>,
    not_empty: Condvar,
    not_full: Condvar,
    capacity: usize,
    depth: AtomicUsize,
    peak: AtomicUsize,
    pushed: AtomicU64,
    blocked_ns: AtomicU64,
    blocked_events: AtomicU64,
}

impl<T> BoundedQueue<T> {
    fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(QueueState {
                items: VecDeque::with_capacity(capacity.min(4096)),
                closed: false,
            }),
            not_empty: Condvar::new(),
            not_full: Condvar::new(),
            capacity: capacity.max(1),
            depth: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            pushed: AtomicU64::new(0),
            blocked_ns: AtomicU64::new(0),
            blocked_events: AtomicU64::new(0),
        })
    }

    fn push_with<F>(&self, make: F) -> Result<Duration, ()>
    where
        F: FnOnce(Duration) -> T,
    {
        let started = Instant::now();
        let mut state = self.state.lock().expect("queue lock");
        while state.items.len() >= self.capacity && !state.closed {
            let (next, _) = self
                .not_full
                .wait_timeout(state, Duration::from_millis(20))
                .expect("queue wait");
            state = next;
        }
        let waited = started.elapsed();
        if state.closed {
            return Err(());
        }
        state.items.push_back(make(waited));
        let depth = state.items.len();
        self.depth.store(depth, Ordering::Relaxed);
        self.peak.fetch_max(depth, Ordering::Relaxed);
        self.pushed.fetch_add(1, Ordering::Relaxed);
        if waited > Duration::from_micros(50) {
            self.blocked_ns
                .fetch_add(waited.as_nanos() as u64, Ordering::Relaxed);
            self.blocked_events.fetch_add(1, Ordering::Relaxed);
        }
        self.not_empty.notify_one();
        Ok(waited)
    }

    fn push(&self, item: T) -> Result<Duration, ()> {
        self.push_with(|_| item)
    }

    fn pop(&self, timeout: Duration) -> Option<T> {
        let mut state = self.state.lock().expect("queue lock");
        if state.items.is_empty() && !state.closed {
            let (next, _) = self
                .not_empty
                .wait_timeout(state, timeout)
                .expect("queue wait");
            state = next;
        }
        let item = state.items.pop_front();
        if item.is_some() {
            let depth = state.items.len();
            self.depth.store(depth, Ordering::Relaxed);
            self.not_full.notify_one();
        }
        item
    }

    fn is_empty(&self) -> bool {
        self.state.lock().expect("queue lock").items.is_empty()
    }

    fn is_closed(&self) -> bool {
        self.state.lock().expect("queue lock").closed
    }

    fn len(&self) -> usize {
        self.state.lock().expect("queue lock").items.len()
    }

    fn close(&self) {
        let mut state = self.state.lock().expect("queue lock");
        state.closed = true;
        self.not_empty.notify_all();
        self.not_full.notify_all();
    }

    fn peak(&self) -> usize {
        self.peak.load(Ordering::Relaxed)
    }

    fn blocked_ns(&self) -> u64 {
        self.blocked_ns.load(Ordering::Relaxed)
    }

    fn blocked_events(&self) -> u64 {
        self.blocked_events.load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------------------
// streaming sample sink
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct AdmissionSample {
    index: u64,
    outcome: u8,
    reason: u8,
    size: u64,
    intended_offset_ns: u64,
    enqueue_offset_ns: u64,
    begin_offset_ns: u64,
    finish_offset_ns: u64,
    enqueue_wait_ns: u64,
    queue_wait_ns: u64,
    retry_ns: u64,
    retry_count: u64,
    admit_ns: u64,
    latency_ns: u64,
    admission_seq: i64,
    stream_seq: i64,
    server: [u8; 16],
    intended_window: bool,
}

#[derive(Clone, Copy)]
struct CompletionSample {
    phase: u8,
    status: u8, // 1 = committed, 2 = reconciled, 3 = error
    admission_seq: i64,
    server: [u8; 16],
    fingerprint: [u8; 32],
    eligible_offset_ns: u64,
    done_offset_ns: u64,
    latency_ns: u64,
    total_latency_ns: u64,
    batch_ns: u64,
    batch_len: u64,
}

enum SinkRecord {
    Admission(AdmissionSample),
    Completion(CompletionSample),
}

struct LogHist {
    buckets: Vec<u64>,
    bounds: Vec<u64>,
    count: u64,
    max: u64,
    min: u64,
    sum: u128,
}

impl Default for LogHist {
    fn default() -> Self {
        Self::new(64)
    }
}

impl LogHist {
    fn new(bucket_count: usize) -> Self {
        let bucket_count = bucket_count.max(8);
        let max_ns = 60_000_000_000f64; // 60 s
        let ln_max = max_ns.ln();
        let mut bounds = Vec::with_capacity(bucket_count);
        for index in 0..bucket_count {
            let value = (ln_max * index as f64 / (bucket_count - 1) as f64).exp();
            bounds.push(value.ceil() as u64);
        }
        Self {
            buckets: vec![0; bucket_count],
            bounds,
            count: 0,
            max: 0,
            min: u64::MAX,
            sum: 0,
        }
    }

    fn add(&mut self, value: u64) {
        self.count += 1;
        self.max = self.max.max(value);
        self.min = self.min.min(value);
        self.sum += value as u128;
        let index = if value == 0 {
            0
        } else {
            let ln_max = (self.bounds.last().copied().unwrap_or(1) as f64).ln();
            let scaled = ((value as f64).ln() / ln_max * (self.buckets.len() - 1) as f64).ceil();
            (scaled as usize).min(self.buckets.len() - 1)
        };
        self.buckets[index] += 1;
    }

    fn percentile(&self, fraction: f64) -> u64 {
        if self.count == 0 {
            return 0;
        }
        let target = ((self.count as f64) * fraction).ceil() as u64;
        let mut cumulative = 0u64;
        for (index, count) in self.buckets.iter().enumerate() {
            cumulative += count;
            if cumulative >= target {
                return self.bounds[index];
            }
        }
        self.max
    }

    fn mean(&self) -> u64 {
        if self.count == 0 {
            0
        } else {
            (self.sum / self.count as u128) as u64
        }
    }
}

struct WindowStats {
    offered: u64,
    processed: u64,
    accepted: u64,
    duplicate: u64,
    rejected: u64,
    latency_max_ns: u64,
    queue_wait_max_ns: u64,
    enqueue_wait_max_ns: u64,
    completion_count: u64,
    completion_max_ns: u64,
    accepted_hist: LogHist,
    completion_hist: LogHist,
}

impl WindowStats {
    fn new() -> Self {
        Self {
            offered: 0,
            processed: 0,
            accepted: 0,
            duplicate: 0,
            rejected: 0,
            latency_max_ns: 0,
            queue_wait_max_ns: 0,
            enqueue_wait_max_ns: 0,
            completion_count: 0,
            completion_max_ns: 0,
            accepted_hist: LogHist::new(128),
            completion_hist: LogHist::new(128),
        }
    }
}

#[derive(Default)]
struct SinkCounts {
    samples: u64,
    accepted: u64,
    duplicate: u64,
    rejected: u64,
    rejected_by_reason: [u64; 13],
    rejected_by_reason_measured: [u64; 13],
    accepted_measured: u64,
    duplicate_measured: u64,
    rejected_measured: u64,
    accepted_finished_in_window: u64,
    accepted_intended_in_window_finished_late: u64,
    late_max_ns: u64,
    completion_published: u64,
    completion_persisted: u64,
    completion_errors: u64,
    completion_reconciled: u64,
    completion_published_latency_max: u64,
    completion_persisted_latency_max: u64,
}

struct Analysis {
    counts: SinkCounts,
    accepted: LogHist,
    duplicate: LogHist,
    rejected: LogHist,
    completion_published: LogHist,
    completion_persisted: LogHist,
    enqueue_wait: LogHist,
    queue_wait: LogHist,
    retry: LogHist,
    admit: LogHist,
    slip: LogHist,
    windows: Vec<WindowStats>,
    window_count: usize,
    warmup_ns: u64,
    measurement_ns: u64,
}

fn sample_writer(
    samples_path: PathBuf,
    completion_path: PathBuf,
    queue: Arc<BoundedQueue<SinkRecord>>,
    window_count: usize,
    warmup_ns: u64,
    measurement_ns: u64,
) -> JoinHandle<Result<(Analysis, f64), String>> {
    thread::spawn(move || {
        let cpu_started = thread_cpu_seconds();
        let sample_file = File::create(&samples_path).map_err(|e| e.to_string())?;
        let completion_file = File::create(&completion_path).map_err(|e| e.to_string())?;
        let mut samples = BufWriter::with_capacity(1 << 20, sample_file);
        let mut completions = BufWriter::with_capacity(1 << 20, completion_file);
        writeln!(
            samples,
            "index,outcome,reason,size,intended_offset_ns,enqueue_offset_ns,begin_offset_ns,finish_offset_ns,enqueue_wait_ns,queue_wait_ns,retry_ns,retry_count,admit_ns,latency_ns,admission_seq,stream_seq,server_hex,intended_window"
        )
        .map_err(|e| e.to_string())?;
        writeln!(
            completions,
            "phase,status,admission_seq,server_hex,fingerprint_hex,eligible_offset_ns,done_offset_ns,latency_ns,total_latency_ns,batch_ns,batch_len"
        )
        .map_err(|e| e.to_string())?;

        let mut counts = SinkCounts::default();
        let mut accepted = LogHist::new(2_048);
        let mut duplicate = LogHist::new(2_048);
        let mut rejected = LogHist::new(2_048);
        let mut completion_published = LogHist::new(2_048);
        let mut completion_persisted = LogHist::new(2_048);
        let mut enqueue_wait = LogHist::new(2_048);
        let mut queue_wait = LogHist::new(2_048);
        let mut retry = LogHist::new(2_048);
        let mut admit = LogHist::new(2_048);
        let mut slip = LogHist::new(2_048);
        let mut windows: Vec<WindowStats> = (0..window_count).map(|_| WindowStats::new()).collect();

        loop {
            let record = match queue.pop(Duration::from_millis(100)) {
                Some(record) => record,
                None if queue.is_closed() && queue.is_empty() => break,
                None => continue,
            };
            match record {
                SinkRecord::Admission(sample) => {
                    counts.samples += 1;
                    let reason = sample.reason as usize;
                    let reason = reason.min(REASON_NAMES.len() - 1);
                    enqueue_wait.add(sample.enqueue_wait_ns);
                    queue_wait.add(sample.queue_wait_ns);
                    retry.add(sample.retry_ns);
                    admit.add(sample.admit_ns);
                    let late = sample
                        .enqueue_offset_ns
                        .saturating_sub(sample.intended_offset_ns);
                    slip.add(late);

                    let window_index = (sample.intended_offset_ns / 1_000_000_000) as usize;
                    if let Some(window) = windows.get_mut(window_index) {
                        window.offered += 1;
                        window.processed += 1;
                        window.enqueue_wait_max_ns =
                            window.enqueue_wait_max_ns.max(sample.enqueue_wait_ns);
                        window.queue_wait_max_ns =
                            window.queue_wait_max_ns.max(sample.queue_wait_ns);
                        match sample.outcome {
                            OUT_ACCEPTED => window.accepted += 1,
                            OUT_DUPLICATE => window.duplicate += 1,
                            _ => window.rejected += 1,
                        }
                        if sample.outcome == OUT_ACCEPTED {
                            window.latency_max_ns = window.latency_max_ns.max(sample.latency_ns);
                            window.accepted_hist.add(sample.latency_ns);
                        }
                    }

                    match sample.outcome {
                        OUT_ACCEPTED => {
                            counts.accepted += 1;
                            if sample.intended_window {
                                counts.accepted_measured += 1;
                                accepted.add(sample.latency_ns);
                                let window_end = warmup_ns.saturating_add(measurement_ns);
                                if sample.finish_offset_ns < window_end {
                                    counts.accepted_finished_in_window += 1;
                                } else {
                                    counts.accepted_intended_in_window_finished_late += 1;
                                    counts.late_max_ns = counts.late_max_ns.max(sample.latency_ns);
                                }
                            }
                        }
                        OUT_DUPLICATE => {
                            counts.duplicate += 1;
                            counts.rejected_by_reason[reason] += 0;
                            if sample.intended_window {
                                counts.duplicate_measured += 1;
                                duplicate.add(sample.latency_ns);
                            }
                        }
                        _ => {
                            counts.rejected += 1;
                            counts.rejected_by_reason[reason] += 1;
                            if sample.intended_window {
                                counts.rejected_measured += 1;
                                counts.rejected_by_reason_measured[reason] += 1;
                                rejected.add(sample.latency_ns);
                            }
                        }
                    }

                    write!(
                        samples,
                        "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},",
                        sample.index,
                        sample.outcome,
                        sample.reason,
                        sample.size,
                        sample.intended_offset_ns,
                        sample.enqueue_offset_ns,
                        sample.begin_offset_ns,
                        sample.finish_offset_ns,
                        sample.enqueue_wait_ns,
                        sample.queue_wait_ns,
                        sample.retry_ns,
                        sample.retry_count,
                        sample.admit_ns,
                        sample.latency_ns,
                        sample.admission_seq,
                        sample.stream_seq,
                        hex(&sample.server),
                    )
                    .map_err(|e| e.to_string())?;
                    writeln!(samples, "{}", sample.intended_window as u8)
                        .map_err(|e| e.to_string())?;
                }
                SinkRecord::Completion(sample) => {
                    let window_index = (sample.done_offset_ns / 1_000_000_000) as usize;
                    if let Some(window) = windows.get_mut(window_index) {
                        window.completion_count += 1;
                        window.completion_max_ns = window.completion_max_ns.max(sample.latency_ns);
                        window.completion_hist.add(sample.latency_ns);
                    }
                    match sample.status {
                        1 => {
                            if sample.phase == 3 {
                                counts.completion_published += 1;
                                counts.completion_published_latency_max = counts
                                    .completion_published_latency_max
                                    .max(sample.latency_ns);
                                completion_published.add(sample.latency_ns);
                            } else {
                                counts.completion_persisted += 1;
                                counts.completion_persisted_latency_max = counts
                                    .completion_persisted_latency_max
                                    .max(sample.latency_ns);
                                completion_persisted.add(sample.latency_ns);
                            }
                        }
                        2 => {
                            counts.completion_reconciled += 1;
                            if sample.phase == 3 {
                                counts.completion_published += 1;
                                completion_published.add(sample.latency_ns);
                            } else {
                                counts.completion_persisted += 1;
                                completion_persisted.add(sample.latency_ns);
                            }
                        }
                        _ => counts.completion_errors += 1,
                    }
                    write!(
                        completions,
                        "{},{},{},{},",
                        sample.phase,
                        sample.status,
                        sample.admission_seq,
                        hex(&sample.server),
                    )
                    .map_err(|e| e.to_string())?;
                    writeln!(
                        completions,
                        "{},{},{},{},{},{},{},{}",
                        hex(&sample.fingerprint),
                        sample.eligible_offset_ns,
                        sample.done_offset_ns,
                        sample.latency_ns,
                        sample.total_latency_ns,
                        sample.batch_ns,
                        sample.batch_len,
                        sample.phase,
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
        }
        samples.flush().map_err(|e| e.to_string())?;
        completions.flush().map_err(|e| e.to_string())?;
        let cpu_used = (thread_cpu_seconds() - cpu_started).max(0.0);
        Ok((
            Analysis {
                counts,
                accepted,
                duplicate,
                rejected,
                completion_published,
                completion_persisted,
                enqueue_wait,
                queue_wait,
                retry,
                admit,
                slip,
                windows,
                window_count,
                warmup_ns,
                measurement_ns,
            },
            cpu_used,
        ))
    })
}

// ---------------------------------------------------------------------------
// producers
// ---------------------------------------------------------------------------

struct QueuedAdmission {
    index: u64,
    request: AdmissionRequest,
    intended_offset_ns: u64,
    enqueue_offset_ns: u64,
    enqueue_wait_ns: u64,
}

fn producer_loop(
    id: usize,
    args: Arc<Args>,
    workload: WorkloadConfig,
    queue: Arc<BoundedQueue<QueuedAdmission>>,
    start: Instant,
    total: u64,
    stop: Arc<AtomicBool>,
    done: Arc<AtomicUsize>,
    producers: usize,
) -> f64 {
    let cpu_started = thread_cpu_seconds();
    let mut index = id as u64;
    while index < total && !stop.load(Ordering::Relaxed) {
        let intended_offset = intended_offset_ns(index, args.rate).min(u64::MAX as u128) as u64;
        sleep_until(start + Duration::from_nanos(intended_offset));
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let request = request_for_with(index, &workload);
        let requested_at = Instant::now();
        let enqueue_offset_ns = requested_at
            .checked_duration_since(start)
            .unwrap_or_default()
            .as_nanos()
            .min(u64::MAX as u128) as u64;
        let result = queue.push_with(|waited| QueuedAdmission {
            index,
            request,
            intended_offset_ns: intended_offset,
            enqueue_offset_ns,
            enqueue_wait_ns: waited.as_nanos().min(u64::MAX as u128) as u64,
        });
        if result.is_err() {
            break;
        }
        index = index.saturating_add(producers as u64);
    }
    done.fetch_add(1, Ordering::SeqCst);
    (thread_cpu_seconds() - cpu_started).max(0.0)
}

fn sleep_until(deadline: Instant) {
    loop {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let remaining = deadline - now;
        let timespec = libc::timespec {
            tv_sec: remaining.as_secs() as libc::time_t,
            tv_nsec: remaining.subsec_nanos() as libc::c_long,
        };
        // SAFETY: a valid timespec is passed; no output pointer is required for
        // a relative sleep. Interruptions are retried.
        let result = unsafe {
            libc::clock_nanosleep(libc::CLOCK_MONOTONIC, 0, &timespec, std::ptr::null_mut())
        };
        if result == 0 {
            return;
        }
        if result != libc::EINTR {
            std::thread::yield_now();
            return;
        }
    }
}

// ---------------------------------------------------------------------------
// completion scheduler
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct ScheduledTarget {
    target: (i64, [u8; 16], [u8; 32]),
    eligible: Instant,
    admitted: Instant,
    category: u8,
}

struct CompletionState {
    queues: [VecDeque<ScheduledTarget>; 2],
    batch: usize,
    delay: Duration,
    publish_delay: Duration,
    partial_after: Duration,
    max_batches: usize,
    max_outstanding: u64,
    outstanding: u64,
    /// Set when settlement has failed permanently. The batch stays queued so
    /// its SQLite rows remain discoverable, but it is never replayed.
    permanent_failure: Option<String>,
}

impl CompletionState {
    fn new(args: &Args) -> Self {
        let (batch, delay_ms, max_batches) = completion_settings(args);
        Self {
            queues: [VecDeque::new(), VecDeque::new()],
            batch: batch.min(sqlite_journal::journal::MAX_SETTLE_BATCH),
            delay: Duration::from_millis(delay_ms),
            publish_delay: Duration::from_millis(args.publish_delay_ms),
            partial_after: Duration::from_millis(50),
            max_batches,
            max_outstanding: args.max_outstanding_targets.max(1),
            outstanding: 0,
            permanent_failure: None,
        }
    }

    fn enabled(&self) -> bool {
        self.batch > 0
    }

    fn schedule(&mut self, admission: &Admission, admitted: Instant, phase: usize) {
        if !self.enabled() {
            return;
        }
        let eligible = if phase == 0 {
            admitted + self.delay
        } else {
            admitted + self.publish_delay
        };
        self.queues[phase].push_back(ScheduledTarget {
            target: (
                admission.admission_seq,
                admission.server_message_id,
                admission.payload_fingerprint,
            ),
            eligible,
            admitted,
            category: 0,
        });
        self.outstanding += 1;
    }

    /// Start at the first state the recovered row has not already proven.
    /// A duplicate retry must not ask for a 3 -> 2 transition; that is a typed
    /// invalid transition in the journal and would make an idempotent retry
    /// look like a correctness failure.
    fn schedule_for_status(&mut self, admission: &Admission, admitted: Instant, status: i64) {
        if !self.enabled() {
            return;
        }
        if status < 2 {
            self.schedule(admission, admitted, 0);
        } else if status == 2 {
            self.schedule(admission, admitted, 1);
        }
    }

    fn outstanding(&self) -> u64 {
        self.outstanding
    }

    fn schedule_binding(
        &mut self,
        seq: i64,
        server: [u8; 16],
        fingerprint: [u8; 32],
        phase: usize,
        eligible: Instant,
    ) {
        if !self.enabled() {
            return;
        }
        self.queues[phase].push_back(ScheduledTarget {
            target: (seq, server, fingerprint),
            eligible,
            admitted: eligible,
            category: 0,
        });
        self.outstanding += 1;
    }
}

#[derive(Clone, Copy, Debug)]
struct SettleRetryPolicy {
    /// Maximum attempts, including the first. Zero is treated as one attempt.
    max_attempts: u32,
    /// Hard elapsed-time bound for one batch. The deadline gates starting
    /// another attempt or backoff sleep; an attempt already inside synchronous
    /// SQLite may overrun by its busy timeout and statement execution, and the
    /// post-failure reconciliation lookup is allowed to finish.
    deadline: Duration,
}

impl SettleRetryPolicy {
    fn from_args(args: &Args) -> Self {
        let max_attempts = match args.settle_attempts {
            Some(attempts) => attempts.max(1),
            None => args.settle_retries.saturating_add(1).max(1),
        };
        Self {
            max_attempts,
            deadline: Duration::from_millis(args.settle_retry_deadline_ms.max(1)),
        }
    }
}

/// Completion settlement can safely replay only writer-contention or
/// commit-ambiguity errors: the batch transactions are atomic and the target
/// state is monotonic, with a lookup reconciliation after exhaustion.
/// Capacity, storage-pressure, and administrative errors are reported
/// immediately instead of being retried merely because the core admission
/// classifier treats them as retryable.
fn completion_retryable(error: &JournalError) -> bool {
    matches!(error, JournalError::Busy | JournalError::AmbiguousCommit(_))
}

/// Quarantine (4) is numerically above completion states but is not
/// completion. Reconciliation must only accept the exact phase or a later
/// valid completion state.
fn completion_status_satisfies(status: i64, phase: u8) -> bool {
    match phase {
        2 => matches!(status, STATE_PERSISTED | STATE_PUBLISHED),
        3 => status == STATE_PUBLISHED,
        _ => false,
    }
}

/// Bounded exponential backoff for the completion scheduler. The first delay
/// is 1 ms and the cap is 100 ms, so a retry window never becomes a spin.
fn completion_retry_backoff(attempt: u32) -> Duration {
    let millis = 1u64 << attempt.saturating_sub(1).min(7);
    Duration::from_millis(millis.min(100))
}

fn append_fatal(counters: &mut RunCounters, message: String) {
    match counters.fatal.take() {
        None => counters.fatal = Some(message),
        Some(existing) => {
            if existing.split("; ").any(|part| part == message.as_str()) {
                counters.fatal = Some(existing);
            } else {
                counters.fatal = Some(format!("{existing}; {message}"));
            }
        }
    }
}

#[derive(Debug)]
struct SettleFailure {
    message: String,
    retryable: bool,
    attempts: u32,
}

struct CompletionOutcome {
    batch_ns: u64,
    batch_len: usize,
    error: Option<SettleFailure>,
    reconciled: bool,
    attempts: u32,
}

fn settle_targets(
    journal: &mut Journal,
    targets: &[ScheduledTarget],
    phase: u8,
    policy: SettleRetryPolicy,
) -> CompletionOutcome {
    let deadline = Instant::now() + policy.deadline;
    settle_targets_until(journal, targets, phase, policy.max_attempts, deadline)
}

/// Reconcile only outcomes that are uncertain/retryable. The exact binding and
/// a valid completion state for the phase must both match; a permanent error is
/// never masked by a status lookup.
fn reconcile_targets(journal: &Journal, targets: &[ScheduledTarget], phase: u8) -> bool {
    targets.iter().all(
        |scheduled| match journal.lookup_admission(scheduled.target.0) {
            Ok(Some(lookup)) => {
                lookup.server_message_id == scheduled.target.1
                    && lookup.payload_fingerprint == scheduled.target.2
                    && completion_status_satisfies(lookup.status, phase)
            }
            _ => false,
        },
    )
}

fn settle_targets_until(
    journal: &mut Journal,
    targets: &[ScheduledTarget],
    phase: u8,
    max_attempts: u32,
    deadline: Instant,
) -> CompletionOutcome {
    let started = Instant::now();
    let bindings: Vec<(i64, [u8; 16], [u8; 32])> =
        targets.iter().map(|target| target.target).collect();
    let mut attempts = 0u32;
    let mut last_failure: Option<(String, bool)> = None;
    let (last_error, last_retryable) = loop {
        if Instant::now() >= deadline
            && let Some(failure) = last_failure.take()
        {
            break failure;
        }
        attempts = attempts.saturating_add(1);
        let result = if phase == 2 {
            journal.mark_persisted(&bindings).map(|_| ())
        } else {
            journal.simulate_publish_admissions(&bindings).map(|_| ())
        };
        match result {
            Ok(()) => {
                return CompletionOutcome {
                    batch_ns: started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                    batch_len: targets.len(),
                    error: None,
                    reconciled: false,
                    attempts,
                };
            }
            Err(error) => {
                let retryable = completion_retryable(&error);
                let message = format!("{error:?}");
                if !retryable || attempts >= max_attempts || Instant::now() >= deadline {
                    break (message, retryable);
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break (message, retryable);
                }
                last_failure = Some((message, retryable));
                let backoff = completion_retry_backoff(attempts).min(remaining);
                if !backoff.is_zero() {
                    std::thread::sleep(backoff);
                }
            }
        }
    };

    // Reconciliation is a proof, not a silent clear: only a retryable/unknown
    // outcome may be masked, and every target must match its exact binding and
    // be in a valid at-or-after completion state for the phase. Quarantine is
    // never completion. Permanent errors are reported without this lookup.
    let reconciled = last_retryable && reconcile_targets(journal, targets, phase);
    CompletionOutcome {
        batch_ns: started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
        batch_len: targets.len(),
        error: Some(SettleFailure {
            message: last_error,
            retryable: last_retryable,
            attempts,
        }),
        reconciled,
        attempts,
    }
}

fn redrive_from_pending(
    journal: &mut Journal,
    completion: &mut CompletionState,
    args: &Args,
) -> Result<u64, String> {
    if !completion.enabled() {
        return Ok(0);
    }
    let now = Instant::now();
    let mut after = 0i64;
    let mut scheduled = 0u64;
    while completion.outstanding() < completion.max_outstanding {
        let page = journal
            .pending_unsettled_page(after, 1_024)
            .map_err(|error| format!("{error:?}"))?;
        if page.rows.is_empty() {
            break;
        }
        for row in &page.rows {
            if row.state == 4 {
                continue;
            }
            let phase = if row.state <= 1 { 0 } else { 1 };
            completion.schedule_binding(
                row.admission_seq,
                row.server_message_id,
                row.payload_fingerprint,
                phase,
                now,
            );
            scheduled += 1;
        }
        match page.next_after_seq {
            Some(next) => after = next,
            None => break,
        }
    }
    let _ = args;
    Ok(scheduled)
}

fn service_completions(
    journal: &mut Journal,
    state: &mut CompletionState,
    sink: &Arc<BoundedQueue<SinkRecord>>,
    start: Instant,
    force: bool,
    policy: SettleRetryPolicy,
    drain: bool,
    outer_deadline: Option<Instant>,
    counters: &mut RunCounters,
) -> bool {
    if !state.enabled() {
        return true;
    }
    if state.permanent_failure.is_some() {
        // A known permanent batch is never replayed. Its rows remain in
        // SQLite and in the queue for discovery.
        return false;
    }
    for _ in 0..state.max_batches.max(1) {
        let now = Instant::now();
        let batch_deadline = match outer_deadline {
            Some(outer) => (now + policy.deadline).min(outer),
            None => now + policy.deadline,
        };
        if batch_deadline <= now {
            // Do not start a fresh batch after the outer drain deadline. A
            // batch already inside SQLite may finish and its reconciliation
            // may overrun by its own bounded work.
            break;
        }
        // Prefer the queue whose head became eligible first. This keeps a
        // publication queue from starving behind a persistent queue.
        let phase_index = match (state.queues[0].front(), state.queues[1].front()) {
            (Some(a), Some(b)) => {
                if a.eligible <= b.eligible {
                    0
                } else {
                    1
                }
            }
            (Some(_), None) => 0,
            (None, Some(_)) => 1,
            (None, None) => break,
        };
        let front_eligible = match state.queues[phase_index].front() {
            Some(front) => front.eligible,
            None => continue,
        };
        let partial_due = now.saturating_duration_since(front_eligible) >= state.partial_after;
        if !force && !partial_due && front_eligible > now {
            if state.queues[1 - phase_index].is_empty() {
                break;
            }
            continue;
        }
        if Instant::now() >= batch_deadline {
            break;
        }
        let mut batch = Vec::with_capacity(state.batch);
        {
            let queue = &mut state.queues[phase_index];
            while batch.len() < state.batch {
                match queue.front() {
                    Some(front) if force || front.eligible <= now => {
                        batch.push(queue.pop_front().expect("front"));
                    }
                    _ => break,
                }
            }
        }
        if batch.is_empty() {
            break;
        }
        // Do not settle a tiny batch at the cadence tick unless it has waited
        // for the partial-flush delay or the run is draining.
        if !force && batch.len() < state.batch && !partial_due {
            for target in batch.into_iter().rev() {
                state.queues[phase_index].push_front(target);
            }
            break;
        }
        let phase = if phase_index == 0 { 2 } else { 3 };
        let outcome =
            settle_targets_until(journal, &batch, phase, policy.max_attempts, batch_deadline);
        counters.completion_settle_attempts = counters
            .completion_settle_attempts
            .saturating_add(outcome.attempts as u64);
        if outcome.reconciled && outcome.attempts > 1 {
            counters.completion_retry_recoveries =
                counters.completion_retry_recoveries.saturating_add(1);
        }
        let done = Instant::now();
        let done_offset = done
            .checked_duration_since(start)
            .unwrap_or_default()
            .as_nanos()
            .min(u64::MAX as u128) as u64;
        for scheduled in &batch {
            let eligible_offset = scheduled
                .eligible
                .checked_duration_since(start)
                .unwrap_or_default()
                .as_nanos()
                .min(u64::MAX as u128) as u64;
            let admitted_offset = scheduled
                .admitted
                .checked_duration_since(start)
                .unwrap_or_default()
                .as_nanos()
                .min(u64::MAX as u128) as u64;
            let record = CompletionSample {
                phase,
                status: if outcome.error.is_some() && !outcome.reconciled {
                    3
                } else if outcome.reconciled {
                    2
                } else {
                    1
                },
                admission_seq: scheduled.target.0,
                server: scheduled.target.1,
                fingerprint: scheduled.target.2,
                eligible_offset_ns: eligible_offset,
                done_offset_ns: done_offset,
                latency_ns: done_offset.saturating_sub(eligible_offset),
                total_latency_ns: done_offset.saturating_sub(admitted_offset),
                batch_ns: outcome.batch_ns,
                batch_len: outcome.batch_len as u64,
            };
            if sink.push(SinkRecord::Completion(record)).is_err() {
                append_fatal(
                    counters,
                    "sample sink closed during completion record".into(),
                );
                return false;
            }
        }
        if let Some(failure) = &outcome.error
            && !outcome.reconciled
        {
            counters.settle_errors += 1;
            // Preserve the work: put it back at the front of its queue.
            for target in batch.into_iter().rev() {
                state.queues[phase_index].push_front(target);
            }
            if failure.retryable {
                counters.completion_retry_exhaustions =
                    counters.completion_retry_exhaustions.saturating_add(1);
                if drain {
                    // The drain caller owns the deadline; a transient Busy
                    // is retried there instead of aborting on one window.
                    return true;
                }
                counters.fatal = Some(format!(
                    "completion phase {phase} retry budget exhausted for {} targets after {} attempts: {}",
                    outcome.batch_len, failure.attempts, failure.message
                ));
            } else {
                counters.completion_permanent_errors =
                    counters.completion_permanent_errors.saturating_add(1);
                let message = format!(
                    "completion phase {phase} failed permanently for {} targets after {} attempts: {}",
                    outcome.batch_len, failure.attempts, failure.message
                );
                state.permanent_failure = Some(message.clone());
                append_fatal(counters, message);
            }
            return false;
        }
        if outcome.error.is_none() && outcome.attempts > 1 {
            counters.completion_retry_recoveries =
                counters.completion_retry_recoveries.saturating_add(1);
        }
        state.outstanding = state.outstanding.saturating_sub(batch.len() as u64);
        if phase == 2 {
            for scheduled in &batch {
                let eligible = done + state.publish_delay;
                state.queues[1].push_back(ScheduledTarget {
                    target: scheduled.target,
                    eligible,
                    admitted: scheduled.admitted,
                    category: scheduled.category,
                });
                state.outstanding += 1;
            }
        }
        if !force && state.queues[phase_index].is_empty() {
            break;
        }
    }
    true
}

fn drain_completions(
    journal: &mut Journal,
    completion: &mut CompletionState,
    sink: &Arc<BoundedQueue<SinkRecord>>,
    start: Instant,
    args: &Args,
    counters: &mut RunCounters,
) {
    if !completion.enabled() {
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(args.drain_timeout_s);
    let mut timed_out = false;
    loop {
        if completion.permanent_failure.is_some() {
            // Do not replay a known permanent batch. Its rows remain in SQLite
            // for discovery; stopping the drain here is not a deadline expiry.
            break;
        }
        let pending_now = match journal.pending_incomplete() {
            Ok(pending) => pending,
            Err(error) => {
                append_fatal(
                    counters,
                    format!("completion drain pending_incomplete query failed: {error:?}"),
                );
                break;
            }
        };
        if completion.outstanding() == 0 && pending_now > 0 {
            match redrive_from_pending(journal, completion, args) {
                Ok(redriven) => {
                    counters.redriven_targets += redriven;
                    if redriven == 0 {
                        break;
                    }
                }
                Err(error) => {
                    append_fatal(counters, format!("completion redrive: {error}"));
                    break;
                }
            }
        }
        if completion.outstanding() == 0 {
            break;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            break;
        }
        let before = completion.outstanding();
        let ok = service_completions(
            journal,
            completion,
            sink,
            start,
            true,
            SettleRetryPolicy::from_args(args),
            true,
            Some(deadline),
            counters,
        );
        if !ok {
            // A permanent failure (or a closed sample sink) is final. A
            // pre-existing run fatal must not cut the drain short: the drain
            // exists to settle accepted work left by that failure.
            break;
        }
        if completion.outstanding() == before {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                timed_out = true;
                break;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(2)));
        }
    }
    if let Some(reason) = &completion.permanent_failure
        && counters.fatal.is_none()
    {
        counters.fatal = Some(reason.clone());
    }
    if timed_out && completion.outstanding() > 0 {
        counters.completion_drain_timeouts += 1;
        append_fatal(
            counters,
            format!(
                "{} completion targets were not settled before the drain deadline",
                completion.outstanding()
            ),
        );
    }
    if args.reclaim && counters.fatal.is_none() {
        for _ in 0..8 {
            match journal.reclaim() {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// readers and resource sampling
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct ReaderSummary {
    readers: usize,
    held_transactions: u64,
    max_hold_ns: u64,
    total_hold_ns: u64,
    rows_read: u64,
    errors: u64,
    joined: bool,
}

fn reader_loop(
    index: usize,
    path: PathBuf,
    hold: Duration,
    stop: Arc<AtomicBool>,
    summary: Arc<Mutex<ReaderSummary>>,
) {
    let connection = match Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(connection) => connection,
        Err(error) => {
            let mut guard = summary.lock().expect("reader summary");
            guard.errors += 1;
            guard.readers = guard.readers.max(index + 1);
            let _ = error;
            return;
        }
    };
    let _ = connection.pragma_update(None, "busy_timeout", 1_000);
    let _ = connection.pragma_update(None, "query_only", true);
    while !stop.load(Ordering::Relaxed) {
        let transaction = match connection.unchecked_transaction() {
            Ok(transaction) => transaction,
            Err(_) => {
                summary.lock().expect("reader summary").errors += 1;
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
        };
        let row =
            transaction.query_row("SELECT COUNT(*) FROM pending WHERE state < 3", [], |row| {
                row.get::<_, i64>(0)
            });
        let hold_started = Instant::now();
        while hold_started.elapsed() < hold && !stop.load(Ordering::Relaxed) {
            let remaining = hold.saturating_sub(hold_started.elapsed());
            std::thread::sleep(remaining.min(Duration::from_millis(50)));
        }
        let held = hold_started.elapsed();
        if transaction.commit().is_err() {
            summary.lock().expect("reader summary").errors += 1;
        }
        {
            let mut guard = summary.lock().expect("reader summary");
            guard.held_transactions += 1;
            guard.max_hold_ns = guard.max_hold_ns.max(held.as_nanos() as u64);
            guard.total_hold_ns += held.as_nanos() as u64;
            if let Ok(rows) = row {
                guard.rows_read += rows.max(0) as u64;
            }
        }
        std::thread::sleep(Duration::from_millis(5 + (index as u64 % 5)));
    }
}

#[derive(Default)]
struct ResourceSummary {
    samples: u64,
    db_peak: u64,
    wal_peak: u64,
    shm_peak: u64,
    total_peak: u64,
    free_min: u64,
    payload_peak: u64,
    identity_peak: u64,
    pending_peak: u64,
    wal_frames_peak: u64,
    wal_reusable_peak: u64,
    rss_peak_kb: u64,
    query_max_ns: u64,
    free_below_floor_samples: u64,
    stat_failures: u64,
    quarantined_envelope_peak: u64,
    unsettled_charge_peak: u64,
    retained_records_peak: u64,
    db_at_100k: u64,
    db_at_1m: u64,
    identities_at_100k: u64,
    identities_at_1m: u64,
    errors: u64,
}

fn resource_sampler(
    path: PathBuf,
    interval: Duration,
    detail_every: u64,
    wal_meta_probe: bool,
    stop: Arc<AtomicBool>,
    csv_path: PathBuf,
) -> JoinHandle<(ResourceSummary, f64)> {
    thread::spawn(move || {
        let cpu_started = thread_cpu_seconds();
        let mut summary = ResourceSummary::default();
        let file = match File::create(&csv_path) {
            Ok(file) => file,
            Err(_) => {
                summary.errors += 1;
                return (summary, (thread_cpu_seconds() - cpu_started).max(0.0));
            }
        };
        let mut writer = BufWriter::with_capacity(1 << 16, file);
        let header = "offset_ms,db_bytes,wal_bytes,shm_bytes,total_bytes,free_bytes,rss_kb,payload_bytes,identity_count,pending_rows,page_count,freelist_count,wal_frames,wal_reusable_bytes,wal_meta_ok,query_ns\n";
        if writer.write_all(header.as_bytes()).is_err() {
            summary.errors += 1;
            return (summary, (thread_cpu_seconds() - cpu_started).max(0.0));
        }
        let connection = match Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        {
            Ok(connection) => connection,
            Err(_) => {
                summary.errors += 1;
                return (summary, (thread_cpu_seconds() - cpu_started).max(0.0));
            }
        };
        let _ = connection.busy_timeout(Duration::from_millis(0));
        let probe_connection = if wal_meta_probe {
            Connection::open(&path).ok()
        } else {
            None
        };
        if let Some(probe) = &probe_connection {
            let _ = probe.busy_timeout(Duration::from_millis(0));
        }
        let start = Instant::now();
        let mut iteration = 0u64;
        write_resource_row(
            &mut writer,
            &connection,
            &probe_connection,
            &path,
            start,
            true,
            &mut summary,
        );
        while !stop.load(Ordering::Relaxed) {
            let deadline = Instant::now() + interval;
            while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(20));
            }
            if stop.load(Ordering::Relaxed) {
                break;
            }
            iteration += 1;
            write_resource_row(
                &mut writer,
                &connection,
                &probe_connection,
                &path,
                start,
                iteration.is_multiple_of(detail_every.max(1)),
                &mut summary,
            );
        }
        write_resource_row(
            &mut writer,
            &connection,
            &probe_connection,
            &path,
            start,
            true,
            &mut summary,
        );
        let _ = writer.flush();
        (summary, (thread_cpu_seconds() - cpu_started).max(0.0))
    })
}

fn write_resource_row(
    writer: &mut BufWriter<File>,
    connection: &Connection,
    probe: &Option<Connection>,
    path: &Path,
    start: Instant,
    detail: bool,
    summary: &mut ResourceSummary,
) {
    let query_started = Instant::now();
    let db = file_size(path);
    let wal = file_size(&sidecar(path, "-wal"));
    let shm = file_size(&sidecar(path, "-shm"));
    let total = db.saturating_add(wal).saturating_add(shm);
    let free = free_bytes(path);
    let rss = rss_kb();
    let mut payload = 0u64;
    let mut identities = 0u64;
    let mut pending = 0u64;
    let mut page_count = 0u64;
    let mut freelist = 0u64;
    let mut page_size = 4_096u64;
    let mut wal_meta_ok = 0u8;
    let mut wal_frames = 0u64;
    let mut reusable = 0u64;

    // O(1) resource counters are sampled every interval, not only on the
    // heavier detail tick, so a short 64-row completion batch is not missed.
    if let Ok((next_seq, retained_bytes, retained_records, unsettled_bytes, unsettled_records)) =
        connection.query_row(
            "SELECT next_admission_seq, retained_envelope_bytes, retained_envelope_records, unsettled_charge_bytes, unsettled_records FROM journal_meta WHERE id = 1",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        )
    {
        identities = next_seq.saturating_sub(1).max(0) as u64;
        payload = retained_bytes.max(0) as u64;
        pending = retained_records.max(0) as u64;
        summary.unsettled_charge_peak =
            summary.unsettled_charge_peak.max(unsettled_bytes.max(0) as u64);
        summary.retained_records_peak =
            summary.retained_records_peak.max(retained_records.max(0) as u64);
        let _ = unsettled_records;
    }

    if detail {
        if let Ok(value) = connection.query_row("PRAGMA page_size", [], |row| row.get::<_, i64>(0))
        {
            page_size = value.max(1) as u64;
        }
        if let Ok(value) = connection.query_row("PRAGMA page_count", [], |row| row.get::<_, i64>(0))
        {
            page_count = value.max(0) as u64;
        }
        if let Ok(value) =
            connection.query_row("PRAGMA freelist_count", [], |row| row.get::<_, i64>(0))
        {
            freelist = value.max(0) as u64;
        }
        // Schema v2 keeps O(1) retained/unsettled counters in journal_meta.
        // Reading them avoids a full pending scan in the harness sampler.
        if let Ok((next_seq, retained_bytes, retained_records, unsettled_bytes, unsettled_records)) =
            connection.query_row(
                "SELECT next_admission_seq, retained_envelope_bytes, retained_envelope_records, unsettled_charge_bytes, unsettled_records FROM journal_meta WHERE id = 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )
        {
            identities = next_seq.saturating_sub(1).max(0) as u64;
            payload = retained_bytes.max(0) as u64;
            pending = retained_records.max(0) as u64;
            summary.unsettled_charge_peak =
                summary.unsettled_charge_peak.max(unsettled_bytes.max(0) as u64);
            summary.retained_records_peak =
                summary.retained_records_peak.max(retained_records.max(0) as u64);
            let _ = unsettled_records;
        } else if let Ok((rows, bytes)) = connection.query_row(
            "SELECT COUNT(*), COALESCE(SUM(payload_bytes), 0) FROM pending WHERE envelope IS NOT NULL",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        ) {
            pending = rows.max(0) as u64;
            payload = bytes.max(0) as u64;
        }
        // The state index bounds this to quarantined rows, not the whole table.
        if let Ok(bytes) = connection.query_row(
            "SELECT COALESCE(SUM(payload_bytes), 0) FROM pending WHERE state = 4 AND envelope IS NOT NULL",
            [],
            |row| row.get::<_, i64>(0),
        ) {
            summary.quarantined_envelope_peak =
                summary.quarantined_envelope_peak.max(bytes.max(0) as u64);
        }
        if let Ok(value) = connection.query_row("SELECT COUNT(*) FROM identities", [], |row| {
            row.get::<_, i64>(0)
        }) {
            identities = value.max(0) as u64;
        }
        if let Some(probe) = probe
            && let Ok((busy, log, checkpointed)) =
                probe.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })
            && busy == 0
        {
            wal_meta_ok = 1;
            wal_frames = log.max(0) as u64;
            reusable = log.saturating_sub(checkpointed).max(0) as u64 * page_size;
        }
    }
    if wal_frames == 0 && wal > 32 {
        wal_frames = wal.saturating_sub(32) / (page_size + 24);
    }
    let query_ns = query_started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
    summary.samples += 1;
    summary.db_peak = summary.db_peak.max(db);
    summary.wal_peak = summary.wal_peak.max(wal);
    summary.shm_peak = summary.shm_peak.max(shm);
    summary.total_peak = summary.total_peak.max(total);
    summary.free_min = if summary.free_min == 0 {
        free
    } else {
        summary.free_min.min(free)
    };
    summary.payload_peak = summary.payload_peak.max(payload);
    summary.identity_peak = summary.identity_peak.max(identities);
    summary.pending_peak = summary.pending_peak.max(pending);
    summary.wal_frames_peak = summary.wal_frames_peak.max(wal_frames);
    summary.wal_reusable_peak = summary.wal_reusable_peak.max(reusable);
    summary.rss_peak_kb = summary.rss_peak_kb.max(rss);
    summary.query_max_ns = summary.query_max_ns.max(query_ns);
    if free < 512 * 1024 * 1024 {
        summary.free_below_floor_samples += 1;
    }
    if detail {
        if identities >= 100_000 && summary.db_at_100k == 0 {
            summary.db_at_100k = db;
            summary.identities_at_100k = identities;
        }
        if identities >= 1_000_000 && summary.db_at_1m == 0 {
            summary.db_at_1m = db;
            summary.identities_at_1m = identities;
        }
    }
    let offset_ms = start.elapsed().as_millis() as u64;
    let _ = writeln!(
        writer,
        "{offset_ms},{db},{wal},{shm},{total},{free},{rss},{payload},{identities},{pending},{page_count},{freelist},{wal_frames},{reusable},{wal_meta_ok},{query_ns}"
    );
}

// ---------------------------------------------------------------------------
// measured run
// ---------------------------------------------------------------------------

#[derive(Default)]
struct RunCounters {
    attempted: u64,
    accepted: u64,
    duplicate: u64,
    rejected: u64,
    busy_retries: u64,
    rejected_by_reason: [u64; 13],
    fatal: Option<String>,
    sink_blocked_ns: u64,
    sink_blocked_events: u64,
    sink_errors: u64,
    maintenance_calls: u64,
    maintenance_ns_total: u64,
    maintenance_ns_max: u64,
    maintenance_reclaim_ns: u64,
    maintenance_vacuum_ns: u64,
    maintenance_vacuum_runs: u64,
    maintenance_admission_overlap_events: u64,
    maintenance_errors: u64,
    settle_errors: u64,
    completion_settle_attempts: u64,
    completion_retry_exhaustions: u64,
    completion_retry_recoveries: u64,
    completion_permanent_errors: u64,
    completion_drain_timeouts: u64,
    completion_backpressure_events: u64,
    redriven_targets: u64,
    queued_unprocessed: u64,
}

fn print_provenance(args: &Args) {
    let repo = repo_root();
    let source = git_state(&repo);
    let source_digest = source_manifest_digest(&source.hashes);
    let config_digest = configuration_bundle_digest(args);
    let workload = workload_config(args);
    let total = args
        .rate
        .saturating_mul(args.warmup_s.saturating_add(args.duration_s));
    let fixture = fixture_manifest(total, &workload);
    let exe = std::env::current_exe().unwrap_or_default();
    let exe_name = exe
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    let crash_oracle = exe.with_file_name("crash_oracle");
    println!(
        "{{\"harness_version\":{},\"generated_at_ms\":{},\"campaign_id\":{},\"source_commit\":{},\"source_tree\":{},\"source_worktree_clean\":{},\"source_manifest_sha256\":{},\"configuration_bundle_sha256\":{},\"configuration_bundle_schema\":{},\"source_files\":{},\"binary\":{},\"binary_sha256\":{},\"crash_oracle_binary_sha256\":{},\"sqlite_version\":{},\"sqlite_version_number\":{},\"sqlite_source_id\":{},\"fixture_count\":{},\"fixture_digest\":{},\"fixture_streams\":{},\"fixture_duplicates\":{},\"fixture_size_counts\":{},\"policy\":{},\"gates\":{{\"accepted_p50_ns_max\":{},\"accepted_p95_ns_max\":{},\"accepted_p99_ns_max\":{},\"zero_violations\":true}}}}",
        json_string(HARNESS_VERSION),
        now_ms(),
        json_string(&args.campaign_id),
        json_string(&source.commit),
        json_string(&source.tree),
        source.clean,
        json_string(&source_digest),
        json_string(&config_digest),
        json_string(CONFIG_BUNDLE_SCHEMA),
        hashes_json(&source.hashes),
        json_string(&exe_name),
        json_string(&sha256_file(&exe)),
        json_string(&sha256_file(&crash_oracle)),
        json_string(rusqlite::version()),
        rusqlite::version_number(),
        json_string(&sqlite_source_id()),
        fixture.count,
        json_string(&fixture.digest_hex),
        fixture.distinct_streams,
        fixture.duplicate_requests,
        size_counts_json(&fixture.size_counts),
        checkpoint_policy_json(args),
        GATE_P50_NS,
        GATE_P95_NS,
        GATE_P99_NS,
    );
}

fn run_measured(args: Args) -> i32 {
    let repo = repo_root();
    let paths = match prepare_paths(&args, &repo) {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("bench: {error}");
            return 2;
        }
    };
    let source_before = git_state(&repo);
    let prereg = match args.prereg.as_ref() {
        Some(path) => match load_prereg(path) {
            Ok(prereg) => Some(prereg),
            Err(error) => {
                eprintln!("bench: preregistration: {error}");
                return 2;
            }
        },
        None => None,
    };

    let mut blocked: Option<String> = None;
    if args.acceptance {
        match &prereg {
            Some(prereg) if !prereg.approved => {
                blocked = Some("preregistration is not approved".into())
            }
            Some(prereg) => {
                if prereg.p50 > GATE_P50_NS || prereg.p95 > GATE_P95_NS || prereg.p99 > GATE_P99_NS
                {
                    blocked = Some(
                        "preregistration gates are looser than the provisional absolute gates"
                            .into(),
                    );
                } else if !prereg.engineering_approved {
                    blocked = Some("lead engineering approval is not recorded".into());
                } else if prereg.campaign_id.as_deref() != Some(args.campaign_id.as_str()) {
                    blocked = Some("preregistration campaign_id does not match".into());
                } else if !prereg.zero_violations {
                    blocked = Some("preregistration did not require zero violations".into());
                } else if prereg.rate != args.rate || args.rate != REQUIRED_RATE {
                    blocked = Some(format!(
                        "pre-registered/run rate {}/{} does not match the required {}",
                        prereg.rate, args.rate, REQUIRED_RATE
                    ));
                } else if args.duration_s < prereg.duration_s.max(REQUIRED_DURATION_S) {
                    blocked = Some(format!(
                        "duration {}s is below the pre-registered/required {}s",
                        args.duration_s,
                        prereg.duration_s.max(REQUIRED_DURATION_S)
                    ));
                } else if args.warmup_s < required_warmup_s(prereg.warmup_s) {
                    blocked = Some(format!(
                        "warmup {}s is below the pre-registered/required {}s",
                        args.warmup_s,
                        required_warmup_s(prereg.warmup_s)
                    ));
                } else if args.max_storage_mb == 0 {
                    blocked = Some("a finite --max-storage-mb is mandatory for acceptance".into());
                } else if args.max_identities == 0 {
                    blocked = Some("a finite --max-identities is mandatory for acceptance".into());
                } else if prereg.policy_revision < 6 {
                    blocked = Some("preregistration is not revision 6 cost model".into());
                } else if prereg.completion_reserve_bytes != 128 * 1024 * 1024
                    || prereg.total_reserve_bytes != 640 * 1024 * 1024
                    || prereg.overshoot_bytes != 64 * 1024 * 1024
                {
                    blocked = Some(
                        "preregistered revision-6 reserve cost model does not match 128/640/64 MiB"
                            .into(),
                    );
                } else if args.completion_reserve_mb < 128 {
                    blocked = Some("completion reserve must be at least 128 MiB".into());
                } else if args.disk_reserve_mb < 640 {
                    blocked = Some("disk reserve must be at least 640 MiB (512 MiB safety + preregistered 128 MiB completion)".into());
                } else if args.queue_capacity > 1_024 {
                    blocked = Some("admission queue must be <= 1024 entries".into());
                } else if args.storage_check_interval > 256 {
                    blocked = Some("storage check interval must be <= 256 admissions".into());
                } else if args.busy_retries > 2 {
                    blocked = Some("writer busy attempts must be <= 2".into());
                } else if args.overshoot_mb > 64 {
                    blocked = Some("admission overshoot must be <= 64 MiB".into());
                }
                if blocked.is_none() {
                    let current_source = source_manifest_digest(&source_before.hashes);
                    let current_config = configuration_bundle_digest(&args);
                    match &prereg.source_manifest_sha256 {
                        Some(expected) if expected == &current_source => {}
                        Some(expected) => {
                            blocked = Some(format!(
                                "frozen source manifest {expected} does not match current {current_source}"
                            ))
                        }
                        None => {
                            blocked = Some("preregistration lacks source_manifest_sha256".into())
                        }
                    }
                    if blocked.is_none() {
                        match &prereg.configuration_bundle_sha256 {
                            Some(expected) if expected == &current_config => {}
                            Some(expected) => {
                                blocked = Some(format!(
                                    "frozen configuration {expected} does not match current {current_config}"
                                ))
                            }
                            None => {
                                blocked =
                                    Some("preregistration lacks configuration_bundle_sha256".into())
                            }
                        }
                    }
                    if blocked.is_none() {
                        let current_binary =
                            sha256_file(&std::env::current_exe().unwrap_or_default());
                        match &prereg.bench_binary_sha256 {
                            Some(expected) if expected == &current_binary => {}
                            Some(expected) => {
                                blocked = Some(format!(
                                    "frozen bench binary {expected} does not match current {current_binary}"
                                ))
                            }
                            None => {
                                blocked = Some("preregistration lacks bench_binary_sha256".into())
                            }
                        }
                    }
                }
            }
            None => blocked = Some("acceptance requires --prereg <approved.json>".into()),
        }
        if blocked.is_none() && !is_under(&paths.data_dir, &repo) && !args.allow_external_data {
            blocked = Some("acceptance data directory is outside the worktree".into());
        }
        if let Some(reason) = &blocked {
            eprintln!("bench: acceptance refused: {reason}");
            return 2;
        }
    }

    let workload = workload_config(&args);
    // Hash the full intended fixture before opening the journal. This is
    // expensive but it is evidence, and it happens outside the measured window.
    let total = args
        .rate
        .saturating_mul(args.warmup_s.saturating_add(args.duration_s));
    let fixture = fixture_manifest(total, &workload);
    let baseline = measure_producer_baseline(&args, &workload);

    let db_path = paths.data_dir.join("journal.db");
    let journal = match Journal::initialize(journal_config(&args, &db_path, true)) {
        Ok(journal) => journal,
        Err(error) => {
            eprintln!("bench: open failed: {error:?}");
            return 2;
        }
    };
    if !journal.open_report().created {
        eprintln!(
            "bench: fresh run opened an existing database at {}",
            db_path.display()
        );
        return 2;
    }

    let manifest = manifest_json(
        &args,
        &paths,
        &repo,
        &source_before,
        &prereg,
        &fixture,
        &baseline,
        total,
    );
    let manifest_path = paths.run_dir.join("manifest.json");
    if let Err(error) = fs::write(&manifest_path, &manifest) {
        eprintln!("bench: manifest: {error}");
        return 2;
    }
    let manifest_sha = sha256_bytes(manifest.as_bytes());
    let _ = fs::write(
        paths.run_dir.join("manifest.sha256"),
        format!("{manifest_sha}\n"),
    );
    write_compile_options(&paths.run_dir, &db_path);

    let (completion_batch, completion_delay_ms, completion_max_batches) =
        completion_settings(&args);
    let (warmup_ns, measurement_ns) = (
        args.warmup_s.saturating_mul(1_000_000_000),
        args.duration_s.saturating_mul(1_000_000_000),
    );
    let window_count = args.warmup_s.saturating_add(args.duration_s) as usize;

    let samples_queue = BoundedQueue::new(args.sample_queue_capacity);
    let writer_handle = sample_writer(
        paths.run_dir.join("samples.csv"),
        paths.run_dir.join("completion-samples.csv"),
        samples_queue.clone(),
        window_count,
        warmup_ns,
        measurement_ns,
    );

    let reader_stop = Arc::new(AtomicBool::new(false));
    let reader_summary = Arc::new(Mutex::new(ReaderSummary::default()));
    let reader_handles: Vec<JoinHandle<()>> = (0..args.readers)
        .map(|index| {
            let path = db_path.clone();
            let stop = reader_stop.clone();
            let summary = reader_summary.clone();
            let hold = Duration::from_millis(args.reader_hold_ms);
            thread::spawn(move || reader_loop(index, path, hold, stop, summary))
        })
        .collect();

    let resource_stop = Arc::new(AtomicBool::new(false));
    let resource_handle = resource_sampler(
        db_path.clone(),
        Duration::from_millis(args.resource_interval_ms.max(10)),
        args.resource_detail_every.max(1),
        args.wal_meta_probe,
        resource_stop.clone(),
        paths.run_dir.join("resource-samples.csv"),
    );

    let admission_queue = BoundedQueue::new(args.queue_capacity);
    let producer_stop = Arc::new(AtomicBool::new(false));
    let producer_done = Arc::new(AtomicUsize::new(0));
    let process_cpu_start = cpu_seconds();
    let writer_cpu_start = thread_cpu_seconds();
    let start = Instant::now();
    let producer_handles: Vec<JoinHandle<f64>> = (0..args.producers)
        .map(|id| {
            let queue = admission_queue.clone();
            let stop = producer_stop.clone();
            let done = producer_done.clone();
            let args = Arc::new(args_clone(&args));
            let producers = args.producers;
            thread::spawn(move || {
                producer_loop(
                    id, args, workload, queue, start, total, stop, done, producers,
                )
            })
        })
        .collect();

    let mut counters = RunCounters::default();
    let mut completion = CompletionState::new(&args);
    let completion_enabled = completion.enabled();
    let mut next_maintenance = Instant::now() + Duration::from_millis(args.maintenance_interval_ms);
    let mut journal = journal;
    let mut fatal_written = false;

    loop {
        // Bound accepted-unsettled work. If completion is behind, stop
        // dequeuing admissions (producers block visibly on the bounded queue)
        // instead of growing an unbounded target vector. Nothing is dropped.
        let completion_pressure =
            completion_enabled && completion.outstanding() >= completion.max_outstanding;
        if completion_pressure && !admission_queue.is_empty() {
            counters.completion_backpressure_events += 1;
        }
        let popped = if completion_pressure {
            None
        } else {
            admission_queue.pop(Duration::from_millis(2))
        };
        if let Some(queued) = popped {
            process_admission(
                &mut journal,
                queued,
                start,
                &args,
                &mut counters,
                &mut completion,
                &samples_queue,
                warmup_ns,
                measurement_ns,
            );
        }

        if counters.fatal.is_some() {
            if !fatal_written {
                eprintln!("bench: fatal: {}", counters.fatal.as_deref().unwrap_or(""));
                fatal_written = true;
            }
            producer_stop.store(true, Ordering::SeqCst);
            admission_queue.close();
        }

        if completion_enabled {
            if !service_completions(
                &mut journal,
                &mut completion,
                &samples_queue,
                start,
                false,
                SettleRetryPolicy::from_args(&args),
                false,
                None,
                &mut counters,
            ) {
                producer_stop.store(true, Ordering::SeqCst);
                admission_queue.close();
            }
            let now = Instant::now();
            if args.reclaim && now >= next_maintenance {
                if !admission_queue.is_empty() {
                    counters.maintenance_admission_overlap_events += 1;
                }
                match journal.maintain_with_report() {
                    Ok(report) => {
                        let elapsed = report.total_ns.min(u64::MAX as u128) as u64;
                        counters.maintenance_calls += 1;
                        counters.maintenance_ns_total += elapsed;
                        counters.maintenance_ns_max = counters.maintenance_ns_max.max(elapsed);
                        counters.maintenance_reclaim_ns +=
                            report.reclaim_ns.min(u64::MAX as u128) as u64;
                        counters.maintenance_vacuum_ns +=
                            report.vacuum_ns.min(u64::MAX as u128) as u64;
                        if report.vacuum_ran {
                            counters.maintenance_vacuum_runs += 1;
                        }
                    }
                    Err(error) => {
                        counters.maintenance_errors += 1;
                        if counters.maintenance_errors <= 3 {
                            eprintln!("bench: maintain: {error:?}");
                        }
                    }
                }
                next_maintenance = now + Duration::from_millis(args.maintenance_interval_ms.max(1));
            }
        }

        let producers_finished = producer_done.load(Ordering::SeqCst) >= args.producers;
        if producers_finished && admission_queue.is_empty() {
            break;
        }
        if completion_pressure && admission_queue.is_empty() {
            std::thread::sleep(Duration::from_millis(1));
        }
        if admission_queue.is_empty() && !producers_finished {
            // pop already waits; this branch just prevents a tight loop.
        }
    }

    let writer_cpu_seconds_value = (thread_cpu_seconds() - writer_cpu_start).max(0.0);
    let measurement_end = start + Duration::from_nanos(warmup_ns.saturating_add(measurement_ns));

    let mut producer_cpu_seconds = 0.0;
    for producer in producer_handles {
        if let Ok(value) = producer.join() {
            producer_cpu_seconds += value;
        }
    }
    // Whatever was left after a fatal stop is counted, never silently dropped.
    while admission_queue.pop(Duration::from_millis(0)).is_some() {
        counters.queued_unprocessed += 1;
    }

    // Drain completions with a bound. A timeout is reported, not hidden.
    drain_completions(
        &mut journal,
        &mut completion,
        &samples_queue,
        start,
        &args,
        &mut counters,
    );
    let completion_backlog = completion.outstanding();
    let late_drain_s = Instant::now()
        .saturating_duration_since(measurement_end)
        .as_secs_f64();
    let pending_incomplete_end = match journal.pending_incomplete() {
        Ok(pending) => pending,
        Err(error) => {
            append_fatal(
                &mut counters,
                format!("pending_incomplete at close query failed: {error:?}"),
            );
            -1
        }
    };

    reader_stop.store(true, Ordering::SeqCst);
    for reader in reader_handles {
        let _ = reader.join();
    }
    resource_stop.store(true, Ordering::SeqCst);
    let (resources, resource_cpu_seconds) = resource_handle.join().unwrap_or_default();
    let readers = reader_summary.lock().expect("reader summary").clone();

    let stats = journal.stats().clone();
    let report = journal.open_report().clone();
    let runtime = journal.runtime().cloned();
    let checkpoint_runtime = journal.checkpoint_runtime();
    let checkpoint_stats = journal.checkpoint_stats();
    let checkpoint_events = journal.drain_checkpoint_events();
    let data_after = journal.storage_bytes();
    let close_report = match journal.close_with_report() {
        Ok(report) => Some(report),
        Err(error) => {
            let message = format!("{error:?}");
            eprintln!("bench: close failed: {message}");
            counters.fatal = Some(format!("journal close failed: {message}"));
            None
        }
    };
    let shutdown_ns = close_report
        .as_ref()
        .map(|report| report.shutdown_ns)
        .unwrap_or(0);

    samples_queue.close();
    let (analysis, sink_cpu_seconds) = match writer_handle.join() {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => {
            eprintln!("bench: sample writer: {error}");
            return 2;
        }
        Err(_) => {
            eprintln!("bench: sample writer panicked");
            return 2;
        }
    };

    write_checkpoint_events(&paths.run_dir, &checkpoint_events, start);
    let overlap = analyze_checkpoint_overlap(
        &paths.run_dir.join("samples.csv"),
        &paths.run_dir.join("checkpoint-events.csv"),
        window_count,
        warmup_ns,
        measurement_ns,
    );
    write_histograms(&paths.run_dir, &analysis, &overlap);

    let source_after = git_state(&repo);
    let source_hashes_after = source_hashes(&repo);
    let source_changed =
        source_before.digest != source_after.digest || source_hashes_after != source_before.hashes;
    if source_changed {
        counters.fatal = Some("source tree changed during the measured run".into());
    }

    let cpu_end = cpu_seconds();
    let cpu_total = (cpu_end - process_cpu_start).max(0.0);
    let cpu_partition_sum =
        writer_cpu_seconds_value + producer_cpu_seconds + sink_cpu_seconds + resource_cpu_seconds;
    let cpu_unattributed = (cpu_total - cpu_partition_sum).max(0.0);
    let io_after = proc_io();
    let wall_end_ms = now_ms();
    let elapsed = start.elapsed();
    let writer_core_utilization = if elapsed.as_secs_f64() > 0.0 {
        writer_cpu_seconds_value / elapsed.as_secs_f64()
    } else {
        0.0
    };
    let (slip_p50, slip_p95, slip_p99) = (
        analysis.slip.percentile(0.50),
        analysis.slip.percentile(0.95),
        analysis.slip.percentile(0.99),
    );

    let accepted_p50 = analysis.accepted.percentile(0.50);
    let accepted_p95 = analysis.accepted.percentile(0.95);
    let accepted_p99 = analysis.accepted.percentile(0.99);
    let duplicate_p50 = analysis.duplicate.percentile(0.50);
    let duplicate_p95 = analysis.duplicate.percentile(0.95);
    let duplicate_p99 = analysis.duplicate.percentile(0.99);
    let rejected_p50 = analysis.rejected.percentile(0.50);
    let rejected_p95 = analysis.rejected.percentile(0.95);
    let rejected_p99 = analysis.rejected.percentile(0.99);
    let completion_p50 = analysis.completion_published.percentile(0.50);
    let completion_p95 = analysis.completion_published.percentile(0.95);
    let completion_p99 = analysis.completion_published.percentile(0.99);
    let persisted_p50 = analysis.completion_persisted.percentile(0.50);
    let persisted_p95 = analysis.completion_persisted.percentile(0.95);
    let persisted_p99 = analysis.completion_persisted.percentile(0.99);

    let cohort_offered = analysis.counts.accepted_measured
        + analysis.counts.duplicate_measured
        + analysis.counts.rejected_measured;
    let cohort_completed = analysis.counts.accepted_measured;
    let resolved_cohort = analysis.counts.accepted_measured + analysis.counts.duplicate_measured;
    let cohort_ratio = if cohort_offered == 0 {
        0.0
    } else {
        resolved_cohort as f64 / cohort_offered as f64
    };
    let new_admit_ratio = if cohort_offered == 0 {
        0.0
    } else {
        cohort_completed as f64 / cohort_offered as f64
    };
    let resolved_ratio = cohort_ratio;
    let measurement_start_s = args.warmup_s as usize;
    let measurement_windows = args.duration_s as usize;
    let mut measurement_windows_present = 0u64;
    for second in measurement_start_s..measurement_start_s.saturating_add(measurement_windows) {
        if analysis
            .windows
            .get(second)
            .map(|window| window.offered > 0)
            .unwrap_or(false)
        {
            measurement_windows_present += 1;
        }
    }
    let missing_windows = (measurement_windows as u64).saturating_sub(measurement_windows_present);
    let wall_window_s = args.duration_s.max(1) as f64;
    let wall_throughput = analysis.counts.accepted_finished_in_window as f64 / wall_window_s;
    let cohort_throughput = cohort_completed as f64 / wall_window_s;
    let offered_rate = cohort_offered as f64 / wall_window_s;
    let baseline_per_msg = if baseline.messages == 0 {
        0.0
    } else {
        baseline.cpu_seconds / baseline.messages as f64
    };
    let writer_cpu_estimate = writer_cpu_seconds_value;
    // The expectation flag is an instruction, not evidence. Only observed
    // typed capacity rejections count, and this evidence is needed before the
    // exploratory exit path can be decided.
    let capacity_evidence = capacity_observed(
        analysis.counts.rejected_by_reason[REASON_STORAGE_CAP as usize],
        analysis.counts.rejected_by_reason[REASON_IDENTITY_CAP as usize],
        stats.storage_cap,
        stats.identity_cap,
    );

    let mut violations: Vec<String> = Vec::new();
    if let Some(fatal) = &counters.fatal {
        violations.push(fatal.clone());
    }
    if args.expect_capacity_rejection {
        if !capacity_evidence {
            violations.push(
                "expected capacity rejection was requested but no typed capacity rejection was observed"
                    .into(),
            );
        }
        if pending_incomplete_end != 0 {
            violations.push(format!(
                "expected capacity run ended with {pending_incomplete_end} unsettled items"
            ));
        }
    }
    if counters.sink_errors > 0 {
        violations.push(format!("{} sample-sink errors", counters.sink_errors));
    }
    if counters.maintenance_errors > 0 {
        violations.push(format!(
            "{} maintenance errors (last errors are in resource/maintenance counters)",
            counters.maintenance_errors
        ));
    }
    if stats.ambiguous_commits > 0 {
        violations.push(format!(
            "{} ambiguous commits were reported",
            stats.ambiguous_commits
        ));
    }
    if completion_enabled && pending_incomplete_end != 0 {
        violations.push(format!(
            "pending_incomplete at close was {pending_incomplete_end}"
        ));
    }
    if completion_backlog > 0 {
        violations.push(format!("{completion_backlog} completion targets remained"));
    }
    if counters.queued_unprocessed > 0 {
        violations.push(format!(
            "{} admitted-to-queue requests were not processed",
            counters.queued_unprocessed
        ));
    }
    if counters.completion_errors_snapshot(&analysis) > 0 {
        violations.push(format!(
            "{} completion records had an error status",
            counters.completion_errors_snapshot(&analysis)
        ));
    }
    if source_changed && counters.fatal.is_none() {
        violations.push("source tree changed during the measured run".into());
    }
    if stats.admits as i64 != analysis.counts.accepted as i64 {
        violations.push(format!(
            "journal admits {} != observed acceptances {}",
            stats.admits, analysis.counts.accepted
        ));
    }
    if stats.duplicates as i64 != analysis.counts.duplicate as i64 {
        violations.push(format!(
            "journal duplicates {} != observed duplicates {}",
            stats.duplicates, analysis.counts.duplicate
        ));
    }
    if report.corrupt_pending != 0 {
        violations.push(format!(
            "{} un-published pending rows lost their envelope at open",
            report.corrupt_pending
        ));
    }
    if readers.errors > 0 {
        violations.push(format!("{} reader errors", readers.errors));
    }
    if resources.errors > 0 {
        violations.push(format!("{} resource-sampler errors", resources.errors));
    }
    if checkpoint_stats.event_ring_dropped > 0 {
        violations.push(format!(
            "{} checkpoint events were dropped by the bounded ring",
            checkpoint_stats.event_ring_dropped
        ));
    }
    if checkpoint_stats.error_passes > 0 {
        violations.push(format!(
            "{} checkpoint passes returned an error",
            checkpoint_stats.error_passes
        ));
    }

    let hard_backlog_bytes = args.hard_backlog_mb.saturating_mul(1024 * 1024);
    let overshoot_bytes = args.overshoot_mb.saturating_mul(1024 * 1024);
    let backlog_allowed = hard_backlog_bytes.saturating_add(overshoot_bytes);
    let sqlite_version_number = runtime
        .as_ref()
        .map(|runtime| runtime.sqlite_version_number as u64)
        .unwrap_or(0);
    let overlap_margin_ok = input_overlap_margin(
        overlap.during.percentile(0.99),
        overlap.outside.percentile(0.99),
    );
    let checkpoint_coverage_status = if overlap.during_count >= 1_000 {
        "pass"
    } else {
        "incomplete"
    };
    let close_checkpoint_max_wal_bytes = close_report
        .as_ref()
        .map(|report| report.checkpoint.max_wal_bytes)
        .unwrap_or(0);
    let close_final_checkpoint_error = close_report
        .as_ref()
        .and_then(|report| report.final_checkpoint.as_ref())
        .and_then(|report| report.error.clone());
    let close_checkpoint_join_panic = close_report
        .as_ref()
        .and_then(|report| report.checkpoint.last_join_panic.clone());
    let m18_frozen = m18_frozen_required_config(&args, prereg.as_ref());
    let m18_ceiling_bytes = m18_policy_ceiling_bytes();
    let m18_peak_bytes = m18_physical_peak(
        resources.wal_peak,
        checkpoint_stats.max_wal_bytes,
        close_checkpoint_max_wal_bytes,
    );
    // Prefer measured-window typed rejection counts. Whole-run core counters
    // are reported separately and are not mixed into this measured label.
    let m18_storage_cap_rejects_measured =
        analysis.counts.rejected_by_reason_measured[REASON_STORAGE_CAP as usize];
    let m18_wal_pressure_rejects_measured =
        analysis.counts.rejected_by_reason_measured[REASON_WAL_PRESSURE as usize];
    let mut gates = vec![
        gate_ge(
            "bundled_sqlite_version_number_min",
            "mandatory",
            3_051_003,
            sqlite_version_number,
            true,
        ),
        gate("accepted_p50_ns", "provisional", GATE_P50_NS, accepted_p50),
        gate("accepted_p95_ns", "provisional", GATE_P95_NS, accepted_p95),
        gate("accepted_p99_ns", "provisional", GATE_P99_NS, accepted_p99),
        Gate {
            name: "checkpoint_cohort_min_samples",
            class: "mandatory",
            threshold: 1_000,
            actual: overlap.during_count,
            status: checkpoint_coverage_status,
            blocks_phase_d: false,
        },
        gate_zero(
            "missing_measurement_windows",
            "mandatory",
            missing_windows,
            true,
        ),
        gate_zero(
            "harness_rss_over_256mib",
            "mandatory",
            u64::from(rss_kb() > 262_144),
            true,
        ),
        gate_zero(
            "zero_oracle_and_protocol_violations",
            "mandatory",
            violations.len() as u64,
            true,
        ),
        gate_zero(
            "restart_on_soft",
            "mandatory",
            overlap.restart_on_soft,
            true,
        ),
        gate_zero(
            "truncate_during_load",
            "mandatory",
            overlap.truncate_during_load,
            true,
        ),
        gate_le(
            "max_checkpoint_backlog_bytes",
            "mandatory",
            backlog_allowed,
            overlap
                .max_backlog_bytes
                .max(checkpoint_stats.max_backlog_bytes),
            true,
        ),
        gate_le(
            "max_full_escalations_per_10s",
            "mandatory",
            1,
            overlap.max_full_per_10s,
            true,
        ),
        // M-18 sub-checks. Each is reported separately so a green WAL ceiling
        // cannot hide a missing restart, a reset-stall cohort, or a typed
        // rejection in the required balanced cell.
        Gate {
            name: "m18_frozen_required_config",
            class: "mandatory",
            threshold: 1,
            actual: u64::from(m18_frozen),
            status: if m18_frozen { "pass" } else { "incomplete" },
            blocks_phase_d: true,
        },
        Gate {
            name: "m18_physical_wal_peak_bytes",
            class: "mandatory",
            threshold: m18_ceiling_bytes,
            actual: m18_peak_bytes,
            status: m18_physical_status(m18_peak_bytes, m18_ceiling_bytes),
            blocks_phase_d: true,
        },
        Gate {
            name: "m18_successful_restarts",
            class: "mandatory",
            threshold: 1,
            actual: checkpoint_stats.reset_ok,
            status: m18_restart_status(
                m18_frozen,
                checkpoint_stats.reset_attempts,
                checkpoint_stats.reset_ok,
            ),
            blocks_phase_d: true,
        },
        Gate {
            name: "m18_healthy_typed_rejects_measured_window",
            class: "mandatory",
            threshold: 0,
            actual: m18_storage_cap_rejects_measured
                .saturating_add(m18_wal_pressure_rejects_measured),
            status: m18_typed_reject_status(
                m18_frozen,
                m18_storage_cap_rejects_measured,
                m18_wal_pressure_rejects_measured,
            ),
            blocks_phase_d: true,
        },
        Gate {
            name: "m18_reset_latency_reported",
            class: "mandatory",
            threshold: 1,
            actual: overlap.restart_latency_count,
            status: m18_reset_latency_status(m18_frozen, overlap.restart_latency_count),
            blocks_phase_d: true,
        },
        // `frames_appended` is an observational estimate, not an exact
        // logical-WAL-byte count. Missing exact evidence is an incomplete
        // mandatory proof, not a pass. The estimate is emitted separately in
        // the summary and is never used to pass the count gate.
        Gate {
            name: "m18_reset_count_bound_exact_evidence",
            class: "mandatory",
            threshold: 0,
            actual: 0,
            status: "incomplete",
            blocks_phase_d: true,
        },
        Gate {
            name: "m16_reserve_cost_proof",
            class: "mandatory",
            threshold: 0,
            actual: if prereg
                .as_ref()
                .map(|prereg| prereg.m16_reserve_cost_proof)
                .unwrap_or(false)
            {
                0
            } else {
                1
            },
            status: if prereg
                .as_ref()
                .map(|prereg| prereg.m16_reserve_cost_proof)
                .unwrap_or(false)
            {
                "pass"
            } else {
                "incomplete"
            },
            blocks_phase_d: true,
        },
        Gate {
            name: "shutdown_wait_ns",
            class: "mandatory",
            threshold: 500_000_000,
            actual: shutdown_ns.min(u64::MAX as u128) as u64,
            status: if shutdown_ns <= 500_000_000 {
                "incomplete"
            } else {
                "fail"
            },
            blocks_phase_d: true,
        },
        gate_zero(
            "free_below_safety_floor_samples",
            "mandatory",
            resources.free_below_floor_samples,
            true,
        ),
        Gate {
            name: "accepted_work_settled_under_capacity_pressure",
            class: if args.expect_capacity_rejection {
                "mandatory"
            } else {
                "companion"
            },
            threshold: 0,
            actual: if args.expect_capacity_rejection {
                u64::from(!(capacity_evidence && pending_incomplete_end == 0))
            } else {
                0
            },
            status: capacity_settlement_status(
                args.expect_capacity_rejection,
                capacity_evidence,
                pending_incomplete_end,
            ),
            blocks_phase_d: args.expect_capacity_rejection,
        },
        Gate {
            name: "maintenance_cohorts_reported",
            class: "mandatory",
            threshold: 0,
            actual: if counters.maintenance_calls > 0 || !args.reclaim {
                0
            } else {
                1
            },
            status: if !args.reclaim { "pass" } else { "incomplete" },
            blocks_phase_d: false,
        },
        Gate {
            name: "storage_cap_path_exercised",
            class: if args.expect_capacity_rejection {
                "mandatory"
            } else {
                "companion"
            },
            threshold: 0,
            actual: if capacity_evidence { 0 } else { 1 },
            status: capacity_path_status(args.expect_capacity_rejection, capacity_evidence),
            blocks_phase_d: args.expect_capacity_rejection,
        },
        // Provisional P-02/P-03/P-08. A miss is reported; P-01 is the only
        // material latency family the lead designated as Phase-D blocking.
        Gate {
            name: "checkpoint_overlap_p99_within_outside_plus_1ms",
            class: "provisional",
            threshold: 1_000_000,
            actual: if overlap_margin_ok { 0 } else { 1 },
            status: if overlap_margin_ok { "pass" } else { "fail" },
            blocks_phase_d: false,
        },
        gate_le(
            "worst_1s_window_p99_ns",
            "provisional",
            2_000_000,
            overlap.worst_window_p99_ns,
            false,
        ),
        gate_le(
            "max_accepted_sample_ns",
            "provisional",
            20_000_000,
            analysis.accepted.max,
            false,
        ),
        gate_ge(
            "resolved_ratio_basis_points",
            "provisional",
            995,
            (resolved_ratio * 1000.0).round() as u64,
            false,
        ),
        gate_le(
            "schedule_slip_p99_ns",
            "provisional",
            1_000_000,
            slip_p99,
            false,
        ),
        gate_le(
            "late_drain_s",
            "provisional",
            5,
            late_drain_s.ceil() as u64,
            false,
        ),
        gate_le(
            "wal_high_water_bytes",
            "provisional",
            268_435_456,
            m18_peak_bytes,
            false,
        ),
        gate_le(
            "unsettled_charge_bytes_peak",
            "provisional",
            67_108_864,
            resources.unsettled_charge_peak,
            false,
        ),
        gate_le(
            "retained_envelope_bytes_peak",
            "provisional",
            67_108_864,
            resources.payload_peak,
            false,
        ),
        gate_le(
            "writer_core_utilization_milli",
            "provisional",
            500,
            (writer_core_utilization * 1000.0).round() as u64,
            false,
        ),
        gate_le(
            "writer_microseconds_per_accepted",
            "provisional",
            300,
            if analysis.counts.accepted == 0 {
                0
            } else {
                (writer_cpu_seconds_value * 1e6 / analysis.counts.accepted as f64).round() as u64
            },
            false,
        ),
    ];
    // P-01 is a material family: a miss blocks Phase D even while the target
    // remains owner-unapproved. That is reporting, not relaxing or promoting it.
    for gate in &mut gates {
        if matches!(
            gate.name,
            "accepted_p50_ns" | "accepted_p95_ns" | "accepted_p99_ns"
        ) {
            gate.blocks_phase_d = true;
        }
    }
    let mandatory_fail = gates
        .iter()
        .any(|gate| gate.class == "mandatory" && gate.status == "fail");
    let mandatory_incomplete = gates.iter().any(|gate| {
        gate.class == "mandatory"
            && gate.status == "incomplete"
            && gate.name != "checkpoint_cohort_min_samples"
    });
    let checkpoint_cohort_incomplete = gates
        .iter()
        .any(|gate| gate.name == "checkpoint_cohort_min_samples" && gate.status == "incomplete");
    let provisional_material_fail = gates
        .iter()
        .any(|gate| gate.class == "provisional" && gate.blocks_phase_d && gate.status == "fail");
    let provisional_fail = gates
        .iter()
        .any(|gate| gate.class == "provisional" && gate.status == "fail");
    let mut status = if !args.acceptance {
        "exploratory"
    } else if !violations.is_empty() || mandatory_fail {
        "fail_mandatory"
    } else if mandatory_incomplete || manifest_sha.is_empty() || runtime.is_none() {
        "incomplete_measurement"
    } else if provisional_material_fail {
        "fail_provisional"
    } else if provisional_fail {
        "provisional_miss"
    } else if checkpoint_cohort_incomplete {
        "pass_with_incomplete_cohort"
    } else if prereg
        .as_ref()
        .map(|prereg| prereg.performance_targets_approved)
        .unwrap_or(false)
    {
        "pass"
    } else {
        "pass_pending_owner"
    };
    if args.acceptance && status == "pass" && args.duration_s < REQUIRED_DURATION_S {
        status = "incomplete_measurement";
    }
    let exit_code = match status {
        "pass" | "pass_pending_owner" | "pass_with_incomplete_cohort" => 0,
        "exploratory" => {
            if violations.is_empty() {
                0
            } else {
                1
            }
        }
        "incomplete_measurement" => 2,
        _ => 1,
    };

    let summary = summary_json(&SummaryInput {
        args: &args,
        paths: &paths,
        status,
        manifest_sha: &manifest_sha,
        prereg: prereg.as_ref(),
        source_commit: &source_before.commit,
        source_clean: source_before.clean && !source_changed,
        fixture_digest: &fixture.digest_hex,
        fixture_count: fixture.count,
        fixture_streams: fixture.distinct_streams,
        fixture_duplicates: fixture.duplicate_requests,
        size_counts: &fixture.size_counts,
        completion_batch,
        completion_delay_ms,
        completion_max_batches,
        completion_backlog,
        pending_incomplete_end,
        stats: &stats,
        report: &report,
        runtime: runtime.as_ref(),
        checkpoint_runtime: checkpoint_runtime.as_ref(),
        checkpoint: &checkpoint_stats,
        close_checkpoint_max_wal_bytes,
        close_report_available: close_report.is_some(),
        close_final_checkpoint_error: close_final_checkpoint_error.as_deref(),
        close_checkpoint_join_panic: close_checkpoint_join_panic.as_deref(),
        analysis: &analysis,
        overlap: &overlap,
        resources: &resources,
        readers: &readers,
        counters: &counters,
        baseline: &baseline,
        cpu_total,
        writer_cpu_estimate,
        writer_cpu: writer_cpu_seconds_value,
        producer_cpu: producer_cpu_seconds,
        sink_cpu: sink_cpu_seconds,
        resource_cpu: resource_cpu_seconds,
        cpu_unattributed,
        producer_baseline_per_msg: baseline_per_msg,
        resolved_cohort,
        new_admit_ratio,
        resolved_ratio,
        missing_windows,
        measurement_windows_present,
        harness_rss_kib: rss_kb(),
        late_drain_s,
        shutdown_ns,
        writer_core_utilization,
        admission_queue_peak: admission_queue.peak() as u64,
        sample_queue_peak: samples_queue.peak() as u64,
        io_after,
        data_after,
        elapsed_s: elapsed.as_secs_f64(),
        wall_start_ms: manifest_wall_start(&manifest),
        wall_end_ms,
        accepted_p50,
        accepted_p95,
        accepted_p99,
        duplicate_p50,
        duplicate_p95,
        duplicate_p99,
        rejected_p50,
        rejected_p95,
        rejected_p99,
        completion_p50,
        completion_p95,
        completion_p99,
        persisted_p50,
        persisted_p95,
        persisted_p99,
        cohort_offered,
        cohort_completed,
        cohort_ratio,
        cohort_throughput,
        wall_throughput,
        offered_rate,
        slip_p50,
        slip_p95,
        slip_p99,
        gates: &gates,
        violations: &violations,
    });
    if let Err(error) = fs::write(paths.run_dir.join("summary.json"), &summary) {
        eprintln!("bench: summary: {error}");
        return 2;
    }
    if let Err(error) = fs::write(
        paths.run_dir.join("gate-report.json"),
        gates_json(&gates, status),
    ) {
        eprintln!("bench: gate report: {error}");
        return 2;
    }
    println!("{summary}");
    eprintln!(
        "bench: status={status} run_dir={} gates={} violations={}",
        paths.run_dir.display(),
        gates
            .iter()
            .map(|gate| format!("{}={}", gate.name, gate.status))
            .collect::<Vec<_>>()
            .join(","),
        violations.len()
    );
    exit_code
}

fn process_admission(
    journal: &mut Journal,
    queued: QueuedAdmission,
    start: Instant,
    args: &Args,
    counters: &mut RunCounters,
    completion: &mut CompletionState,
    sink: &Arc<BoundedQueue<SinkRecord>>,
    warmup_ns: u64,
    measurement_ns: u64,
) {
    let dequeue = Instant::now();
    let queue_wait_ns = (dequeue
        .checked_duration_since(start)
        .unwrap_or_default()
        .as_nanos()
        .min(u64::MAX as u128) as u64)
        .saturating_sub(queued.enqueue_offset_ns);
    let begin = Instant::now();
    let mut attempt = 0u32;
    let mut retry_ns = 0u64;
    let mut retry_count = 0u64;
    let (outcome, reason, admission) = loop {
        match journal.admit(queued.request.clone()) {
            Ok(AdmitOutcome::Accepted(admission)) => {
                counters.accepted += 1;
                break (OUT_ACCEPTED, REASON_NONE, Some(admission));
            }
            Ok(AdmitOutcome::Duplicate(admission)) => {
                counters.duplicate += 1;
                break (OUT_DUPLICATE, REASON_NONE, Some(admission));
            }
            Err(JournalError::Busy) if attempt < args.busy_retries => {
                counters.busy_retries += 1;
                retry_count += 1;
                attempt += 1;
                let retry_started = Instant::now();
                sleep_retry(attempt);
                retry_ns += retry_started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
            }
            Err(error) => {
                let reason = match &error {
                    JournalError::Busy => REASON_BUSY_EXHAUSTED,
                    JournalError::StoragePressure { .. } => REASON_STORAGE_PRESSURE,
                    JournalError::BacklogPressure { .. } => REASON_BACKLOG_PRESSURE,
                    JournalError::WalPressure { .. } => REASON_WAL_PRESSURE,
                    JournalError::BacklogUnknown { .. } => REASON_STORAGE_UNKNOWN,
                    JournalError::StorageCap { .. }
                    | JournalError::DiskFull(_)
                    | JournalError::ResourceCap { .. } => REASON_STORAGE_CAP,
                    JournalError::StorageStat { .. } | JournalError::StorageIo(_) => {
                        REASON_STORAGE_UNKNOWN
                    }
                    JournalError::IdentityCap { .. } => REASON_IDENTITY_CAP,
                    JournalError::Conflict { .. } => REASON_CONFLICT,
                    JournalError::InvalidInput(_) => REASON_INVALID_INPUT,
                    JournalError::AmbiguousCommit(_) => REASON_AMBIGUOUS,
                    JournalError::Io(_) | JournalError::Corrupt(_) => REASON_IO,
                    _ => REASON_OTHER,
                };
                counters.rejected += 1;
                counters.rejected_by_reason[reason as usize] += 1;
                if matches!(
                    error,
                    JournalError::InvalidInput(_)
                        | JournalError::AmbiguousCommit(_)
                        | JournalError::Corrupt(_)
                        | JournalError::Io(_)
                        | JournalError::Closed
                ) {
                    counters.fatal = Some(format!("admission failed: {error:?}"));
                }
                break (OUT_REJECTED, reason, None);
            }
        }
    };
    let finish = Instant::now();
    counters.attempted += 1;
    if let Some(admission) = &admission {
        let status = if outcome == OUT_DUPLICATE {
            journal
                .lookup_admission(admission.admission_seq)
                .ok()
                .flatten()
                .map(|lookup| lookup.status)
                .unwrap_or(1)
        } else {
            1
        };
        completion.schedule_for_status(admission, finish, status);
    }
    let intended = start + Duration::from_nanos(queued.intended_offset_ns);
    let finish_offset = finish
        .checked_duration_since(start)
        .unwrap_or_default()
        .as_nanos()
        .min(u64::MAX as u128) as u64;
    let begin_offset = begin
        .checked_duration_since(start)
        .unwrap_or_default()
        .as_nanos()
        .min(u64::MAX as u128) as u64;
    let latency = finish.saturating_duration_since(intended);
    let intended_window = queued.intended_offset_ns >= warmup_ns
        && queued.intended_offset_ns < warmup_ns.saturating_add(measurement_ns);
    let sample = AdmissionSample {
        index: queued.index,
        outcome,
        reason,
        size: queued.request.content.len() as u64,
        intended_offset_ns: queued.intended_offset_ns,
        enqueue_offset_ns: queued.enqueue_offset_ns,
        begin_offset_ns: begin_offset,
        finish_offset_ns: finish_offset,
        enqueue_wait_ns: queued.enqueue_wait_ns,
        queue_wait_ns,
        retry_ns,
        retry_count,
        admit_ns: finish
            .saturating_duration_since(begin)
            .as_nanos()
            .min(u64::MAX as u128) as u64,
        latency_ns: latency.as_nanos().min(u64::MAX as u128) as u64,
        admission_seq: admission
            .as_ref()
            .map(|admission| admission.admission_seq)
            .unwrap_or(0),
        stream_seq: admission
            .as_ref()
            .map(|admission| admission.stream_seq)
            .unwrap_or(0),
        server: admission
            .as_ref()
            .map(|admission| admission.server_message_id)
            .unwrap_or([0; 16]),
        intended_window,
    };
    let enqueued = Instant::now();
    match sink.push(SinkRecord::Admission(sample)) {
        Ok(waited) => {
            counters.sink_blocked_ns += waited.as_nanos() as u64;
            if waited > Duration::from_micros(100) {
                counters.sink_blocked_events += 1;
            }
        }
        Err(_) => {
            counters.sink_errors += 1;
            counters.fatal = Some("sample sink closed".into());
        }
    }
    let _ = enqueued;
}

impl RunCounters {
    fn completion_errors_snapshot(&self, analysis: &Analysis) -> u64 {
        analysis.counts.completion_errors
    }
}

// ---------------------------------------------------------------------------
// checkpoint overlap analysis
// ---------------------------------------------------------------------------

#[derive(Default)]
struct CheckpointBucket {
    id: u64,
    mode: String,
    duration_ns: u64,
    busy: i64,
    log_frames: i64,
    done_frames: i64,
    backlog_bytes: u64,
    backlog_frames: i64,
    physical_after: u64,
    stalled: bool,
    escalated: bool,
    reset_attempts: u32,
    count: u64,
    hist: LogHist,
}

#[derive(Default)]
struct CheckpointOverlap {
    during: LogHist,
    outside: LogHist,
    during_count: u64,
    outside_count: u64,
    per_checkpoint: Vec<CheckpointBucket>,
    per_second_during: Vec<(u64, u64, u64)>, // second, max_ns, count
    execution: LogHist,
    execution_count: u64,
    /// Duration of checkpoint passes that attempted at least one reset,
    /// including escalated attempts and busy failures. This is the M-18
    /// reset-stall cohort.
    restart_latency: LogHist,
    restart_latency_count: u64,
    max_backlog_bytes: u64,
    restart_on_soft: u64,
    truncate_during_load: u64,
    full_escalations: u64,
    max_full_per_10s: u64,
    stalled_passes: u64,
    soft_triggered: u64,
    hard_triggered: u64,
    physical_soft_alarms: u64,
    physical_hard_alarms: u64,
    truncate_events: u64,
    max_single_window_p99_ns: u64,
    worst_window_p99_ns: u64,
    worst_window_second: u64,
}

fn analyze_checkpoint_overlap(
    samples_path: &Path,
    events_path: &Path,
    window_count: usize,
    warmup_ns: u64,
    measurement_ns: u64,
) -> CheckpointOverlap {
    let mut overlap = CheckpointOverlap {
        during: LogHist::new(1_024),
        outside: LogHist::new(1_024),
        execution: LogHist::new(1_024),
        per_second_during: (0..window_count as u64).map(|s| (s, 0, 0)).collect(),
        ..Default::default()
    };
    let mut events: Vec<CheckpointEventRow> = Vec::new();
    if let Ok(file) = File::open(events_path) {
        let mut lines = BufReader::new(file).lines();
        let _ = lines.next();
        for line in lines.map_while(Result::ok) {
            let fields: Vec<&str> = line.split(',').collect();
            if fields.len() < 25 {
                continue;
            }
            let row = CheckpointEventRow {
                start_ns: fields[0].parse().unwrap_or(0),
                duration_ns: fields[1].parse().unwrap_or(0),
                mode: fields[2].to_string(),
                attempts: fields[3].parse().unwrap_or(0),
                busy: fields[4].parse().unwrap_or(0),
                log_frames: fields[5].parse().unwrap_or(0),
                done_frames: fields[6].parse().unwrap_or(0),
                backlog_frames: fields[7].parse().unwrap_or(0),
                backlog_bytes: fields[8].parse().unwrap_or(0),
                stalled: fields[9] != "0",
                escalated: fields[10] != "0",
                soft_triggered: fields[11] != "0",
                hard_triggered: fields[12] != "0",
                physical_soft_alarm: fields[13] != "0",
                physical_hard_alarm: fields[14] != "0",
                idle: fields[15] != "0",
                wal_after: fields[20].parse().unwrap_or(0),
                error: fields[24].to_string(),
                reset_attempts: fields
                    .get(25)
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0),
            };
            overlap.max_backlog_bytes = overlap.max_backlog_bytes.max(row.backlog_bytes);
            if row.stalled {
                overlap.stalled_passes += 1;
            }
            if row.soft_triggered {
                overlap.soft_triggered += 1;
            }
            if row.hard_triggered {
                overlap.hard_triggered += 1;
            }
            if row.physical_soft_alarm {
                overlap.physical_soft_alarms += 1;
            }
            if row.physical_hard_alarm {
                overlap.physical_hard_alarms += 1;
            }
            if row.escalated {
                overlap.full_escalations += 1;
            }
            if row.mode == "restart" && row.soft_triggered {
                overlap.restart_on_soft += 1;
            }
            if row.mode == "truncate" && !row.idle {
                overlap.truncate_during_load += 1;
            }
            if row.mode == "truncate" {
                overlap.truncate_events += 1;
            }
            if row.idle {
                continue;
            }
            overlap.execution.add(row.duration_ns);
            overlap.execution_count += 1;
            events.push(row);
        }
    }
    // FULL escalations are bounded to one per 10 s. Compute the worst 10 s
    // bucket without retaining every event per sample.
    let mut escalation_times: Vec<u64> = events
        .iter()
        .enumerate()
        .filter(|(_, event)| event.escalated)
        .map(|(_, event)| event.start_ns)
        .collect();
    escalation_times.sort_unstable();
    let mut left = 0usize;
    for right in 0..escalation_times.len() {
        while escalation_times[right].saturating_sub(escalation_times[left]) > 10_000_000_000 {
            left += 1;
        }
        overlap.max_full_per_10s = overlap.max_full_per_10s.max((right - left + 1) as u64);
    }

    let mut intervals: Vec<(u64, u64, u64)> = events
        .iter()
        .enumerate()
        .map(|(id, event)| {
            (
                event.start_ns,
                event.start_ns.saturating_add(event.duration_ns),
                id as u64,
            )
        })
        .collect();
    intervals.sort_by_key(|interval| interval.0);
    let mut prefix_max_end = Vec::with_capacity(intervals.len());
    let mut max_end = 0u64;
    for interval in &intervals {
        max_end = max_end.max(interval.1);
        prefix_max_end.push(max_end);
    }
    overlap.per_checkpoint = events
        .iter()
        .enumerate()
        .map(|(id, event)| CheckpointBucket {
            id: id as u64,
            mode: event.mode.clone(),
            duration_ns: event.duration_ns,
            busy: event.busy,
            log_frames: event.log_frames,
            done_frames: event.done_frames,
            backlog_bytes: event.backlog_bytes,
            backlog_frames: event.backlog_frames,
            physical_after: event.wal_after,
            stalled: event.stalled,
            escalated: event.escalated,
            reset_attempts: event.reset_attempts,
            count: 0,
            hist: LogHist::new(96),
        })
        .collect();
    overlap.restart_latency = LogHist::new(256);
    for bucket in &overlap.per_checkpoint {
        // A reset attempt can be escalated to FULL or TRUNCATE; the final mode
        // alone would hide that stall. Count any pass that attempted a reset.
        if bucket.reset_attempts > 0 {
            overlap.restart_latency.add(bucket.duration_ns);
            overlap.restart_latency_count += 1;
        }
    }

    let end_window = warmup_ns.saturating_add(measurement_ns);
    let mut per_second_during: Vec<LogHist> = (0..window_count).map(|_| LogHist::new(96)).collect();
    let mut per_second_accepted: Vec<LogHist> =
        (0..window_count).map(|_| LogHist::new(96)).collect();
    if let Ok(file) = File::open(samples_path) {
        let mut lines = BufReader::new(file).lines();
        let _ = lines.next();
        for line in lines.map_while(Result::ok) {
            let fields: Vec<&str> = line.split(',').collect();
            if fields.len() < 18 {
                continue;
            }
            let outcome: u8 = fields[1].parse().unwrap_or(0);
            let intended_window: u8 = fields[17].parse().unwrap_or(0);
            if outcome != OUT_ACCEPTED || intended_window != 1 {
                continue;
            }
            let begin: u64 = fields[6].parse().unwrap_or(0);
            let finish: u64 = fields[7].parse().unwrap_or(0);
            let latency: u64 = fields[13].parse().unwrap_or(0);
            if finish > end_window.saturating_add(60_000_000_000) {
                continue;
            }
            let intended_second = (fields[4].parse::<u64>().unwrap_or(0) / 1_000_000_000) as usize;
            if let Some(hist) = per_second_accepted.get_mut(intended_second) {
                hist.add(latency);
            }
            let hi = intervals.partition_point(|interval| interval.0 < finish);
            let mut touched = 0u64;
            let mut index = hi;
            while index > 0 {
                index -= 1;
                if prefix_max_end[index] <= begin {
                    break;
                }
                let interval = intervals[index];
                if interval.1 > begin {
                    touched += 1;
                    let entry = &mut overlap.per_checkpoint[interval.2 as usize];
                    entry.count += 1;
                    entry.hist.add(latency);
                    let second = (finish / 1_000_000_000) as usize;
                    if let Some(hist) = per_second_during.get_mut(second) {
                        hist.add(latency);
                        let stats = &mut overlap.per_second_during[second];
                        stats.1 = stats.1.max(latency);
                        stats.2 += 1;
                    }
                }
            }
            if touched > 0 {
                overlap.during.add(latency);
                overlap.during_count += 1;
            } else {
                overlap.outside.add(latency);
                overlap.outside_count += 1;
            }
        }
    }
    // The worst measured 1 s window (intended cohort), including empty windows
    // so a silent gap cannot become a zero.
    let measurement_start_s = (warmup_ns / 1_000_000_000) as usize;
    let measurement_windows = (measurement_ns / 1_000_000_000) as usize;
    for second in measurement_start_s..measurement_start_s.saturating_add(measurement_windows) {
        if let Some(hist) = per_second_accepted.get(second) {
            let p99 = hist.percentile(0.99);
            if p99 > overlap.worst_window_p99_ns {
                overlap.worst_window_p99_ns = p99;
                overlap.worst_window_second = second as u64;
            }
            overlap.max_single_window_p99_ns = overlap.max_single_window_p99_ns.max(p99);
        }
    }
    overlap
        .per_second_during
        .retain(|(_, max, count)| *count > 0 && *max > 0);
    overlap
}

#[derive(Clone)]
struct CheckpointEventRow {
    start_ns: u64,
    duration_ns: u64,
    mode: String,
    attempts: u32,
    busy: i64,
    log_frames: i64,
    done_frames: i64,
    backlog_frames: i64,
    backlog_bytes: u64,
    stalled: bool,
    escalated: bool,
    soft_triggered: bool,
    hard_triggered: bool,
    physical_soft_alarm: bool,
    physical_hard_alarm: bool,
    idle: bool,
    wal_after: u64,
    error: String,
    reset_attempts: u32,
}

// ---------------------------------------------------------------------------
// output
// ---------------------------------------------------------------------------

struct Gate {
    name: &'static str,
    class: &'static str,
    threshold: u64,
    actual: u64,
    status: &'static str,
    blocks_phase_d: bool,
}

fn gate(name: &'static str, class: &'static str, threshold: u64, actual: u64) -> Gate {
    Gate {
        name,
        class,
        threshold,
        actual,
        status: if actual == 0 {
            "inconclusive"
        } else if actual < threshold {
            "pass"
        } else {
            "fail"
        },
        blocks_phase_d: class == "mandatory",
    }
}

fn gate_le(
    name: &'static str,
    class: &'static str,
    threshold: u64,
    actual: u64,
    blocks_phase_d: bool,
) -> Gate {
    Gate {
        name,
        class,
        threshold,
        actual,
        status: if actual <= threshold { "pass" } else { "fail" },
        blocks_phase_d,
    }
}

fn gate_zero(name: &'static str, class: &'static str, actual: u64, blocks_phase_d: bool) -> Gate {
    Gate {
        name,
        class,
        threshold: 0,
        actual,
        status: if actual == 0 { "pass" } else { "fail" },
        blocks_phase_d,
    }
}

fn gate_ge(
    name: &'static str,
    class: &'static str,
    threshold: u64,
    actual: u64,
    blocks_phase_d: bool,
) -> Gate {
    Gate {
        name,
        class,
        threshold,
        actual,
        status: if actual >= threshold { "pass" } else { "fail" },
        blocks_phase_d,
    }
}

/// Effective warmup floor. A preregistration may be stricter, never looser
/// than the approved 30 s policy.
fn required_warmup_s(prereg_warmup_s: u64) -> u64 {
    prereg_warmup_s.max(REQUIRED_WARMUP_S)
}

/// M-18 is defined for the required balanced-completion workload. Other cells
/// may report telemetry, but they cannot substitute for that proof.
fn m18_balanced_cell(mode: CompletionMode) -> bool {
    matches!(mode, CompletionMode::Balanced)
}

/// The frozen required configuration for M-18. Focused or unfrozen cells are
/// explicitly not eligible, even when their local WAL behaviour is healthy.
fn m18_frozen_required_config(args: &Args, prereg: Option<&Prereg>) -> bool {
    if !args.acceptance {
        return false;
    }
    let Some(prereg) = prereg else {
        return false;
    };
    if !prereg.approved
        || !prereg.engineering_approved
        || prereg.source_manifest_sha256.is_none()
        || prereg.configuration_bundle_sha256.is_none()
        || prereg.bench_binary_sha256.is_none()
    {
        return false;
    }
    if prereg.campaign_id.as_deref() != Some(args.campaign_id.as_str()) {
        return false;
    }
    if prereg.rate != REQUIRED_RATE
        || args.rate != REQUIRED_RATE
        || prereg.duration_s < REQUIRED_DURATION_S
        || args.duration_s < prereg.duration_s
    {
        return false;
    }
    if args.warmup_s < required_warmup_s(prereg.warmup_s)
        || !m18_balanced_cell(args.completion_mode)
    {
        return false;
    }
    if args.physical_soft_mb != M18_REQUIRED_PHYSICAL_SOFT_MB
        || args.physical_hard_mb != M18_REQUIRED_PHYSICAL_HARD_MB
    {
        return false;
    }
    if args.max_storage_mb == 0
        || args.max_identities == 0
        || !args.reclaim
        || args.readers != 0
        || args.expect_capacity_rejection
    {
        return false;
    }
    true
}

/// Existing M-18 policy ceiling: physical_hard + 8 MiB. This is a restatement
/// of the frozen policy, not a new threshold.
fn m18_physical_ceiling(physical_hard_bytes: u64) -> u64 {
    physical_hard_bytes.saturating_add(M18_PHYSICAL_MARGIN_BYTES)
}

fn m18_policy_ceiling_bytes() -> u64 {
    m18_physical_ceiling(M18_POLICY_PHYSICAL_HARD_BYTES)
}

/// Combine all independent live observations: the resource sampler, the
/// pre-close checkpoint stats, and the final close-path checkpoint stats.
/// None alone is a complete high-water measurement.
fn m18_physical_peak(
    resource_peak_bytes: u64,
    checkpoint_peak_bytes: u64,
    close_checkpoint_peak_bytes: u64,
) -> u64 {
    resource_peak_bytes
        .max(checkpoint_peak_bytes)
        .max(close_checkpoint_peak_bytes)
}

fn m18_physical_status(peak_bytes: u64, ceiling_bytes: u64) -> &'static str {
    if peak_bytes == 0 {
        "incomplete"
    } else if peak_bytes > ceiling_bytes {
        "fail"
    } else {
        // A sampled value at or below the ceiling is an observation, not a
        // certified high-water proof.
        "incomplete"
    }
}

fn m18_physical_classification(frozen: bool, peak_bytes: u64, ceiling_bytes: u64) -> &'static str {
    if peak_bytes == 0 {
        "not_observed"
    } else if peak_bytes > ceiling_bytes {
        "exceeded_policy_ceiling"
    } else if !frozen {
        "not_frozen_required_config"
    } else {
        "observed_below_ceiling_diagnostic"
    }
}

fn m18_restart_status(frozen: bool, reset_attempts: u64, reset_ok: u64) -> &'static str {
    if !frozen {
        "incomplete"
    } else if reset_ok > 0 {
        "pass"
    } else if reset_attempts > 0 {
        "fail"
    } else {
        // No RESTART was attempted, so there is no positive evidence that the
        // reset path works. Do not turn absence into a pass.
        "incomplete"
    }
}

fn m18_typed_reject_status(
    frozen: bool,
    storage_cap_rejects: u64,
    wal_pressure_rejects: u64,
) -> &'static str {
    if !frozen {
        "incomplete"
    } else if storage_cap_rejects == 0 && wal_pressure_rejects == 0 {
        "pass"
    } else {
        "fail"
    }
}

fn m18_reset_latency_status(frozen: bool, restart_samples: u64) -> &'static str {
    if !frozen || restart_samples == 0 {
        "incomplete"
    } else {
        "pass"
    }
}

/// A capacity expectation is an instruction to exercise a path, never
/// evidence that the path was exercised. Only an observed typed capacity
/// rejection counts.
fn capacity_observed(
    sample_storage_cap: u64,
    sample_identity_cap: u64,
    core_storage_cap: u64,
    core_identity_cap: u64,
) -> bool {
    sample_storage_cap > 0
        || sample_identity_cap > 0
        || core_storage_cap > 0
        || core_identity_cap > 0
}

fn capacity_settlement_status(expect: bool, observed: bool, pending: i64) -> &'static str {
    if !expect {
        "not_run"
    } else if observed && pending == 0 {
        "pass"
    } else {
        "fail"
    }
}

fn capacity_path_status(expect: bool, observed: bool) -> &'static str {
    if observed {
        "pass"
    } else if expect {
        "fail"
    } else {
        "not_run"
    }
}

/// Diagnostic only. `frames_appended` is an observational estimate, not an
/// exact logical-byte count. It can overcount on a missing or racy generation,
/// so it cannot satisfy M-18's reset-count bound. The mandatory gate stays
/// `incomplete` until certified exact evidence or a certified lower bound
/// exists.
fn m18_reset_count_bound_observational_estimate(
    frames_appended: u64,
    page_size: u64,
    soft_bytes: u64,
) -> u64 {
    if soft_bytes == 0 {
        return 0;
    }
    let bytes = (frames_appended as u128).saturating_mul(page_size as u128);
    let soft = soft_bytes as u128;
    (bytes.div_ceil(soft) + 2).min(u64::MAX as u128) as u64
}

fn gates_json(gates: &[Gate], status: &str) -> String {
    let mut out = String::new();
    out.push_str("{\"status\":");
    out.push_str(&json_string(status));
    out.push_str(",\"provisional\":true,\"gates\":[");
    for (index, gate) in gates.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "{{\"name\":{},\"class\":{},\"threshold\":{},\"actual\":{},\"status\":{},\"blocks_phase_d\":{}}}",
            json_string(gate.name),
            json_string(gate.class),
            gate.threshold,
            gate.actual,
            json_string(gate.status),
            gate.blocks_phase_d
        ));
    }
    out.push_str("]}");
    out
}

fn input_overlap_margin(during_p99: u64, outside_p99: u64) -> bool {
    during_p99 <= outside_p99.saturating_add(1_000_000)
}

struct SummaryInput<'a> {
    args: &'a Args,
    paths: &'a RunPaths,
    status: &'a str,
    manifest_sha: &'a str,
    prereg: Option<&'a Prereg>,
    source_commit: &'a str,
    source_clean: bool,
    fixture_digest: &'a str,
    fixture_count: u64,
    fixture_streams: usize,
    fixture_duplicates: u64,
    size_counts: &'a BTreeMap<usize, u64>,
    completion_batch: usize,
    completion_delay_ms: u64,
    completion_max_batches: usize,
    completion_backlog: u64,
    pending_incomplete_end: i64,
    stats: &'a sqlite_journal::journal::JournalStats,
    report: &'a sqlite_journal::journal::OpenReport,
    runtime: Option<&'a sqlite_journal::config::RuntimeInfo>,
    checkpoint_runtime: Option<&'a sqlite_journal::config::RuntimeInfo>,
    checkpoint: &'a sqlite_journal::checkpoint::CheckpointStats,
    close_checkpoint_max_wal_bytes: u64,
    close_report_available: bool,
    close_final_checkpoint_error: Option<&'a str>,
    close_checkpoint_join_panic: Option<&'a str>,
    analysis: &'a Analysis,
    overlap: &'a CheckpointOverlap,
    resources: &'a ResourceSummary,
    readers: &'a ReaderSummary,
    counters: &'a RunCounters,
    baseline: &'a Baseline,
    cpu_total: f64,
    writer_cpu_estimate: f64,
    writer_cpu: f64,
    producer_cpu: f64,
    sink_cpu: f64,
    resource_cpu: f64,
    cpu_unattributed: f64,
    producer_baseline_per_msg: f64,
    resolved_cohort: u64,
    new_admit_ratio: f64,
    resolved_ratio: f64,
    missing_windows: u64,
    measurement_windows_present: u64,
    harness_rss_kib: u64,
    late_drain_s: f64,
    shutdown_ns: u128,
    writer_core_utilization: f64,
    admission_queue_peak: u64,
    sample_queue_peak: u64,
    io_after: (u64, u64),
    data_after: u64,
    elapsed_s: f64,
    wall_start_ms: i64,
    wall_end_ms: i64,
    accepted_p50: u64,
    accepted_p95: u64,
    accepted_p99: u64,
    duplicate_p50: u64,
    duplicate_p95: u64,
    duplicate_p99: u64,
    rejected_p50: u64,
    rejected_p95: u64,
    rejected_p99: u64,
    completion_p50: u64,
    completion_p95: u64,
    completion_p99: u64,
    persisted_p50: u64,
    persisted_p95: u64,
    persisted_p99: u64,
    cohort_offered: u64,
    cohort_completed: u64,
    cohort_ratio: f64,
    cohort_throughput: f64,
    wall_throughput: f64,
    offered_rate: f64,
    slip_p50: u64,
    slip_p95: u64,
    slip_p99: u64,
    gates: &'a [Gate],
    violations: &'a [String],
}

fn summary_json(input: &SummaryInput) -> String {
    let a = input.args;
    let m18_peak_bytes = m18_physical_peak(
        input.resources.wal_peak,
        input.checkpoint.max_wal_bytes,
        input.close_checkpoint_max_wal_bytes,
    );
    let m18_ceiling_bytes = m18_policy_ceiling_bytes();
    let m18_frozen = m18_frozen_required_config(a, input.prereg);
    let m18_storage_cap_measured =
        input.analysis.counts.rejected_by_reason_measured[REASON_STORAGE_CAP as usize];
    let m18_wal_pressure_measured =
        input.analysis.counts.rejected_by_reason_measured[REASON_WAL_PRESSURE as usize];
    let m18_storage_cap_whole_run =
        input.analysis.counts.rejected_by_reason[REASON_STORAGE_CAP as usize];
    let m18_wal_pressure_whole_run =
        input.analysis.counts.rejected_by_reason[REASON_WAL_PRESSURE as usize];
    let close_final_checkpoint_error = input
        .close_final_checkpoint_error
        .map(json_string)
        .unwrap_or_else(|| "null".to_string());
    let close_checkpoint_join_panic = input
        .close_checkpoint_join_panic
        .map(json_string)
        .unwrap_or_else(|| "null".to_string());
    let mut out = String::new();
    out.push('{');
    kv_str(&mut out, "harness_version", HARNESS_VERSION);
    kv_str(
        &mut out,
        "configuration_bundle_schema",
        CONFIG_BUNDLE_SCHEMA,
    );
    kv_str(&mut out, "status", input.status);
    kv_str(
        &mut out,
        "mode",
        if a.acceptance {
            "acceptance"
        } else {
            "exploratory"
        },
    );
    kv_str(
        &mut out,
        "run_dir",
        &input.paths.run_dir.display().to_string(),
    );
    kv_str(
        &mut out,
        "data_dir",
        &input.paths.data_dir.display().to_string(),
    );
    kv_num(&mut out, "rate", a.rate);
    kv_num(&mut out, "warmup_s", a.warmup_s);
    kv_num(&mut out, "duration_s", a.duration_s);
    kv_num(&mut out, "seed", a.seed);
    kv_num(&mut out, "producers", a.producers as u64);
    kv_str(&mut out, "size_mode", &a.size_mode.as_str());
    kv_num(&mut out, "duplicate_per_mille", a.duplicate_per_mille);
    kv_num(&mut out, "duplicate_lag", a.duplicate_lag);
    kv_str(&mut out, "completion_mode", a.completion_mode.as_str());
    kv_num(&mut out, "completion_batch", input.completion_batch as u64);
    kv_num(&mut out, "completion_delay_ms", input.completion_delay_ms);
    kv_num(
        &mut out,
        "completion_max_batches",
        input.completion_max_batches as u64,
    );
    kv_bool(&mut out, "two_phase", a.two_phase);
    kv_bool(&mut out, "reclaim", a.reclaim);
    kv_num(&mut out, "readers", a.readers as u64);
    kv_num(&mut out, "reader_hold_ms", a.reader_hold_ms);
    kv_str(&mut out, "reader_mode", a.reader_mode.as_str());
    kv_str(&mut out, "fixture_digest", input.fixture_digest);
    kv_num(&mut out, "fixture_count", input.fixture_count);
    kv_num(&mut out, "fixture_streams", input.fixture_streams as u64);
    kv_num(&mut out, "fixture_duplicates", input.fixture_duplicates);
    kv_raw(
        &mut out,
        "fixture_size_counts",
        &size_counts_json(input.size_counts),
    );
    kv_str(&mut out, "source_commit", input.source_commit);
    kv_bool(&mut out, "source_clean", input.source_clean);
    kv_str(&mut out, "manifest_sha256", input.manifest_sha);
    if let Some(prereg) = input.prereg {
        kv_str(&mut out, "prereg_sha256", &prereg.sha256);
        kv_str(&mut out, "prereg_path", &prereg.path.display().to_string());
        kv_bool(
            &mut out,
            "engineering_approved",
            prereg.engineering_approved,
        );
        kv_bool(
            &mut out,
            "performance_targets_approved",
            prereg.performance_targets_approved,
        );
        kv_str(
            &mut out,
            "campaign_id",
            prereg.campaign_id.as_deref().unwrap_or(""),
        );
    }
    kv_num(&mut out, "offered_cohort", input.cohort_offered);
    kv_num(&mut out, "accepted_cohort", input.cohort_completed);
    kv_num(&mut out, "duplicates", input.analysis.counts.duplicate);
    kv_num(&mut out, "rejected", input.analysis.counts.rejected);
    kv_num(&mut out, "busy_retries", input.counters.busy_retries);
    kv_raw(
        &mut out,
        "rejected_by_reason",
        &reason_json(&input.analysis.counts.rejected_by_reason),
    );
    kv_num(&mut out, "samples", input.analysis.counts.samples);
    kv_num(
        &mut out,
        "accepted_measured",
        input.analysis.counts.accepted_measured,
    );
    kv_num(
        &mut out,
        "duplicate_measured",
        input.analysis.counts.duplicate_measured,
    );
    kv_num(
        &mut out,
        "rejected_measured",
        input.analysis.counts.rejected_measured,
    );
    kv_num(&mut out, "accepted_p50_ns", input.accepted_p50);
    kv_num(&mut out, "accepted_p95_ns", input.accepted_p95);
    kv_num(&mut out, "accepted_p99_ns", input.accepted_p99);
    kv_num(
        &mut out,
        "accepted_p999_ns",
        input.analysis.accepted.percentile(0.999),
    );
    kv_num(&mut out, "accepted_max_ns", input.analysis.accepted.max);
    kv_num(&mut out, "accepted_mean_ns", input.analysis.accepted.mean());
    kv_num(&mut out, "duplicate_p50_ns", input.duplicate_p50);
    kv_num(&mut out, "duplicate_p95_ns", input.duplicate_p95);
    kv_num(&mut out, "duplicate_p99_ns", input.duplicate_p99);
    kv_num(&mut out, "duplicate_max_ns", input.analysis.duplicate.max);
    kv_num(&mut out, "rejected_p50_ns", input.rejected_p50);
    kv_num(&mut out, "rejected_p95_ns", input.rejected_p95);
    kv_num(&mut out, "rejected_p99_ns", input.rejected_p99);
    kv_num(
        &mut out,
        "queue_p50_ns",
        input.analysis.queue_wait.percentile(0.50),
    );
    kv_num(
        &mut out,
        "queue_p95_ns",
        input.analysis.queue_wait.percentile(0.95),
    );
    kv_num(
        &mut out,
        "queue_p99_ns",
        input.analysis.queue_wait.percentile(0.99),
    );
    kv_num(&mut out, "queue_max_ns", input.analysis.queue_wait.max);
    kv_num(
        &mut out,
        "enqueue_block_p50_ns",
        input.analysis.enqueue_wait.percentile(0.50),
    );
    kv_num(
        &mut out,
        "enqueue_block_p95_ns",
        input.analysis.enqueue_wait.percentile(0.95),
    );
    kv_num(
        &mut out,
        "enqueue_block_p99_ns",
        input.analysis.enqueue_wait.percentile(0.99),
    );
    kv_num(
        &mut out,
        "enqueue_block_max_ns",
        input.analysis.enqueue_wait.max,
    );
    kv_num(&mut out, "slip_p50_ns", input.slip_p50);
    kv_num(&mut out, "slip_p95_ns", input.slip_p95);
    kv_num(&mut out, "slip_p99_ns", input.slip_p99);
    kv_num(&mut out, "slip_max_ns", input.analysis.slip.max);
    kv_num(&mut out, "resolved_cohort", input.resolved_cohort);
    kv_num(
        &mut out,
        "cohort_completion_ratio",
        input.cohort_ratio as u64,
    );
    kv_float(&mut out, "cohort_resolved_ratio_f", input.resolved_ratio);
    kv_float(&mut out, "new_admit_ratio_f", input.new_admit_ratio);
    kv_num(&mut out, "measurement_windows", a.duration_s);
    kv_num(
        &mut out,
        "measurement_windows_present",
        input.measurement_windows_present,
    );
    kv_num(&mut out, "missing_windows", input.missing_windows);
    kv_num(&mut out, "harness_rss_peak_kib", input.harness_rss_kib);
    kv_float(&mut out, "late_drain_s", input.late_drain_s);
    kv_num(&mut out, "shutdown_ns", input.shutdown_ns as u64);
    kv_num(&mut out, "shutdown_deadline_ms", 500);
    kv_num(
        &mut out,
        "admission_drain_ms",
        (input.late_drain_s * 1000.0).round() as u64,
    );
    kv_raw(&mut out, "worker_join_ms", "null");
    kv_raw(&mut out, "checkpoint_busy_wait_ms", "null");
    kv_bool(
        &mut out,
        "shutdown_within_500ms",
        input.shutdown_ns <= 500_000_000,
    );
    kv_float(
        &mut out,
        "writer_core_utilization_f",
        input.writer_core_utilization,
    );
    kv_float(&mut out, "cohort_throughput_per_s", input.cohort_throughput);
    kv_float(
        &mut out,
        "wall_clock_throughput_per_s",
        input.wall_throughput,
    );
    kv_float(&mut out, "offered_per_s", input.offered_rate);
    kv_num(
        &mut out,
        "accepted_finished_in_window",
        input.analysis.counts.accepted_finished_in_window,
    );
    kv_num(
        &mut out,
        "accepted_intended_in_window_finished_late",
        input
            .analysis
            .counts
            .accepted_intended_in_window_finished_late,
    );
    kv_num(&mut out, "late_max_ns", input.analysis.counts.late_max_ns);
    kv_num(
        &mut out,
        "completion_published",
        input.analysis.counts.completion_published,
    );
    kv_num(
        &mut out,
        "completion_persisted",
        input.analysis.counts.completion_persisted,
    );
    kv_num(
        &mut out,
        "completion_errors",
        input.analysis.counts.completion_errors,
    );
    kv_num(
        &mut out,
        "completion_reconciled",
        input.analysis.counts.completion_reconciled,
    );
    kv_num(&mut out, "completion_p50_ns", input.completion_p50);
    kv_num(&mut out, "completion_p95_ns", input.completion_p95);
    kv_num(&mut out, "completion_p99_ns", input.completion_p99);
    kv_num(
        &mut out,
        "completion_max_ns",
        input
            .analysis
            .completion_published
            .max
            .max(input.analysis.counts.completion_published_latency_max),
    );
    kv_num(&mut out, "persisted_p50_ns", input.persisted_p50);
    kv_num(&mut out, "persisted_p95_ns", input.persisted_p95);
    kv_num(&mut out, "persisted_p99_ns", input.persisted_p99);
    kv_num(&mut out, "completion_backlog", input.completion_backlog);
    kv_num(
        &mut out,
        "pending_incomplete_end",
        input.pending_incomplete_end as u64,
    );
    kv_num(&mut out, "outstanding_targets", input.completion_backlog);
    kv_num(
        &mut out,
        "during_checkpoint_p50_ns",
        input.overlap.during.percentile(0.50),
    );
    kv_num(
        &mut out,
        "during_checkpoint_p95_ns",
        input.overlap.during.percentile(0.95),
    );
    kv_num(
        &mut out,
        "during_checkpoint_p99_ns",
        input.overlap.during.percentile(0.99),
    );
    kv_num(
        &mut out,
        "during_checkpoint_max_ns",
        input.overlap.during.max,
    );
    kv_num(
        &mut out,
        "outside_checkpoint_p50_ns",
        input.overlap.outside.percentile(0.50),
    );
    kv_num(
        &mut out,
        "outside_checkpoint_p95_ns",
        input.overlap.outside.percentile(0.95),
    );
    kv_num(
        &mut out,
        "outside_checkpoint_p99_ns",
        input.overlap.outside.percentile(0.99),
    );
    kv_num(
        &mut out,
        "outside_checkpoint_max_ns",
        input.overlap.outside.max,
    );
    kv_num(
        &mut out,
        "during_checkpoint_samples",
        input.overlap.during_count,
    );
    kv_num(
        &mut out,
        "outside_checkpoint_samples",
        input.overlap.outside_count,
    );
    kv_num(
        &mut out,
        "checkpoint_execution_p50_ns",
        input.overlap.execution.percentile(0.50),
    );
    kv_num(
        &mut out,
        "checkpoint_execution_p95_ns",
        input.overlap.execution.percentile(0.95),
    );
    kv_num(
        &mut out,
        "checkpoint_execution_p99_ns",
        input.overlap.execution.percentile(0.99),
    );
    kv_num(
        &mut out,
        "checkpoint_execution_max_ns",
        input.overlap.execution.max,
    );
    kv_num(
        &mut out,
        "checkpoint_execution_count",
        input.overlap.execution_count,
    );
    kv_num(&mut out, "checkpoint_passes", input.checkpoint.passes);
    kv_num(
        &mut out,
        "checkpoint_work_passes",
        input.checkpoint.work_passes,
    );
    kv_num(&mut out, "checkpoint_busy", input.checkpoint.busy);
    kv_num(&mut out, "checkpoint_starved", input.checkpoint.starved);
    kv_num(&mut out, "checkpoint_stalled", input.checkpoint.stalled);
    kv_num(
        &mut out,
        "checkpoint_escalations",
        input.checkpoint.escalations,
    );
    kv_num(&mut out, "checkpoint_resets", input.checkpoint.resets);
    kv_num(
        &mut out,
        "checkpoint_reset_attempts",
        input.checkpoint.reset_attempts,
    );
    kv_num(&mut out, "checkpoint_reset_ok", input.checkpoint.reset_ok);
    kv_num(
        &mut out,
        "checkpoint_reset_busy",
        input.checkpoint.reset_busy,
    );
    kv_num(
        &mut out,
        "checkpoint_truncate_attempts",
        input.checkpoint.truncate_attempts,
    );
    kv_num(
        &mut out,
        "checkpoint_truncate_ok",
        input.checkpoint.truncate_ok,
    );
    kv_num(
        &mut out,
        "checkpoint_truncate_busy",
        input.checkpoint.truncate_busy,
    );
    kv_num(
        &mut out,
        "checkpoint_physical_pressure_passes",
        input.checkpoint.physical_pressure_passes,
    );
    kv_num(
        &mut out,
        "checkpoint_unknown_passes",
        input.checkpoint.unknown_passes,
    );
    kv_num(
        &mut out,
        "checkpoint_free_unknown_passes",
        input.checkpoint.free_unknown_passes,
    );
    kv_num(
        &mut out,
        "checkpoint_physical_soft_alarms",
        input.checkpoint.physical_soft_alarms,
    );
    kv_num(
        &mut out,
        "checkpoint_physical_hard_alarms",
        input.checkpoint.physical_hard_alarms,
    );
    kv_num(
        &mut out,
        "checkpoint_error_passes",
        input.checkpoint.error_passes,
    );
    kv_num(
        &mut out,
        "checkpoint_last_log_frames",
        input.checkpoint.last_log_frames.max(0) as u64,
    );
    kv_num(
        &mut out,
        "checkpoint_last_done_frames",
        input.checkpoint.last_done_frames.max(0) as u64,
    );
    kv_num(
        &mut out,
        "checkpoint_last_backlog_bytes",
        input.checkpoint.last_backlog_bytes,
    );
    kv_num(
        &mut out,
        "checkpoint_max_backlog_bytes_stat",
        input.checkpoint.max_backlog_bytes,
    );
    kv_num(
        &mut out,
        "checkpoint_event_ring_dropped",
        input.checkpoint.event_ring_dropped,
    );
    kv_num(
        &mut out,
        "checkpoint_max_wal_bytes",
        input.checkpoint.max_wal_bytes,
    );
    kv_num(
        &mut out,
        "checkpoint_max_backlog_bytes",
        input.overlap.max_backlog_bytes,
    );
    kv_num(
        &mut out,
        "checkpoint_stalled_passes",
        input.overlap.stalled_passes,
    );
    kv_num(
        &mut out,
        "checkpoint_soft_triggered",
        input.overlap.soft_triggered,
    );
    kv_num(
        &mut out,
        "checkpoint_hard_triggered",
        input.overlap.hard_triggered,
    );
    kv_num(
        &mut out,
        "checkpoint_restart_on_soft",
        input.overlap.restart_on_soft,
    );
    kv_num(
        &mut out,
        "checkpoint_truncate_during_load",
        input.overlap.truncate_during_load,
    );
    kv_num(
        &mut out,
        "checkpoint_truncate_events",
        input.overlap.truncate_events,
    );
    kv_num(
        &mut out,
        "checkpoint_full_escalations",
        input.overlap.full_escalations,
    );
    kv_num(
        &mut out,
        "checkpoint_max_full_per_10s",
        input.overlap.max_full_per_10s,
    );
    kv_num(
        &mut out,
        "checkpoint_overlap_samples",
        input.overlap.during_count,
    );
    kv_num(
        &mut out,
        "checkpoint_outside_samples",
        input.overlap.outside_count,
    );
    kv_num(
        &mut out,
        "worst_window_p99_ns",
        input.overlap.worst_window_p99_ns,
    );
    kv_num(
        &mut out,
        "worst_window_second",
        input.overlap.worst_window_second,
    );
    kv_num(
        &mut out,
        "checkpoint_frames",
        input.checkpoint.frames_checkpointed,
    );
    kv_str(
        &mut out,
        "checkpoint_last_error",
        input.checkpoint.last_error.as_deref().unwrap_or(""),
    );
    kv_num(
        &mut out,
        "reader_held_transactions",
        input.readers.held_transactions,
    );
    kv_num(&mut out, "reader_max_hold_ns", input.readers.max_hold_ns);
    kv_num(&mut out, "reader_errors", input.readers.errors);
    kv_num(
        &mut out,
        "maintenance_calls",
        input.counters.maintenance_calls,
    );
    kv_num(
        &mut out,
        "maintenance_ns_total",
        input.counters.maintenance_ns_total,
    );
    kv_num(
        &mut out,
        "maintenance_ns_max",
        input.counters.maintenance_ns_max,
    );
    kv_num(
        &mut out,
        "maintenance_admission_overlap_events",
        input.counters.maintenance_admission_overlap_events,
    );
    kv_bool(&mut out, "maintenance_phase_attribution_available", true);
    kv_num(
        &mut out,
        "maintenance_reclaim_ns",
        input.counters.maintenance_reclaim_ns,
    );
    kv_num(
        &mut out,
        "maintenance_vacuum_ns",
        input.counters.maintenance_vacuum_ns,
    );
    kv_num(
        &mut out,
        "maintenance_vacuum_runs",
        input.counters.maintenance_vacuum_runs,
    );
    kv_bool(
        &mut out,
        "identity_status_projection_inside_completion",
        true,
    );
    kv_bool(&mut out, "maintenance_identity_projection_separate", false);
    kv_bool(&mut out, "maintenance_vacuum_pages_available", false);
    kv_bool(
        &mut out,
        "maintenance_admission_latency_cohort_available",
        false,
    );
    kv_bool(&mut out, "shutdown_phase_breakdown_available", false);
    kv_bool(&mut out, "shutdown_checkpoint_busy_wait_unknown", true);
    kv_bool(&mut out, "shutdown_worker_join_ns_unknown", true);
    kv_bool(&mut out, "maintenance_disabled_control", !a.reclaim);
    kv_num(
        &mut out,
        "maintenance_errors",
        input.counters.maintenance_errors,
    );
    kv_num(&mut out, "settle_errors", input.counters.settle_errors);
    kv_num(
        &mut out,
        "completion_settle_attempts",
        input.counters.completion_settle_attempts,
    );
    kv_num(
        &mut out,
        "completion_retry_exhaustions",
        input.counters.completion_retry_exhaustions,
    );
    kv_num(
        &mut out,
        "completion_retry_recoveries",
        input.counters.completion_retry_recoveries,
    );
    kv_num(
        &mut out,
        "completion_permanent_errors",
        input.counters.completion_permanent_errors,
    );
    kv_num(
        &mut out,
        "completion_drain_timeouts",
        input.counters.completion_drain_timeouts,
    );
    kv_num(
        &mut out,
        "completion_backpressure_events",
        input.counters.completion_backpressure_events,
    );
    kv_num(
        &mut out,
        "completion_redriven_targets",
        input.counters.redriven_targets,
    );
    kv_num(
        &mut out,
        "max_outstanding_targets",
        a.max_outstanding_targets,
    );
    kv_num(
        &mut out,
        "sample_sink_blocked_ns",
        input.counters.sink_blocked_ns,
    );
    kv_num(
        &mut out,
        "sample_sink_blocked_events",
        input.counters.sink_blocked_events,
    );
    kv_num(&mut out, "sample_sink_errors", input.counters.sink_errors);
    kv_num(&mut out, "admission_queue_peak", input.admission_queue_peak);
    kv_num(&mut out, "sample_queue_peak", input.sample_queue_peak);
    kv_num(&mut out, "cpu_seconds", input.cpu_total as u64);
    kv_float(&mut out, "cpu_seconds_f", input.cpu_total);
    kv_float(
        &mut out,
        "producer_baseline_cpu_seconds",
        input.baseline.cpu_seconds,
    );
    kv_num(
        &mut out,
        "producer_baseline_messages",
        input.baseline.messages,
    );
    kv_float(&mut out, "writer_cpu_seconds", input.writer_cpu);
    kv_float(
        &mut out,
        "writer_cpu_seconds_estimate",
        input.writer_cpu_estimate,
    );
    kv_float(&mut out, "producer_cpu_seconds", input.producer_cpu);
    kv_float(&mut out, "sample_writer_cpu_seconds", input.sink_cpu);
    kv_float(&mut out, "resource_sampler_cpu_seconds", input.resource_cpu);
    kv_float(&mut out, "cpu_unattributed_seconds", input.cpu_unattributed);
    kv_float(
        &mut out,
        "producer_baseline_cpu_per_message",
        input.producer_baseline_per_msg,
    );
    kv_float(
        &mut out,
        "writer_core_utilization",
        if input.elapsed_s > 0.0 {
            input.writer_cpu / input.elapsed_s
        } else {
            0.0
        },
    );
    kv_float(
        &mut out,
        "writer_microseconds_per_accepted",
        if input.analysis.counts.accepted == 0 {
            0.0
        } else {
            input.writer_cpu * 1e6 / input.analysis.counts.accepted as f64
        },
    );
    kv_float(
        &mut out,
        "cpu_ns_per_accepted",
        if input.analysis.counts.accepted == 0 {
            0.0
        } else {
            input.cpu_total * 1e9 / input.analysis.counts.accepted as f64
        },
    );
    kv_num(&mut out, "io_read_bytes", input.io_after.0);
    kv_num(&mut out, "io_write_bytes", input.io_after.1);
    kv_num(&mut out, "rss_peak_kb", rss_kb());
    kv_num(&mut out, "rss_peak_sampled_kb", input.resources.rss_peak_kb);
    kv_num(&mut out, "data_after_bytes", input.data_after);
    kv_num(&mut out, "db_peak_bytes", input.resources.db_peak);
    kv_num(&mut out, "wal_peak_bytes", input.resources.wal_peak);
    kv_num(
        &mut out,
        "checkpoint_max_wal_bytes_observation",
        input.checkpoint.max_wal_bytes,
    );
    kv_num(
        &mut out,
        "close_checkpoint_max_wal_bytes",
        input.close_checkpoint_max_wal_bytes,
    );
    kv_bool(
        &mut out,
        "close_report_available",
        input.close_report_available,
    );
    kv_bool(
        &mut out,
        "close_final_checkpoint_errored",
        input.close_final_checkpoint_error.is_some(),
    );
    kv_raw(
        &mut out,
        "close_final_checkpoint_error",
        &close_final_checkpoint_error,
    );
    kv_raw(
        &mut out,
        "close_checkpoint_join_panic",
        &close_checkpoint_join_panic,
    );
    kv_num(&mut out, "m18_physical_wal_peak_bytes", m18_peak_bytes);
    kv_num(
        &mut out,
        "m18_physical_wal_ceiling_bytes",
        m18_ceiling_bytes,
    );
    kv_str(&mut out, "m18_physical_wal_peak_scope", "whole_run");
    kv_str(
        &mut out,
        "m18_physical_wal_peak_classification",
        m18_physical_classification(m18_frozen, m18_peak_bytes, m18_ceiling_bytes),
    );
    kv_bool(&mut out, "m18_frozen_required_config", m18_frozen);
    kv_bool(
        &mut out,
        "m18_required_balanced_cell",
        m18_balanced_cell(a.completion_mode),
    );
    kv_num(
        &mut out,
        "checkpoint_restarts_ok",
        input.checkpoint.reset_ok,
    );
    kv_num(
        &mut out,
        "checkpoint_frames_appended_observational_estimate",
        input.checkpoint.frames_appended,
    );
    kv_num(
        &mut out,
        "m18_reset_count_bound_observational_diagnostic",
        m18_reset_count_bound_observational_estimate(
            input.checkpoint.frames_appended,
            4_096,
            a.physical_soft_mb.saturating_mul(1024 * 1024),
        ),
    );
    kv_str(&mut out, "m18_typed_reject_scope", "measured_window");
    kv_num(
        &mut out,
        "storage_cap_only_rejections_measured_window",
        m18_storage_cap_measured,
    );
    kv_num(
        &mut out,
        "wal_pressure_rejections_measured_window",
        m18_wal_pressure_measured,
    );
    kv_num(
        &mut out,
        "storage_cap_only_rejections_whole_run_samples",
        m18_storage_cap_whole_run,
    );
    kv_num(
        &mut out,
        "wal_pressure_rejections_whole_run_samples",
        m18_wal_pressure_whole_run,
    );
    kv_num(
        &mut out,
        "storage_cap_rejections_core_whole_run",
        input.stats.storage_cap,
    );
    kv_num(
        &mut out,
        "wal_pressure_rejections_core_whole_run",
        input.stats.wal_pressure,
    );
    kv_num(
        &mut out,
        "m18_reset_latency_count",
        input.overlap.restart_latency_count,
    );
    kv_num(
        &mut out,
        "m18_reset_latency_p50_ns",
        input.overlap.restart_latency.percentile(0.50),
    );
    kv_num(
        &mut out,
        "m18_reset_latency_p95_ns",
        input.overlap.restart_latency.percentile(0.95),
    );
    kv_num(
        &mut out,
        "m18_reset_latency_p99_ns",
        input.overlap.restart_latency.percentile(0.99),
    );
    kv_num(
        &mut out,
        "m18_reset_latency_max_ns",
        input.overlap.restart_latency.max,
    );
    kv_str(&mut out, "m18_reset_latency_scope", "whole_run");
    kv_bool(&mut out, "m18_reset_latency_includes_escalated", true);
    kv_num(&mut out, "shm_peak_bytes", input.resources.shm_peak);
    kv_num(&mut out, "total_peak_bytes", input.resources.total_peak);
    kv_num(&mut out, "free_min_bytes", input.resources.free_min);
    kv_num(
        &mut out,
        "retained_envelope_bytes_peak",
        input.resources.payload_peak,
    );
    kv_num(
        &mut out,
        "quarantined_envelope_bytes_peak",
        input.resources.quarantined_envelope_peak,
    );
    kv_num(
        &mut out,
        "unsettled_charge_bytes_peak",
        input.resources.unsettled_charge_peak,
    );
    kv_num(
        &mut out,
        "retained_envelope_records_peak",
        input.resources.retained_records_peak,
    );
    kv_num(
        &mut out,
        "identity_count_peak",
        input.resources.identity_peak,
    );
    kv_num(&mut out, "pending_rows_peak", input.resources.pending_peak);
    kv_num(&mut out, "wal_frames_peak", input.resources.wal_frames_peak);
    kv_num(
        &mut out,
        "wal_reusable_bytes_peak",
        input.resources.wal_reusable_peak,
    );
    kv_num(&mut out, "resource_samples", input.resources.samples);
    kv_num(
        &mut out,
        "resource_query_max_ns",
        input.resources.query_max_ns,
    );
    kv_num(
        &mut out,
        "free_below_safety_floor_samples",
        input.resources.free_below_floor_samples,
    );
    kv_bool(
        &mut out,
        "capacity_expectation_requested",
        a.expect_capacity_rejection,
    );
    kv_bool(
        &mut out,
        "capacity_observed",
        capacity_observed(
            input.analysis.counts.rejected_by_reason[REASON_STORAGE_CAP as usize],
            input.analysis.counts.rejected_by_reason[REASON_IDENTITY_CAP as usize],
            input.stats.storage_cap,
            input.stats.identity_cap,
        ),
    );
    let identity_growth_slope = if input.resources.identities_at_1m
        > input.resources.identities_at_100k
        && input.resources.db_at_1m >= input.resources.db_at_100k
    {
        (input.resources.db_at_1m - input.resources.db_at_100k) as f64
            / (input.resources.identities_at_1m - input.resources.identities_at_100k) as f64
    } else {
        0.0
    };
    kv_float(
        &mut out,
        "identity_growth_slope_bytes_per_identity",
        identity_growth_slope,
    );
    let projected_rejection = if identity_growth_slope > 0.0 {
        let usable = (a.max_storage_mb as f64 * 1024.0 * 1024.0)
            - (a.disk_reserve_mb as f64 * 1024.0 * 1024.0);
        (usable / identity_growth_slope).max(0.0).round() as u64
    } else {
        0
    };
    kv_num(
        &mut out,
        "projected_rejection_identity_count",
        projected_rejection,
    );
    kv_num(
        &mut out,
        "storage_cap_rejections",
        input.analysis.counts.rejected_by_reason[REASON_STORAGE_CAP as usize]
            + input.analysis.counts.rejected_by_reason[REASON_IDENTITY_CAP as usize],
    );
    kv_num(
        &mut out,
        "stat_failure_rejections",
        input.analysis.counts.rejected_by_reason[REASON_STORAGE_UNKNOWN as usize],
    );
    kv_num(&mut out, "open_ns", input.report.open_ns as u64);
    kv_num(
        &mut out,
        "sqlite_setup_ns",
        input.report.sqlite_setup_ns as u64,
    );
    kv_num(&mut out, "counted_ns", input.report.counted_ns as u64);
    kv_num(
        &mut out,
        "recovery_pending_incomplete",
        input.report.pending_incomplete as u64,
    );
    kv_num(
        &mut out,
        "recovery_pending_total",
        input.report.pending_total as u64,
    );
    kv_num(
        &mut out,
        "recovery_identities",
        input.report.identities as u64,
    );
    kv_str(
        &mut out,
        "runtime",
        &input
            .runtime
            .map(|runtime| runtime.to_string())
            .unwrap_or_default(),
    );
    kv_str(
        &mut out,
        "checkpoint_runtime",
        &input
            .checkpoint_runtime
            .map(|runtime| runtime.to_string())
            .unwrap_or_default(),
    );
    kv_bool(
        &mut out,
        "writer_checkpoint_version_match",
        match (input.runtime, input.checkpoint_runtime) {
            (Some(writer), Some(checkpoint)) => {
                writer.sqlite_version_number == checkpoint.sqlite_version_number
                    && writer
                        .journal_mode
                        .eq_ignore_ascii_case(&checkpoint.journal_mode)
                    && writer.synchronous == checkpoint.synchronous
            }
            _ => false,
        },
    );
    kv_num(
        &mut out,
        "sqlite_version_number",
        input
            .runtime
            .map(|runtime| runtime.sqlite_version_number as u64)
            .unwrap_or(0),
    );
    kv_str(&mut out, "stats", &stats_json(input.stats));
    kv_num(&mut out, "elapsed_s", input.elapsed_s as u64);
    kv_float(&mut out, "elapsed_s_f", input.elapsed_s);
    kv_num(&mut out, "wall_start_ms", input.wall_start_ms as u64);
    kv_num(&mut out, "wall_end_ms", input.wall_end_ms as u64);
    kv_raw(&mut out, "gates", &gates_json(input.gates, input.status));
    kv_str(&mut out, "violations", &string_array(input.violations));
    // remove the last comma
    if out.ends_with(',') {
        out.pop();
    }
    out.push('}');
    out
}

fn stats_json(stats: &sqlite_journal::journal::JournalStats) -> String {
    format!(
        "{{\"admits\":{},\"duplicates\":{},\"conflicts\":{},\"persisted\":{},\"published\":{},\"quarantined\":{},\"reclaimed\":{},\"reclaim_runs\":{},\"busy\":{},\"storage_pressure\":{},\"storage_cap\":{},\"backlog_pressure\":{},\"wal_pressure\":{},\"physical_soft_alarms\":{},\"physical_hard_alarms\":{},\"stat_failures\":{},\"identity_cap\":{},\"ambiguous_commits\":{},\"publication_runs\":{},\"publication_stalled\":{},\"invalid_transitions\":{}}}",
        stats.admits,
        stats.duplicates,
        stats.conflicts,
        stats.settled_persisted,
        stats.settled_published,
        stats.quarantined,
        stats.reclaimed,
        stats.reclaim_runs,
        stats.busy,
        stats.storage_pressure,
        stats.storage_cap,
        stats.backlog_pressure,
        stats.wal_pressure,
        stats.physical_soft_alarms,
        stats.physical_hard_alarms,
        stats.stat_failures,
        stats.identity_cap,
        stats.ambiguous_commits,
        stats.publication_runs,
        stats.publication_stalled,
        stats.invalid_transitions
    )
}

fn reason_json(counts: &[u64; 13]) -> String {
    let mut out = String::from("{");
    for (index, name) in REASON_NAMES.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&format!("{}:{}", json_string(name), counts[index]));
    }
    out.push('}');
    out
}

fn size_counts_json(counts: &BTreeMap<usize, u64>) -> String {
    let mut out = String::from("{");
    for (index, (size, count)) in counts.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&format!("\"{size}\":{count}"));
    }
    out.push('}');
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

fn kv_str(out: &mut String, key: &str, value: &str) {
    out.push_str(&json_string(key));
    out.push(':');
    out.push_str(&json_string(value));
    out.push(',');
}

fn kv_raw(out: &mut String, key: &str, value: &str) {
    out.push_str(&json_string(key));
    out.push(':');
    out.push_str(value);
    out.push(',');
}

fn kv_num(out: &mut String, key: &str, value: u64) {
    out.push_str(&json_string(key));
    out.push(':');
    out.push_str(&value.to_string());
    out.push(',');
}

fn kv_float(out: &mut String, key: &str, value: f64) {
    out.push_str(&json_string(key));
    out.push(':');
    out.push_str(&format!("{value:.6}"));
    out.push(',');
}

fn kv_bool(out: &mut String, key: &str, value: bool) {
    out.push_str(&json_string(key));
    out.push(':');
    out.push_str(if value { "true" } else { "false" });
    out.push(',');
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

fn write_histograms(dir: &Path, analysis: &Analysis, overlap: &CheckpointOverlap) {
    let path = dir.join("latency-histograms.csv");
    let Ok(file) = File::create(path) else {
        return;
    };
    let mut writer = BufWriter::new(file);
    let _ = writeln!(writer, "distribution,bucket_upper_ns,count");
    for (name, hist) in [
        ("accepted", &analysis.accepted),
        ("duplicate", &analysis.duplicate),
        ("rejected", &analysis.rejected),
        ("completion_published", &analysis.completion_published),
        ("completion_persisted", &analysis.completion_persisted),
        ("queue_wait", &analysis.queue_wait),
        ("enqueue_block", &analysis.enqueue_wait),
        ("slip", &analysis.slip),
    ] {
        for (index, count) in hist.buckets.iter().enumerate() {
            if *count != 0 {
                let _ = writeln!(writer, "{name},{},{}", hist.bounds[index], count);
            }
        }
    }
    let windows_path = dir.join("per-window.jsonl");
    if let Ok(file) = File::create(windows_path) {
        let mut writer = BufWriter::new(file);
        for (second, window) in analysis.windows.iter().enumerate() {
            if window.offered == 0 && window.completion_count == 0 {
                continue;
            }
            let _ = writeln!(
                writer,
                "{{\"second\":{second},\"offered\":{},\"processed\":{},\"accepted\":{},\"duplicate\":{},\"rejected\":{},\"latency_p50_ns\":{},\"latency_p95_ns\":{},\"latency_p99_ns\":{},\"latency_max_ns\":{},\"enqueue_block_max_ns\":{},\"queue_wait_max_ns\":{},\"completion_count\":{},\"completion_p50_ns\":{},\"completion_p95_ns\":{},\"completion_p99_ns\":{},\"completion_max_ns\":{}}}",
                window.offered,
                window.processed,
                window.accepted,
                window.duplicate,
                window.rejected,
                window.accepted_hist.percentile(0.50),
                window.accepted_hist.percentile(0.95),
                window.accepted_hist.percentile(0.99),
                window.latency_max_ns,
                window.enqueue_wait_max_ns,
                window.queue_wait_max_ns,
                window.completion_count,
                window.completion_hist.percentile(0.50),
                window.completion_hist.percentile(0.95),
                window.completion_hist.percentile(0.99),
                window.completion_max_ns,
            );
        }
    }
    let checkpoint_path = dir.join("per-checkpoint.jsonl");
    if let Ok(file) = File::create(checkpoint_path) {
        let mut writer = BufWriter::new(file);
        for bucket in &overlap.per_checkpoint {
            let _ = writeln!(
                writer,
                "{{\"checkpoint_id\":{},\"mode\":{},\"duration_ns\":{},\"busy\":{},\"log_frames\":{},\"done_frames\":{},\"backlog_frames\":{},\"backlog_bytes\":{},\"physical_wal_bytes_after\":{},\"stalled\":{},\"escalated\":{},\"overlap_samples\":{},\"overlap_p50_ns\":{},\"overlap_p95_ns\":{},\"overlap_p99_ns\":{},\"overlap_max_ns\":{}}}",
                bucket.id,
                json_string(&bucket.mode),
                bucket.duration_ns,
                bucket.busy,
                bucket.log_frames,
                bucket.done_frames,
                bucket.backlog_frames,
                bucket.backlog_bytes,
                bucket.physical_after,
                bucket.stalled,
                bucket.escalated,
                bucket.count,
                bucket.hist.percentile(0.50),
                bucket.hist.percentile(0.95),
                bucket.hist.percentile(0.99),
                bucket.hist.max,
            );
        }
    }
    let overlap_path = dir.join("checkpoint-overlap.json");
    let _ = fs::write(
        overlap_path,
        format!(
            "{{\"during_count\":{},\"outside_count\":{},\"during_p50_ns\":{},\"during_p95_ns\":{},\"during_p99_ns\":{},\"during_max_ns\":{},\"outside_p50_ns\":{},\"outside_p95_ns\":{},\"outside_p99_ns\":{},\"outside_max_ns\":{},\"execution_p50_ns\":{},\"execution_p95_ns\":{},\"execution_p99_ns\":{},\"execution_max_ns\":{},\"max_backlog_bytes\":{},\"restart_on_soft\":{},\"truncate_during_load\":{},\"max_full_per_10s\":{},\"stalled_passes\":{},\"worst_window_p99_ns\":{},\"worst_window_second\":{}}}",
            overlap.during_count,
            overlap.outside_count,
            overlap.during.percentile(0.50),
            overlap.during.percentile(0.95),
            overlap.during.percentile(0.99),
            overlap.during.max,
            overlap.outside.percentile(0.50),
            overlap.outside.percentile(0.95),
            overlap.outside.percentile(0.99),
            overlap.outside.max,
            overlap.execution.percentile(0.50),
            overlap.execution.percentile(0.95),
            overlap.execution.percentile(0.99),
            overlap.execution.max,
            overlap.max_backlog_bytes,
            overlap.restart_on_soft,
            overlap.truncate_during_load,
            overlap.max_full_per_10s,
            overlap.stalled_passes,
            overlap.worst_window_p99_ns,
            overlap.worst_window_second,
        ),
    );
}

fn write_checkpoint_events(dir: &Path, events: &[CheckpointEvent], start: Instant) {
    let Ok(file) = File::create(dir.join("checkpoint-events.csv")) else {
        return;
    };
    let mut writer = BufWriter::new(file);
    let _ = writeln!(
        writer,
        "start_offset_ns,duration_ns,mode,attempts,busy,log_frames,checkpointed_frames,backlog_frames,backlog_bytes,stalled,escalated,soft_triggered,hard_triggered,physical_soft_alarm,physical_hard_alarm,idle,pre_wal_bytes,pre_db_bytes,pre_total_bytes,pre_free_bytes,wal_bytes_after,db_bytes_after,total_bytes_after,free_bytes_after,error,reset_attempts,reset_ok,reset_busy"
    );
    for event in events {
        let start_offset = event
            .started
            .checked_duration_since(start)
            .unwrap_or_default()
            .as_nanos()
            .min(u64::MAX as u128) as u64;
        let _ = writeln!(
            writer,
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            start_offset,
            event.duration.as_nanos(),
            event.mode,
            event.attempts,
            event.busy,
            event.log_frames,
            event.checkpointed_frames,
            event.backlog_frames,
            event.backlog_bytes,
            event.stalled as u8,
            event.escalated as u8,
            event.soft_triggered as u8,
            event.hard_triggered as u8,
            event.physical_soft_alarm as u8,
            event.physical_hard_alarm as u8,
            event.idle as u8,
            event.pre_wal_bytes,
            event.pre_db_bytes,
            event.pre_total_bytes,
            event.pre_free_bytes,
            event.wal_bytes_after,
            event.db_bytes_after,
            event.total_bytes_after,
            event.free_bytes_after,
            event.error.as_deref().unwrap_or("").replace(',', ";"),
            event.reset_attempts,
            event.reset_ok as u8,
            event.reset_busy as u8
        );
    }
}

// ---------------------------------------------------------------------------
// manifest, provenance and preregistration
// ---------------------------------------------------------------------------

struct RunPaths {
    run_id: String,
    run_dir: PathBuf,
    data_dir: PathBuf,
}

fn prepare_paths(args: &Args, repo: &Path) -> Result<RunPaths, String> {
    let run_id = args
        .run_id
        .clone()
        .unwrap_or_else(|| format!("bench-{}", Uuid::new_v4().simple()));
    let root = args
        .artifacts_root
        .clone()
        .unwrap_or_else(|| repo.join("sqlite-journal").join("harness-data"));
    let run_dir = args.out_dir.clone().unwrap_or_else(|| root.join(&run_id));
    if run_dir.exists() {
        return Err(format!(
            "run directory already exists; refusing to overwrite evidence: {}",
            run_dir.display()
        ));
    }
    fs::create_dir_all(&run_dir).map_err(|error| format!("run directory: {error}"))?;
    let data_dir = match &args.directory {
        Some(path) => path.parent().unwrap_or(&run_dir).to_path_buf(),
        None => run_dir.join("data"),
    };
    if data_dir.exists()
        && data_dir
            .read_dir()
            .map(|mut i| i.next().is_some())
            .unwrap_or(false)
    {
        return Err(format!(
            "data directory already exists and is not empty; refusing to make a fresh run: {}",
            data_dir.display()
        ));
    }
    fs::create_dir_all(&data_dir).map_err(|error| format!("data directory: {error}"))?;
    if let Some(path) = &args.directory
        && path.exists()
    {
        return Err(format!(
            "database already exists; deliberate reuse requires a new, empty --dir: {}",
            path.display()
        ));
    }
    Ok(RunPaths {
        run_id,
        run_dir,
        data_dir,
    })
}

fn dump_fixture(args: &Args, count: u64) {
    let manifest = fixture_manifest(count, &workload_config(args));
    println!(
        "{{\"harness_version\":{},\"fixture_count\":{},\"seed\":{},\"size_mode\":{},\"duplicate_per_mille\":{},\"duplicate_lag\":{},\"frame_content_sha256\":{},\"distinct_streams\":{},\"duplicate_requests\":{},\"size_counts\":{}}}",
        json_string(HARNESS_VERSION),
        manifest.count,
        manifest.config.seed,
        json_string(&manifest.config.size_mode.as_str()),
        manifest.config.duplicate_per_mille,
        manifest.config.duplicate_lag,
        json_string(&manifest.digest_hex),
        manifest.distinct_streams,
        manifest.duplicate_requests,
        size_counts_json(&manifest.size_counts),
    );
}

fn preload(args: &Args, count: u64) -> i32 {
    let db_path = args.directory.clone().unwrap_or_else(|| {
        repo_root()
            .join("sqlite-journal")
            .join("harness-data")
            .join(format!("preload-{}", Uuid::new_v4().simple()))
            .join("journal.db")
    });
    if db_path.exists() {
        eprintln!(
            "bench: preload requires a fresh database path: {}",
            db_path.display()
        );
        return 2;
    }
    if let Some(parent) = db_path.parent()
        && let Err(error) = fs::create_dir_all(parent)
    {
        eprintln!("bench: preload dir: {error}");
        return 2;
    }
    let started = Instant::now();
    let mut journal = match Journal::initialize(journal_config(args, &db_path, false)) {
        Ok(journal) => journal,
        Err(error) => {
            eprintln!("bench: preload open: {error:?}");
            return 2;
        }
    };
    let workload = workload_config(args);
    let (batch, _, _) = completion_settings(args);
    let mut pending: Vec<SettleBinding> = Vec::new();
    let mut admitted = 0u64;
    let mut duplicates = 0u64;
    let mut rejected = 0u64;
    for index in 0..count {
        match journal.admit(request_for_with(index, &workload)) {
            Ok(AdmitOutcome::Accepted(admission)) => {
                admitted += 1;
                pending.push((
                    admission.admission_seq,
                    admission.server_message_id,
                    admission.payload_fingerprint,
                ));
            }
            Ok(AdmitOutcome::Duplicate(_)) => duplicates += 1,
            Err(error) => {
                rejected += 1;
                if rejected <= 3 {
                    eprintln!("bench: preload reject: {error:?}");
                }
            }
        }
        if batch > 0 && pending.len() >= batch && !settle_preload(&mut journal, &mut pending, args)
        {
            return 2;
        }
        if args.reclaim && index % 1_024 == 0 {
            let _ = journal.maintain();
        }
    }
    if batch > 0 && !settle_preload(&mut journal, &mut pending, args) {
        return 2;
    }
    if args.reclaim {
        for _ in 0..1_024 {
            match journal.reclaim() {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    }
    let report = journal.open_report().clone();
    let stats = journal.stats().clone();
    let db_bytes = file_size(&db_path);
    let storage_bytes = journal.storage_bytes();
    println!(
        "{{\"engine\":\"sqlite-journal\",\"mode\":\"preload\",\"requested\":{},\"admitted\":{},\"duplicates\":{},\"rejected\":{},\"elapsed_s\":{},\"identities\":{},\"pending_total\":{},\"pending_incomplete\":{},\"db_bytes\":{},\"storage_bytes\":{},\"reclaimed\":{},\"rss_peak_kb\":{},\"runtime\":{}}}",
        count,
        admitted,
        duplicates,
        rejected,
        started.elapsed().as_secs_f64(),
        report.identities,
        report.pending_total,
        journal.pending_incomplete().unwrap_or(-1),
        db_bytes,
        storage_bytes,
        stats.reclaimed,
        rss_kb(),
        json_string(
            &journal
                .runtime()
                .map(|runtime| runtime.to_string())
                .unwrap_or_default()
        ),
    );
    let _ = journal.close();
    0
}

fn settle_preload(journal: &mut Journal, pending: &mut Vec<SettleBinding>, args: &Args) -> bool {
    if pending.is_empty() {
        return true;
    }
    let batch = std::mem::take(pending);
    match journal.mark_persisted(&batch) {
        Ok(_) => {}
        Err(error) => {
            eprintln!("bench: preload persist failed: {error:?}");
            *pending = batch;
            return false;
        }
    }
    if args.completion_mode != CompletionMode::None {
        match journal.simulate_publish_admissions(&batch) {
            Ok(_) => {}
            Err(error) => {
                eprintln!("bench: preload publish failed: {error:?}");
                *pending = batch;
                return false;
            }
        }
    }
    true
}

fn probe(args: &Args, count: u64) -> i32 {
    let path = args
        .directory
        .clone()
        .unwrap_or_else(|| PathBuf::from("journal-data").join("journal.db"));
    if !path.exists() {
        eprintln!(
            "bench: probe requires an existing database: {}",
            path.display()
        );
        return 2;
    }
    let journal = match Journal::open_existing(journal_config(args, &path, false)) {
        Ok(journal) => journal,
        Err(error) => {
            eprintln!("bench: probe open: {error:?}");
            return 2;
        }
    };
    if journal.open_report().created {
        eprintln!("bench: probe refused: opening created a new database");
        return 2;
    }
    let identities = journal.open_report().identities.max(1) as u64;
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut latency = LogHist::new(2_048);
    let mut misses = 0u64;
    for _ in 0..count {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let index = state % identities;
        let request = request_for_with(index, &workload_config(args));
        let started = Instant::now();
        let found = journal.lookup_scope(
            &request.project_id,
            &request.sender_id,
            request.kind,
            &request.destination_id,
            &request.client_message_id,
        );
        latency.add(started.elapsed().as_nanos().min(u64::MAX as u128) as u64);
        if !matches!(found, Ok(Some(_))) {
            misses += 1;
        }
    }
    println!(
        "{{\"engine\":\"sqlite-journal\",\"mode\":\"identity-probe\",\"lookups\":{},\"identities\":{},\"misses\":{},\"p50_ns\":{},\"p95_ns\":{},\"p99_ns\":{},\"rss_kb\":{},\"db_bytes\":{},\"storage_bytes\":{}}}",
        count,
        identities,
        misses,
        latency.percentile(0.50),
        latency.percentile(0.95),
        latency.percentile(0.99),
        rss_kb(),
        file_size(&path),
        journal.storage_bytes(),
    );
    let _ = journal.close();
    0
}

fn recover_only(args: &Args) -> i32 {
    let path = args
        .directory
        .clone()
        .unwrap_or_else(|| PathBuf::from("journal-data").join("journal.db"));
    if !path.exists() {
        eprintln!(
            "bench: recover-only requires an existing database: {}",
            path.display()
        );
        return 2;
    }
    let started = Instant::now();
    let journal = match Journal::open_existing(journal_config(args, &path, false)) {
        Ok(journal) => journal,
        Err(error) => {
            eprintln!("bench: recover-only open failed: {error:?}");
            return 2;
        }
    };
    if journal.open_report().created {
        eprintln!("bench: recover-only refused: opening created a new database");
        return 2;
    }
    let open_elapsed = started.elapsed();
    let report = journal.open_report().clone();
    let runtime = journal
        .runtime()
        .map(|runtime| runtime.to_string())
        .unwrap_or_default();
    let mut journal = journal;
    let first_index = report.identities.max(0) as u64 + 10_000_000;
    let first_started = Instant::now();
    let first = journal.admit(request_for_with(first_index, &workload_config(args)));
    let first_admit_ns = first_started.elapsed().as_nanos();
    println!(
        "{{\"engine\":\"sqlite-journal\",\"mode\":\"recover-only\",\"recovered_ns\":{},\"open_ns\":{},\"first_admit_ns\":{},\"first_admit_ok\":{},\"sqlite_setup_ns\":{},\"counted_ns\":{},\"pending_incomplete\":{},\"pending_total\":{},\"identities\":{},\"db_bytes\":{},\"wal_bytes\":{},\"storage_bytes\":{},\"created\":{},\"rss_peak_kb\":{},\"runtime\":{}}}",
        open_elapsed.as_nanos(),
        report.open_ns,
        first_admit_ns,
        matches!(first, Ok(AdmitOutcome::Accepted(_))),
        report.sqlite_setup_ns,
        report.counted_ns,
        report.pending_incomplete,
        report.pending_total,
        report.identities,
        report.db_bytes,
        report.wal_bytes,
        journal.storage_bytes(),
        report.created,
        rss_kb(),
        json_string(&runtime),
    );
    let _ = journal.close();
    0
}

struct GitState {
    commit: String,
    tree: String,
    clean: bool,
    dirty_paths: Vec<String>,
    digest: String,
    hashes: BTreeMap<String, String>,
}

fn git_state(repo: &Path) -> GitState {
    let commit = CommandOutput::new("git")
        .args(["-C", &repo.display().to_string(), "rev-parse", "HEAD"])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_default();
    let tree = CommandOutput::new("git")
        .args([
            "-C",
            &repo.display().to_string(),
            "rev-parse",
            "HEAD^{tree}",
        ])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_default();
    let status = CommandOutput::new("git")
        .args([
            "-C",
            &repo.display().to_string(),
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--",
            "sqlite-journal",
        ])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).to_string())
        .unwrap_or_default();
    let dirty_paths: Vec<String> = status
        .lines()
        .map(|line| line.to_string())
        .filter(|line| !line.trim().is_empty())
        .collect();
    let hashes = source_hashes(repo);
    let mut hasher = Sha256::new();
    hasher.update(commit.as_bytes());
    for (path, digest) in &hashes {
        hasher.update(path.as_bytes());
        hasher.update(b"\0");
        hasher.update(digest.as_bytes());
    }
    GitState {
        commit,
        tree,
        clean: dirty_paths.is_empty(),
        dirty_paths,
        digest: hex(&hasher.finalize()),
        hashes,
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
        let root = repo.join(directory);
        if root.is_dir() {
            walk_hashes(&root, repo, &mut out);
        }
    }
    out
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

fn configuration_bundle_digest(args: &Args) -> String {
    let settle = SettleRetryPolicy::from_args(args);
    let canonical = format!(
        "schema={}\ncampaign={}\nrate={}\nwarmup_s={}\nduration_s={}\nseed={}\n\
         producers={}\ncache_kib={}\n\
         backlog_interval_ms={}\nidle_interval_ms={}\nsoft_backlog_mb={}\nhard_backlog_mb={}\n\
         resume_backlog_mb={}\nphysical_soft_mb={}\nphysical_hard_mb={}\n\
         journal_size_limit_mb={}\ncheckpoint_busy_timeout_ms={}\nwriter_busy_timeout_ms={}\n\
         storage_check_interval={}\ncompletion_reserve_mb={}\novershoot_mb={}\n\
         disk_reserve_mb={}\nmax_storage_mb={}\nmax_identities={}\nmax_outstanding_targets={}\n\
         reclaim={}\nreclaim_batch={}\nmaintenance_interval_ms={}\nvacuum_after={}\n\
         queues={}/{}\nbusy_retries={}\nsize_mode={}\nduplicate_per_mille={}\n\
         duplicate_lag={}\ncompletion_mode={}\ncompletion_batch={}\ncompletion_delay_ms={}\n\
         completion_max_batches={}\npublish_delay_ms={}\ntwo_phase={}\n\
         readers={}\nreader_hold_ms={}\nreader_mode={}\n\
         drain_timeout_s={}\nbaseline_s={}\nresource_interval_ms={}\n\
         resource_detail_every={}\nwal_meta_probe={}\nexpect_capacity_rejection={}\n\
         settle_max_attempts={}\nsettle_retry_deadline_ms={}\n",
        CONFIG_BUNDLE_SCHEMA,
        args.campaign_id,
        args.rate,
        args.warmup_s,
        args.duration_s,
        args.seed,
        args.producers,
        args.cache_kib,
        args.backlog_interval_ms,
        args.idle_interval_ms,
        args.soft_backlog_mb,
        args.hard_backlog_mb,
        args.resume_backlog_mb,
        args.physical_soft_mb,
        args.physical_hard_mb,
        args.journal_size_limit_mb,
        args.checkpoint_busy_timeout_ms,
        args.writer_busy_timeout_ms,
        args.storage_check_interval,
        args.completion_reserve_mb,
        args.overshoot_mb,
        args.disk_reserve_mb,
        args.max_storage_mb,
        args.max_identities,
        args.max_outstanding_targets,
        args.reclaim,
        args.reclaim_batch,
        args.maintenance_interval_ms,
        args.vacuum_after
            .map(|value| value.to_string())
            .unwrap_or_else(|| "none".to_string()),
        args.queue_capacity,
        args.sample_queue_capacity,
        args.busy_retries,
        args.size_mode.as_str(),
        args.duplicate_per_mille,
        args.duplicate_lag,
        args.completion_mode.as_str(),
        completion_settings(args).0,
        completion_settings(args).1,
        completion_settings(args).2,
        args.publish_delay_ms,
        args.two_phase,
        args.readers,
        args.reader_hold_ms,
        args.reader_mode.as_str(),
        args.drain_timeout_s,
        args.baseline_s,
        args.resource_interval_ms,
        args.resource_detail_every,
        args.wal_meta_probe,
        args.expect_capacity_rejection,
        settle.max_attempts,
        settle.deadline.as_millis(),
    );
    sha256_bytes(canonical.as_bytes())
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

fn manifest_json(
    args: &Args,
    paths: &RunPaths,
    repo: &Path,
    source: &GitState,
    prereg: &Option<Prereg>,
    fixture: &sqlite_journal::workload::FixtureManifest,
    baseline: &Baseline,
    total: u64,
) -> String {
    let hashes = source_hashes(repo);
    let source_digest = source_manifest_digest(&hashes);
    let config_digest = configuration_bundle_digest(args);
    let host = host_json(&paths.data_dir);
    let out = format!(
        concat!(
            "{{\"harness_version\":{},\"generated_at_ms\":{},\"run_id\":{},\"run_dir\":{},\"data_dir\":{},",
            "\"argc\":{},\"cmdline\":{},\"source_commit\":{},\"source_tree\":{},\"source_clean\":{},\"source_dirty_paths\":{},",
            "\"source_identity_note\":\"sqlite-journal may be untracked; source_manifest_sha256 is the source identity\",",
            "\"source_manifest_sha256\":{},\"source_files\":{},\"configuration_bundle_sha256\":{},\"configuration_bundle_schema\":{},\"campaign_id\":{},",
            "\"binary_sha256\":{},\"rustc\":{},\"cargo\":{},\"rustc_verbose\":{},\"target_triple\":{},\"profile\":{},\"rustflags\":{},",
            "\"target_arch\":{},\"target_os\":{},\"sqlite_runtime\":{},\"sqlite_version_number\":{},",
            "\"sqlite_source_id\":{},\"sqlite_dep_versions\":{},\"sqlite_compile_options\":{},\"sqlite_amalgamation_sha256\":{},",
            "\"kernel\":{},\"host\":{},\"checkpoint_policy\":{},\"seed\":{},\"size_mode\":{},\"duplicate_per_mille\":{},\"duplicate_lag\":{},",
            "\"fixture_count\":{},\"fixture_digest\":{},\"fixture_streams\":{},\"fixture_duplicates\":{},\"fixture_size_counts\":{},",
            "\"total_requests\":{},\"completion_mode\":{},\"completion_batch\":{},\"completion_delay_ms\":{},",
            "\"producer_baseline\":{{\"seconds\":{},\"cpu_seconds\":{},\"messages\":{}}},",
            "\"prereg\":{},\"prereg_sha256\":{},\"acceptance\":{},\"provisional_gates\":{{\"p50_ns\":{},\"p95_ns\":{},\"p99_ns\":{},\"zero_violations\":true}}",
            "}}"
        ),
        json_string(HARNESS_VERSION),
        now_ms(),
        json_string(&paths.run_id),
        json_string(&paths.run_dir.display().to_string()),
        json_string(&paths.data_dir.display().to_string()),
        std::env::args().count(),
        json_string(&std::env::args().collect::<Vec<_>>().join(" ")),
        json_string(&source.commit),
        json_string(&source.tree),
        source.clean,
        string_array(&source.dirty_paths),
        json_string(&source_digest),
        hashes_json(&hashes),
        json_string(&config_digest),
        json_string(CONFIG_BUNDLE_SCHEMA),
        json_string(&args.campaign_id),
        json_string(&sha256_file(&std::env::current_exe().unwrap_or_default())),
        json_string(
            &CommandOutput::new("rustc")
                .arg("--version")
                .output()
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
                .unwrap_or_default()
        ),
        json_string(
            &CommandOutput::new("cargo")
                .arg("--version")
                .output()
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
                .unwrap_or_default()
        ),
        json_string(
            &CommandOutput::new("rustc")
                .arg("-vV")
                .output()
                .map(|output| String::from_utf8_lossy(&output.stdout).replace('\n', " | "))
                .unwrap_or_default()
        ),
        json_string(&target_triple()),
        json_string(&std::env::var("PROFILE").unwrap_or_default()),
        json_string(
            &std::env::var("RUSTFLAGS")
                .or_else(|_| std::env::var("CARGO_ENCODED_RUSTFLAGS"))
                .unwrap_or_default()
        ),
        json_string(std::env::consts::ARCH),
        json_string(std::env::consts::OS),
        json_string(&format!(
            "{} ({}), bundled={}",
            rusqlite::version(),
            rusqlite::version_number(),
            true
        )),
        rusqlite::version_number(),
        json_string(&sqlite_source_id()),
        lock_versions(),
        compile_options_json(),
        json_string(&sqlite_amalgamation_sha256()),
        json_string(
            &CommandOutput::new("uname")
                .arg("-a")
                .output()
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
                .unwrap_or_default()
        ),
        host,
        checkpoint_policy_json(args),
        args.seed,
        json_string(&args.size_mode.as_str()),
        args.duplicate_per_mille,
        args.duplicate_lag,
        fixture.count,
        json_string(&fixture.digest_hex),
        fixture.distinct_streams,
        fixture.duplicate_requests,
        size_counts_json(&fixture.size_counts),
        total,
        json_string(args.completion_mode.as_str()),
        completion_settings(args).0,
        completion_settings(args).1,
        baseline.seconds,
        baseline.cpu_seconds,
        baseline.messages,
        prereg
            .as_ref()
            .map(|prereg| json_string(&prereg.path.display().to_string()))
            .unwrap_or_else(|| "null".to_string()),
        prereg
            .as_ref()
            .map(|prereg| json_string(&prereg.sha256))
            .unwrap_or_else(|| "null".to_string()),
        args.acceptance,
        GATE_P50_NS,
        GATE_P95_NS,
        GATE_P99_NS,
    );
    let _ = source;
    out
}

fn hashes_json(hashes: &BTreeMap<String, String>) -> String {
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

fn manifest_wall_start(manifest: &str) -> i64 {
    // `generated_at_ms` is written before measurement; recover it without a
    // JSON crate so the summary carries the same wall start as the manifest.
    let key = "\"generated_at_ms\":";
    manifest
        .find(key)
        .and_then(|index| {
            let rest = &manifest[index + key.len()..];
            let end = rest.find(',').unwrap_or(rest.len());
            rest[..end].parse().ok()
        })
        .unwrap_or(0)
}

fn host_json(data_dir: &Path) -> String {
    let load = fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let meminfo = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let cpuinfo = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let model = cpuinfo
        .lines()
        .find(|line| line.starts_with("model name"))
        .and_then(|line| line.split(':').nth(1))
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let governor = fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
        .unwrap_or_default()
        .trim()
        .to_string();
    let cpu_max = fs::read_to_string("/sys/fs/cgroup/cpu.max")
        .unwrap_or_default()
        .trim()
        .to_string();
    let df = CommandOutput::new("df")
        .args(["-T", "-P", &data_dir.display().to_string()])
        .output()
        .map(|output| {
            String::from_utf8_lossy(&output.stdout)
                .trim()
                .replace('\n', " | ")
        })
        .unwrap_or_default();
    format!(
        "{{\"nproc\":{},\"loadavg\":{},\"meminfo\":{},\"cpu_model\":{},\"governor\":{},\"cgroup_cpu_max\":{},\"df\":{},\"clock_tick\":{}}}",
        thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(0),
        json_string(load.trim()),
        json_string(
            meminfo
                .lines()
                .take(5)
                .collect::<Vec<_>>()
                .join(" | ")
                .as_str()
        ),
        json_string(&model),
        json_string(&governor),
        json_string(&cpu_max),
        json_string(&df),
        json_string(
            &CommandOutput::new("getconf")
                .arg("CLK_TCK")
                .output()
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
                .unwrap_or_default()
        ),
    )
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

fn sqlite_amalgamation_sha256() -> String {
    // Best-effort dependency-artifact evidence. The crate archive itself is
    // named in Cargo.lock; this looks for the amalgamation in the Cargo source
    // cache and records an empty string with no claim when it is absent.
    let home = std::env::var("HOME").unwrap_or_default();
    let mut roots = Vec::new();
    if let Ok(cargo_home) = std::env::var("CARGO_HOME") {
        roots.push(PathBuf::from(cargo_home).join("registry").join("src"));
    }
    roots.push(
        PathBuf::from(&home)
            .join(".cargo")
            .join("registry")
            .join("src"),
    );
    for root in roots {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(children) = fs::read_dir(entry.path()) else {
                continue;
            };
            for child in children.flatten() {
                let name = child.file_name().to_string_lossy().to_string();
                if !name.starts_with("libsqlite3-sys-") {
                    continue;
                }
                let candidate = child.path().join("sqlite3").join("sqlite3.c");
                if candidate.is_file() {
                    return sha256_file(&candidate);
                }
            }
        }
    }
    String::new()
}

fn target_triple() -> String {
    let output = CommandOutput::new("rustc")
        .arg("-vV")
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).to_string())
        .unwrap_or_default();
    output
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap_or("")
        .to_string()
}

fn checkpoint_policy_json(args: &Args) -> String {
    format!(
        "{{\"backlog_interval_ms\":{},\"idle_interval_ms\":{},\"soft_backlog_bytes\":{},\"hard_backlog_bytes\":{},\"resume_backlog_bytes\":{},\"physical_soft_bytes\":{},\"physical_hard_bytes\":{},\"journal_size_limit_bytes\":{},\"journal_size_limit_is_active_cap\":false,\"checkpoint_busy_timeout_ms\":{},\"writer_busy_timeout_ms\":{},\"storage_check_interval\":{},\"reserve_bytes\":{},\"completion_reserve_bytes\":{},\"overshoot_bytes\":{}}}",
        args.backlog_interval_ms,
        args.idle_interval_ms,
        args.soft_backlog_mb * 1024 * 1024,
        args.hard_backlog_mb * 1024 * 1024,
        args.resume_backlog_mb * 1024 * 1024,
        args.physical_soft_mb * 1024 * 1024,
        args.physical_hard_mb * 1024 * 1024,
        args.journal_size_limit_mb * 1024 * 1024,
        args.checkpoint_busy_timeout_ms,
        args.writer_busy_timeout_ms,
        args.storage_check_interval,
        args.disk_reserve_mb * 1024 * 1024,
        args.completion_reserve_mb * 1024 * 1024,
        args.overshoot_mb * 1024 * 1024,
    )
}

fn compile_options_json() -> String {
    let Ok(connection) = Connection::open_in_memory() else {
        return "[]".into();
    };
    let Ok(mut statement) = connection.prepare("PRAGMA compile_options") else {
        return "[]".into();
    };
    let Ok(rows) = statement.query_map([], |row| row.get::<_, String>(0)) else {
        return "[]".into();
    };
    let values: Vec<String> = rows.flatten().map(|value| json_string(&value)).collect();
    format!("[{}]", values.join(","))
}

fn write_compile_options(dir: &Path, db_path: &Path) {
    let Ok(connection) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return;
    };
    if let Ok(mut statement) = connection.prepare("PRAGMA compile_options")
        && let Ok(rows) = statement.query_map([], |row| row.get::<_, String>(0))
    {
        let values: Vec<String> = rows.flatten().collect();
        let _ = fs::write(
            dir.join("sqlite-compile-options.txt"),
            values.join("\n") + "\n",
        );
    }
}

fn lock_versions() -> String {
    let mut versions = BTreeMap::new();
    if let Ok(text) = fs::read_to_string("Cargo.lock") {
        let mut lines = text.lines();
        while let Some(line) = lines.next() {
            let Some(name) = line
                .strip_prefix("name = \"")
                .and_then(|rest| rest.strip_suffix('"'))
            else {
                continue;
            };
            let mut version = "";
            for line in lines.by_ref() {
                if let Some(rest) = line.strip_prefix("version = \"") {
                    version = rest.trim_end_matches('"');
                    break;
                }
                if line.starts_with('[') {
                    break;
                }
            }
            if matches!(
                name,
                "rusqlite" | "libsqlite3-sys" | "uuid" | "sha2" | "libc"
            ) {
                versions.insert(name.to_string(), version.to_string());
            }
        }
    }
    hashes_json(&versions)
}

struct Prereg {
    path: PathBuf,
    sha256: String,
    approved: bool,
    rate: u64,
    duration_s: u64,
    warmup_s: u64,
    p50: u64,
    p95: u64,
    p99: u64,
    zero_violations: bool,
    source_manifest_sha256: Option<String>,
    configuration_bundle_sha256: Option<String>,
    performance_targets_approved: bool,
    engineering_approved: bool,
    campaign_id: Option<String>,
    bench_binary_sha256: Option<String>,
    crash_oracle_binary_sha256: Option<String>,
    policy_revision: u64,
    completion_reserve_bytes: u64,
    total_reserve_bytes: u64,
    overshoot_bytes: u64,
    m16_reserve_cost_proof: bool,
}

fn load_prereg(path: &Path) -> Result<Prereg, String> {
    let text = fs::read_to_string(path).map_err(|error| error.to_string())?;
    let approved = json_bool(&text, "approved")
        .or_else(|| json_bool(&text, "status").map(|_| false))
        .ok_or_else(|| "missing approved/status".to_string())?;
    let rate = json_u64(&text, "rate").ok_or_else(|| "missing rate".to_string())?;
    let duration_s = json_u64(&text, "duration_s")
        .or_else(|| json_u64(&text, "required_duration_s"))
        .ok_or_else(|| "missing duration_s".to_string())?;
    let warmup_s = json_u64(&text, "warmup_s")
        .or_else(|| json_u64(&text, "required_warmup_s"))
        .unwrap_or(REQUIRED_WARMUP_S);
    let p50 = json_u64(&text, "accepted_p50_ns_max")
        .or_else(|| json_u64(&text, "p50_ns_max"))
        .ok_or_else(|| "missing accepted_p50_ns_max".to_string())?;
    let p95 = json_u64(&text, "accepted_p95_ns_max")
        .or_else(|| json_u64(&text, "p95_ns_max"))
        .ok_or_else(|| "missing accepted_p95_ns_max".to_string())?;
    let p99 = json_u64(&text, "accepted_p99_ns_max")
        .or_else(|| json_u64(&text, "p99_ns_max"))
        .ok_or_else(|| "missing accepted_p99_ns_max".to_string())?;
    let zero_violations = json_bool(&text, "zero_violations").unwrap_or(false);
    Ok(Prereg {
        path: path.to_path_buf(),
        sha256: sha256_bytes(text.as_bytes()),
        approved,
        rate,
        duration_s,
        warmup_s,
        p50,
        p95,
        p99,
        zero_violations,
        source_manifest_sha256: json_token(&text, "source_manifest_sha256")
            .map(|value| value.to_string()),
        configuration_bundle_sha256: json_token(&text, "configuration_bundle_sha256")
            .map(|value| value.to_string()),
        performance_targets_approved: json_bool(&text, "performance_targets_approved")
            .unwrap_or(false),
        engineering_approved: json_bool(&text, "engineering_approved").unwrap_or(false),
        campaign_id: json_token(&text, "campaign_id").map(|value| value.to_string()),
        bench_binary_sha256: json_token(&text, "bench_binary_sha256")
            .map(|value| value.to_string()),
        crash_oracle_binary_sha256: json_token(&text, "crash_oracle_binary_sha256")
            .map(|value| value.to_string()),
        policy_revision: json_u64(&text, "policy_revision").unwrap_or(0),
        completion_reserve_bytes: json_u64(&text, "completion_reserve_bytes").unwrap_or(0),
        total_reserve_bytes: json_u64(&text, "total_reserve_bytes").unwrap_or(0),
        overshoot_bytes: json_u64(&text, "overshoot_bytes").unwrap_or(0),
        m16_reserve_cost_proof: json_bool(&text, "m16_reserve_cost_proof").unwrap_or(false),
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

// ---------------------------------------------------------------------------
// small utilities
// ---------------------------------------------------------------------------

struct Baseline {
    seconds: f64,
    cpu_seconds: f64,
    messages: u64,
}

fn measure_producer_baseline(args: &Args, workload: &WorkloadConfig) -> Baseline {
    if args.baseline_s == 0 || args.rate == 0 {
        return Baseline {
            seconds: 0.0,
            cpu_seconds: 0.0,
            messages: 0,
        };
    }
    let start = Instant::now();
    let cpu_started = cpu_seconds();
    let stop = Arc::new(AtomicBool::new(false));
    let queue = BoundedQueue::new(2_048);
    let total = args.rate.saturating_mul(args.baseline_s);
    let mut handles = Vec::new();
    for id in 0..args.producers {
        let queue = queue.clone();
        let stop = stop.clone();
        let workload = *workload;
        let rate = args.rate;
        let producers = args.producers;
        handles.push(thread::spawn(move || {
            let mut index = id as u64;
            while index < total && !stop.load(Ordering::Relaxed) {
                let offset = intended_offset_ns(index, rate).min(u64::MAX as u128) as u64;
                sleep_until(start + Duration::from_nanos(offset));
                let request = request_for_with(index, &workload);
                std::hint::black_box(request.content.len());
                let _ = queue.push_with(|waited| (index, waited));
                index = index.saturating_add(producers as u64);
            }
        }));
    }
    // Drain the baseline queue so producers are not blocked by an unconsumed
    // sink; the consumer is part of the measured producer baseline.
    let drain_stop = stop.clone();
    let drain = thread::spawn(move || {
        while !drain_stop.load(Ordering::Relaxed) || !queue.is_empty() {
            let _ = queue.pop(Duration::from_millis(5));
        }
    });
    for handle in handles {
        let _ = handle.join();
    }
    stop.store(true, Ordering::Relaxed);
    let _ = drain.join();
    Baseline {
        seconds: start.elapsed().as_secs_f64(),
        cpu_seconds: (cpu_seconds() - cpu_started).max(0.0),
        messages: total,
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn file_size(path: &Path) -> u64 {
    fs::metadata(path)
        .map(|metadata| metadata.len())
        .unwrap_or(0)
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{suffix}", path.display()))
}

fn free_bytes(path: &Path) -> u64 {
    let directory = path.parent().unwrap_or(Path::new("."));
    let Ok(user_path) = std::ffi::CString::new(directory.as_os_str().to_string_lossy().as_bytes())
    else {
        return 0;
    };
    // SAFETY: statvfs initialises the struct on success.
    unsafe {
        let mut stats: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(user_path.as_ptr(), &mut stats) == 0 {
            (stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64)
        } else {
            0
        }
    }
}

fn rss_kb() -> u64 {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            return rest
                .split_whitespace()
                .next()
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
        }
    }
    0
}

fn cpu_seconds() -> f64 {
    // SAFETY: getrusage initialises the struct on success.
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut usage) == 0 {
            usage.ru_utime.tv_sec as f64
                + usage.ru_utime.tv_usec as f64 / 1e6
                + usage.ru_stime.tv_sec as f64
                + usage.ru_stime.tv_usec as f64 / 1e6
        } else {
            0.0
        }
    }
}

fn thread_cpu_seconds() -> f64 {
    // SAFETY: getrusage initialises the struct on success. RUSAGE_THREAD is a
    // direct measurement of the calling thread, so writer CPU is never derived
    // by subtracting producer or harness overhead.
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_THREAD, &mut usage) == 0 {
            usage.ru_utime.tv_sec as f64
                + usage.ru_utime.tv_usec as f64 / 1e6
                + usage.ru_stime.tv_sec as f64
                + usage.ru_stime.tv_usec as f64 / 1e6
        } else {
            0.0
        }
    }
}

fn proc_io() -> (u64, u64) {
    let io = fs::read_to_string("/proc/self/io").unwrap_or_default();
    let mut read = 0;
    let mut write = 0;
    for line in io.lines() {
        if let Some(rest) = line.strip_prefix("read_bytes:") {
            read = rest.trim().parse().unwrap_or(0);
        }
        if let Some(rest) = line.strip_prefix("write_bytes:") {
            write = rest.trim().parse().unwrap_or(0);
        }
    }
    (read, write)
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex(&hasher.finalize())
}

fn sha256_file(path: &Path) -> String {
    match fs::read(path) {
        Ok(bytes) => sha256_bytes(&bytes),
        Err(_) => String::new(),
    }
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

fn is_under(path: &Path, root: &Path) -> bool {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    path.starts_with(root)
}

fn args_clone(args: &Args) -> Args {
    Args {
        directory: args.directory.clone(),
        artifacts_root: args.artifacts_root.clone(),
        run_id: args.run_id.clone(),
        out_dir: args.out_dir.clone(),
        rate: args.rate,
        warmup_s: args.warmup_s,
        duration_s: args.duration_s,
        seed: args.seed,
        producers: args.producers,
        queue_capacity: args.queue_capacity,
        sample_queue_capacity: args.sample_queue_capacity,
        size_mode: args.size_mode,
        duplicate_per_mille: args.duplicate_per_mille,
        duplicate_lag: args.duplicate_lag,
        completion_mode: args.completion_mode,
        completion_batch: args.completion_batch,
        completion_delay_ms: args.completion_delay_ms,
        completion_max_batches: args.completion_max_batches,
        publish_delay_ms: args.publish_delay_ms,
        two_phase: args.two_phase,
        maintenance_interval_ms: args.maintenance_interval_ms,
        reclaim: args.reclaim,
        reclaim_batch: args.reclaim_batch,
        backlog_interval_ms: args.backlog_interval_ms,
        idle_interval_ms: args.idle_interval_ms,
        soft_backlog_mb: args.soft_backlog_mb,
        hard_backlog_mb: args.hard_backlog_mb,
        resume_backlog_mb: args.resume_backlog_mb,
        physical_soft_mb: args.physical_soft_mb,
        physical_hard_mb: args.physical_hard_mb,
        journal_size_limit_mb: args.journal_size_limit_mb,
        checkpoint_busy_timeout_ms: args.checkpoint_busy_timeout_ms,
        writer_busy_timeout_ms: args.writer_busy_timeout_ms,
        storage_check_interval: args.storage_check_interval,
        completion_reserve_mb: args.completion_reserve_mb,
        overshoot_mb: args.overshoot_mb,
        max_identities: args.max_identities,
        expect_capacity_rejection: args.expect_capacity_rejection,
        preload: args.preload,
        print_provenance: args.print_provenance,
        campaign_id: args.campaign_id.clone(),
        max_outstanding_targets: args.max_outstanding_targets,
        readers: args.readers,
        reader_hold_ms: args.reader_hold_ms,
        reader_mode: args.reader_mode,
        max_storage_mb: args.max_storage_mb,
        disk_reserve_mb: args.disk_reserve_mb,
        cache_kib: args.cache_kib,
        resource_interval_ms: args.resource_interval_ms,
        resource_detail_every: args.resource_detail_every,
        wal_meta_probe: args.wal_meta_probe,
        baseline_s: args.baseline_s,
        drain_timeout_s: args.drain_timeout_s,
        busy_retries: args.busy_retries,
        settle_retries: args.settle_retries,
        settle_attempts: args.settle_attempts,
        settle_retry_deadline_ms: args.settle_retry_deadline_ms,
        vacuum_after: args.vacuum_after,
        prereg: args.prereg.clone(),
        acceptance: args.acceptance,
        allow_dirty: args.allow_dirty,
        allow_external_data: args.allow_external_data,
        dump_fixture: args.dump_fixture,
        probe: args.probe,
        recover_only: args.recover_only,
    }
}

/// Minimal process runner without pulling in a shell.
struct CommandOutput {
    command: std::process::Command,
}

impl CommandOutput {
    fn new(program: &str) -> Self {
        Self {
            command: std::process::Command::new(program),
        }
    }
    fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        self.command.args(args);
        self
    }
    fn arg(&mut self, arg: &str) -> &mut Self {
        self.command.arg(arg);
        self
    }
    fn output(&mut self) -> std::io::Result<std::process::Output> {
        self.command.output()
    }
}

// Keep `OpenOptions` referenced: the crash-oriented sibling uses it and this
// import makes the intended "append-only, never overwrite" convention explicit.
#[allow(dead_code)]
fn _open_append_only(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().create_new(true).append(true).open(path)
}

#[allow(dead_code)]
struct _Unused(
    Arc<AtomicU64>,
    Arc<AtomicUsize>,
    HashSet<u8>,
    JoinHandle<()>,
);

#[cfg(test)]
mod completion_retry_tests {
    use super::*;
    use sqlite_journal::journal::{
        AdmitOutcome, GREGORIAN_OFFSET_100NS, KIND_DIRECT, payload_fingerprint,
    };

    fn test_directory(name: &str) -> PathBuf {
        let base = std::env::var("CARGO_TARGET_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir());
        let path = base.join(format!("bench-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn test_journal(name: &str) -> (PathBuf, Journal) {
        let directory = test_directory(name);
        let mut config = JournalConfig::new(directory.join("journal.db"), [7; 16], 3);
        config.start_checkpoint = false;
        config.disk_reserve_bytes = 0;
        config.admission_overshoot_bytes = 0;
        config.max_storage_bytes = 16 * 1024 * 1024 * 1024;
        config.max_identities = 10_000;
        config.storage_check_interval = 1;
        config.writer_busy_timeout_ms = 2;
        config.vacuum_after_reclaimed = 0;
        let journal = Journal::initialize(config).unwrap();
        (directory, journal)
    }

    fn admit(journal: &mut Journal, index: u64) -> Admission {
        let client = [(index as u8) + 1; 16];
        let content = format!("completion-retry-{index}").into_bytes();
        let fingerprint = payload_fingerprint("p", "alice", KIND_DIRECT, "bob", &client, &content);
        let request = AdmissionRequest {
            project_id: "p".to_string(),
            sender_id: "alice".to_string(),
            destination_id: "bob".to_string(),
            kind: KIND_DIRECT,
            client_message_id: client,
            tick_100ns: GREGORIAN_OFFSET_100NS + index * 10_000,
            received_at_ms: 0,
            content,
            payload_fingerprint: Some(fingerprint),
        };
        match journal.admit(request).unwrap() {
            AdmitOutcome::Accepted(admission) | AdmitOutcome::Duplicate(admission) => admission,
        }
    }

    fn targets(admissions: &[Admission]) -> Vec<ScheduledTarget> {
        let now = Instant::now();
        admissions
            .iter()
            .map(|admission| ScheduledTarget {
                target: (
                    admission.admission_seq,
                    admission.server_message_id,
                    admission.payload_fingerprint,
                ),
                eligible: now,
                admitted: now,
                category: 0,
            })
            .collect()
    }

    struct WriteLock {
        connection: Connection,
    }

    impl WriteLock {
        fn acquire(database: &Path) -> Self {
            let connection =
                Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
            connection
                .pragma_update(None, "busy_timeout", 0i64)
                .unwrap();
            connection.execute_batch("BEGIN IMMEDIATE").unwrap();
            Self { connection }
        }
    }

    impl Drop for WriteLock {
        fn drop(&mut self) {
            let _ = self.connection.execute_batch("ROLLBACK");
        }
    }

    fn short_policy() -> SettleRetryPolicy {
        SettleRetryPolicy {
            max_attempts: 12,
            deadline: Duration::from_millis(40),
        }
    }

    fn generous_policy() -> SettleRetryPolicy {
        SettleRetryPolicy {
            max_attempts: 12,
            deadline: Duration::from_secs(1),
        }
    }

    fn completion_statuses(sink: &BoundedQueue<SinkRecord>) -> Vec<u8> {
        let mut statuses = Vec::new();
        while let Some(record) = sink.pop(Duration::ZERO) {
            if let SinkRecord::Completion(sample) = record {
                statuses.push(sample.status);
            }
        }
        statuses
    }

    #[test]
    fn completion_reconciliation_reports_quarantine_as_permanent_failure() {
        let (_directory, mut journal) = test_journal("quarantine-permanent");
        let admissions: Vec<_> = (0..1).map(|index| admit(&mut journal, index)).collect();
        let targets = targets(&admissions);
        let bindings: Vec<SettleBinding> = targets.iter().map(|target| target.target).collect();
        journal.quarantine_batch(&bindings).unwrap();

        let outcome = settle_targets(&mut journal, &targets, 2, generous_policy());
        let failure = outcome.error.as_ref().expect("quarantine must be reported");
        assert!(!failure.retryable, "{failure:?}");
        assert_eq!(failure.attempts, 1, "{failure:?}");
        assert!(failure.message.contains("Quarantined"), "{failure:?}");
        assert!(!outcome.reconciled);
        let lookup = journal
            .lookup_admission(admissions[0].admission_seq)
            .unwrap()
            .unwrap();
        assert_eq!(lookup.status, 4);
    }

    #[test]
    fn completion_retry_classifier_excludes_capacity_and_io_errors() {
        assert!(completion_retryable(&JournalError::Busy));
        assert!(completion_retryable(&JournalError::AmbiguousCommit(
            "unknown commit outcome".into()
        )));
        assert!(!completion_retryable(&JournalError::DiskFull(
            "disk full".into()
        )));
        assert!(!completion_retryable(&JournalError::StorageIo(
            "io failure".into()
        )));
    }

    #[test]
    fn settle_retry_policy_preserves_retry_count_semantics() {
        let mut args = Args::default();
        // Original meaning: 15 retries after the first = 16 total attempts.
        assert_eq!(SettleRetryPolicy::from_args(&args).max_attempts, 16);
        args.settle_retries = 3;
        assert_eq!(SettleRetryPolicy::from_args(&args).max_attempts, 4);
        args.settle_attempts = Some(3);
        assert_eq!(SettleRetryPolicy::from_args(&args).max_attempts, 3);
    }

    #[test]
    fn completion_service_does_not_start_batch_after_outer_deadline() {
        let (_directory, mut journal) = test_journal("outer-deadline");
        let admissions: Vec<_> = (0..4).map(|index| admit(&mut journal, index)).collect();
        let mut state = scheduled_state(&admissions);
        let sink = BoundedQueue::new(64);
        let mut counters = RunCounters::default();

        let ok = service_completions(
            &mut journal,
            &mut state,
            &sink,
            Instant::now(),
            true,
            generous_policy(),
            true,
            Some(Instant::now()),
            &mut counters,
        );

        assert!(ok);
        assert_eq!(counters.completion_settle_attempts, 0);
        assert_eq!(state.outstanding(), 4);
        assert_eq!(journal.pending_incomplete().unwrap(), 4);
        assert!(completion_statuses(&sink).is_empty());
    }

    #[test]
    fn completion_retry_stops_at_outer_deadline() {
        let (directory, mut journal) = test_journal("outer-retry-deadline");
        let admissions: Vec<_> = (0..4).map(|index| admit(&mut journal, index)).collect();
        let mut state = scheduled_state(&admissions);
        let sink = BoundedQueue::new(256);
        let mut counters = RunCounters::default();
        let lock = WriteLock::acquire(&directory.join("journal.db"));
        let start = Instant::now();
        let outer_deadline = start + Duration::from_millis(80);
        let policy = SettleRetryPolicy {
            max_attempts: 40,
            deadline: Duration::from_secs(10),
        };

        let ok = service_completions(
            &mut journal,
            &mut state,
            &sink,
            start,
            true,
            policy,
            true,
            Some(outer_deadline),
            &mut counters,
        );

        assert!(ok);
        assert!(counters.fatal.is_none(), "{:?}", counters.fatal);
        assert!(counters.completion_settle_attempts > 1);
        assert!(
            counters.completion_settle_attempts < 40,
            "per-batch deadline was not capped by the outer drain deadline"
        );
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "outer deadline was not respected: {:?}",
            start.elapsed()
        );
        assert_eq!(state.outstanding(), 4);
        drop(lock);
    }

    #[test]
    fn completion_retry_settles_after_contention_release() {
        let (directory, mut journal) = test_journal("retry-release");
        let admissions: Vec<_> = (0..4).map(|index| admit(&mut journal, index)).collect();
        let targets = targets(&admissions);
        let lock = WriteLock::acquire(&directory.join("journal.db"));

        let started = Instant::now();
        let exhausted = settle_targets(&mut journal, &targets, 2, short_policy());
        let failure = exhausted.error.as_ref().expect("busy must be reported");
        assert!(failure.retryable, "{failure:?}");
        assert!(failure.attempts > 1, "{failure:?}");
        assert!(!exhausted.reconciled);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "retry window was not bounded: {:?}",
            started.elapsed()
        );
        assert_eq!(journal.pending_incomplete().unwrap(), 4);

        drop(lock);
        let recovered = settle_targets(&mut journal, &targets, 2, generous_policy());
        assert!(recovered.error.is_none(), "{:?}", recovered.error);
        for admission in &admissions {
            let lookup = journal.lookup_admission(admission.admission_seq).unwrap();
            assert_eq!(lookup.unwrap().status, 2);
        }
        assert_eq!(journal.pending_incomplete().unwrap(), 4);
    }

    #[test]
    fn completion_retry_does_not_retry_permanent_errors() {
        let (_directory, mut journal) = test_journal("retry-permanent");
        let admissions: Vec<_> = (0..4).map(|index| admit(&mut journal, index)).collect();
        let mut targets = targets(&admissions);
        targets[0].target.1 = [0xAA; 16];

        let started = Instant::now();
        let outcome = settle_targets(&mut journal, &targets, 2, generous_policy());
        let failure = outcome.error.as_ref().expect("mismatch must be reported");
        assert!(!failure.retryable, "{failure:?}");
        assert_eq!(failure.attempts, 1, "{failure:?}");
        assert!(failure.message.contains("BindingMismatch"), "{failure:?}");
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "permanent error was retried for {:?}",
            started.elapsed()
        );
        assert_eq!(journal.pending_incomplete().unwrap(), 4);
    }

    #[test]
    fn completion_reconciliation_requires_exact_binding_and_phase() {
        let (_directory, mut journal) = test_journal("reconcile-exact");
        let admissions: Vec<_> = (0..1).map(|index| admit(&mut journal, index)).collect();
        let scheduled = targets(&admissions);
        let bindings: Vec<SettleBinding> = scheduled.iter().map(|target| target.target).collect();
        journal.mark_persisted(&bindings).unwrap();

        assert!(reconcile_targets(&journal, &scheduled, 2));
        assert!(!reconcile_targets(&journal, &scheduled, 3));

        let mut wrong_server = scheduled.clone();
        wrong_server[0].target.1 = [0xAA; 16];
        assert!(!reconcile_targets(&journal, &wrong_server, 2));

        let mut wrong_fingerprint = scheduled.clone();
        wrong_fingerprint[0].target.2 = [0xBB; 32];
        assert!(!reconcile_targets(&journal, &wrong_fingerprint, 2));
    }

    #[test]
    fn completion_permanent_run_failure_is_not_replayed_by_drain() {
        let (_directory, mut journal) = test_journal("permanent-no-replay");
        let admissions: Vec<_> = (0..4).map(|index| admit(&mut journal, index)).collect();
        let mut scheduled = targets(&admissions);
        scheduled[0].target.1 = [0xAA; 16];
        let mut state = scheduled_state_from_targets(&scheduled);
        let sink = BoundedQueue::new(64);
        let mut counters = RunCounters::default();

        let ok = service_completions(
            &mut journal,
            &mut state,
            &sink,
            Instant::now(),
            true,
            generous_policy(),
            false,
            None,
            &mut counters,
        );

        assert!(!ok);
        assert!(state.permanent_failure.is_some());
        assert!(
            counters
                .fatal
                .as_deref()
                .unwrap_or_default()
                .contains("failed permanently")
        );
        assert_eq!(counters.completion_settle_attempts, 1);
        assert_eq!(counters.completion_permanent_errors, 1);
        assert_eq!(state.outstanding(), 4);
        assert_eq!(journal.pending_incomplete().unwrap(), 4);
        let failures_before = completion_statuses(&sink);
        assert_eq!(
            failures_before
                .iter()
                .filter(|status| **status == 3)
                .count(),
            4
        );

        let args = Args {
            reclaim: false,
            drain_timeout_s: 1,
            ..Args::default()
        };
        drain_completions(
            &mut journal,
            &mut state,
            &sink,
            Instant::now(),
            &args,
            &mut counters,
        );

        assert_eq!(counters.completion_settle_attempts, 1);
        assert_eq!(counters.completion_drain_timeouts, 0);
        assert_eq!(state.outstanding(), 4);
        assert_eq!(journal.pending_incomplete().unwrap(), 4);
        assert!(completion_statuses(&sink).is_empty());
        assert!(
            counters
                .fatal
                .as_deref()
                .unwrap_or_default()
                .contains("failed permanently")
        );
    }

    fn scheduled_state(admissions: &[Admission]) -> CompletionState {
        let now = Instant::now();
        let mut state = CompletionState {
            queues: [VecDeque::new(), VecDeque::new()],
            batch: 4,
            delay: Duration::ZERO,
            publish_delay: Duration::ZERO,
            partial_after: Duration::ZERO,
            max_batches: 2,
            max_outstanding: 64,
            outstanding: 0,
            permanent_failure: None,
        };
        for admission in admissions {
            state.schedule(admission, now, 0);
        }
        state
    }

    fn scheduled_state_from_targets(targets: &[ScheduledTarget]) -> CompletionState {
        let now = Instant::now();
        let mut state = CompletionState {
            queues: [VecDeque::new(), VecDeque::new()],
            batch: targets.len().max(1),
            delay: Duration::ZERO,
            publish_delay: Duration::ZERO,
            partial_after: Duration::ZERO,
            max_batches: 2,
            max_outstanding: 64,
            outstanding: 0,
            permanent_failure: None,
        };
        for target in targets {
            state.queues[0].push_back(ScheduledTarget {
                eligible: now,
                admitted: now,
                category: 0,
                target: target.target,
            });
            state.outstanding += 1;
        }
        state
    }

    #[test]
    fn completion_run_exhaustion_is_fatal_and_preserves_work() {
        let (directory, mut journal) = test_journal("run-exhaustion");
        let admissions: Vec<_> = (0..4).map(|index| admit(&mut journal, index)).collect();
        let mut state = scheduled_state(&admissions);
        let sink = BoundedQueue::new(64);
        let mut counters = RunCounters::default();
        let lock = WriteLock::acquire(&directory.join("journal.db"));

        let ok = service_completions(
            &mut journal,
            &mut state,
            &sink,
            Instant::now(),
            true,
            short_policy(),
            false,
            None,
            &mut counters,
        );

        assert!(!ok);
        let fatal = counters.fatal.as_deref().unwrap_or_default();
        assert!(fatal.contains("retry budget exhausted"), "{fatal}");
        assert_eq!(counters.completion_retry_exhaustions, 1);
        assert_eq!(counters.completion_permanent_errors, 0);
        assert_eq!(state.outstanding(), 4);
        assert_eq!(journal.pending_incomplete().unwrap(), 4);
        assert_eq!(journal.pending_unsettled_page(0, 16).unwrap().rows.len(), 4);
        drop(lock);
    }

    #[test]
    fn completion_drain_continues_after_run_fatal() {
        let (_directory, mut journal) = test_journal("drain-after-fatal");
        let admissions: Vec<_> = (0..4).map(|index| admit(&mut journal, index)).collect();
        let mut state = scheduled_state(&admissions);
        // One phase per service call, so the test fails if the drain stops
        // after the first call because a run fatal is already present.
        state.max_batches = 1;
        let sink = BoundedQueue::new(64);
        let mut counters = RunCounters {
            fatal: Some("simulated run fatal".into()),
            ..RunCounters::default()
        };
        let args = Args {
            reclaim: false,
            drain_timeout_s: 1,
            ..Args::default()
        };

        drain_completions(
            &mut journal,
            &mut state,
            &sink,
            Instant::now(),
            &args,
            &mut counters,
        );

        assert_eq!(counters.fatal.as_deref(), Some("simulated run fatal"));
        assert_eq!(counters.completion_drain_timeouts, 0);
        assert_eq!(state.outstanding(), 0);
        assert_eq!(journal.pending_incomplete().unwrap(), 0);
        assert_eq!(journal.pending_unsettled_page(0, 16).unwrap().rows.len(), 0);
    }

    #[test]
    fn completion_drain_retries_busy_and_recovers_after_release() {
        let (directory, mut journal) = test_journal("drain-release");
        let admissions: Vec<_> = (0..4).map(|index| admit(&mut journal, index)).collect();
        let mut state = scheduled_state(&admissions);
        let sink = BoundedQueue::new(64);
        let mut counters = RunCounters::default();
        let start = Instant::now();
        let outer_deadline = start + Duration::from_secs(1);
        let lock = WriteLock::acquire(&directory.join("journal.db"));

        let ok = service_completions(
            &mut journal,
            &mut state,
            &sink,
            start,
            true,
            short_policy(),
            true,
            Some(outer_deadline),
            &mut counters,
        );
        assert!(ok);
        assert!(counters.fatal.is_none(), "{:?}", counters.fatal);
        assert!(counters.completion_retry_exhaustions >= 1);
        assert!(counters.completion_settle_attempts > 1);
        assert!(counters.settle_errors >= 1);
        assert_eq!(state.outstanding(), 4);
        assert_eq!(journal.pending_incomplete().unwrap(), 4);
        assert_eq!(journal.pending_unsettled_page(0, 16).unwrap().rows.len(), 4);

        drop(lock);
        let ok = service_completions(
            &mut journal,
            &mut state,
            &sink,
            start,
            true,
            generous_policy(),
            true,
            Some(outer_deadline),
            &mut counters,
        );
        assert!(ok);
        assert!(counters.fatal.is_none(), "{:?}", counters.fatal);
        assert_eq!(state.outstanding(), 0);
        assert_eq!(journal.pending_incomplete().unwrap(), 0);
        assert_eq!(journal.pending_unsettled_page(0, 16).unwrap().rows.len(), 0);

        let statuses = completion_statuses(&sink);
        assert!(
            statuses.contains(&3),
            "exhausted failure samples must remain visible after recovery: {statuses:?}"
        );
        assert!(statuses.contains(&1), "{statuses:?}");
    }
}

#[cfg(test)]
mod bench_policy_tests {
    use super::*;

    #[test]
    fn required_warmup_is_thirty_and_honors_a_stricter_prereg() {
        assert_eq!(REQUIRED_WARMUP_S, 30);
        assert_eq!(required_warmup_s(0), 30);
        assert_eq!(required_warmup_s(30), 30);
        assert_eq!(required_warmup_s(45), 45);
    }

    #[test]
    fn configuration_digest_binds_behavior_fields_and_schema() {
        assert_eq!(CONFIG_BUNDLE_SCHEMA, "peroxo.config-bundle.v2");
        let base = configuration_bundle_digest(&Args::default());

        let mut args = Args::default();
        args.reclaim = false;
        assert_ne!(base, configuration_bundle_digest(&args));

        let mut args = Args::default();
        args.maintenance_interval_ms = args.maintenance_interval_ms.saturating_add(1);
        assert_ne!(base, configuration_bundle_digest(&args));

        let mut args = Args::default();
        args.publish_delay_ms = args.publish_delay_ms.saturating_add(1);
        assert_ne!(base, configuration_bundle_digest(&args));

        let mut args = Args::default();
        args.reader_mode = ReaderMode::Starvation;
        assert_ne!(base, configuration_bundle_digest(&args));

        let mut args = Args::default();
        args.vacuum_after = Some(1);
        assert_ne!(base, configuration_bundle_digest(&args));

        let mut args = Args::default();
        args.seed = args.seed.saturating_add(1);
        assert_ne!(base, configuration_bundle_digest(&args));

        let mut args = Args::default();
        args.cache_kib = args.cache_kib.saturating_add(1);
        assert_ne!(base, configuration_bundle_digest(&args));
    }

    fn frozen_prereg() -> Prereg {
        Prereg {
            path: PathBuf::from("test-prereg.json"),
            sha256: "test".to_string(),
            approved: true,
            rate: 1_000,
            duration_s: 1_800,
            warmup_s: 30,
            p50: GATE_P50_NS,
            p95: GATE_P95_NS,
            p99: GATE_P99_NS,
            zero_violations: true,
            source_manifest_sha256: Some("source".to_string()),
            configuration_bundle_sha256: Some("config".to_string()),
            performance_targets_approved: false,
            engineering_approved: true,
            campaign_id: Some("ACC-2026-12-08-001".to_string()),
            bench_binary_sha256: Some("bench".to_string()),
            crash_oracle_binary_sha256: Some("crash".to_string()),
            policy_revision: 6,
            completion_reserve_bytes: 128 * 1024 * 1024,
            total_reserve_bytes: 640 * 1024 * 1024,
            overshoot_bytes: 64 * 1024 * 1024,
            m16_reserve_cost_proof: false,
        }
    }

    #[test]
    fn m18_physical_peak_combines_all_observations_and_never_certifies_a_sample() {
        let ceiling = m18_policy_ceiling_bytes();
        assert_eq!(ceiling, 276_824_064);
        assert_eq!(m18_physical_peak(100, 200, 150), 200);
        assert_eq!(m18_physical_status(ceiling, ceiling), "incomplete");
        assert_eq!(m18_physical_status(ceiling + 1, ceiling), "fail");
        assert_eq!(m18_physical_status(0, ceiling), "incomplete");
        assert_eq!(m18_physical_status(1, ceiling), "incomplete");
        assert_eq!(
            m18_physical_classification(true, ceiling, ceiling),
            "observed_below_ceiling_diagnostic"
        );
        assert_eq!(
            m18_physical_classification(true, ceiling + 1, ceiling),
            "exceeded_policy_ceiling"
        );
    }

    #[test]
    fn m18_requires_the_frozen_required_config() {
        let prereg = frozen_prereg();
        let mut args = Args::default();
        args.duration_s = 1_800;
        args.warmup_s = 30;
        assert!(!m18_frozen_required_config(&args, Some(&prereg)));
        args.acceptance = true;
        assert!(m18_frozen_required_config(&args, Some(&prereg)));
        assert!(!m18_frozen_required_config(&args, None));

        args.duration_s = 120;
        assert!(!m18_frozen_required_config(&args, Some(&prereg)));
        args.duration_s = 1_800;

        args.physical_hard_mb = 128;
        assert!(!m18_frozen_required_config(&args, Some(&prereg)));
        args.physical_hard_mb = 256;

        args.expect_capacity_rejection = true;
        assert!(!m18_frozen_required_config(&args, Some(&prereg)));
        args.expect_capacity_rejection = false;

        let mut stricter = frozen_prereg();
        stricter.duration_s = 2_400;
        assert!(!m18_frozen_required_config(&args, Some(&stricter)));
        args.duration_s = 2_400;
        assert!(m18_frozen_required_config(&args, Some(&stricter)));
    }

    #[test]
    fn capacity_expectation_flag_cannot_synthesize_evidence() {
        assert_eq!(capacity_settlement_status(true, false, 0), "fail");
        assert_eq!(capacity_path_status(true, false), "fail");
        assert_eq!(capacity_settlement_status(true, true, 1), "fail");
        assert_eq!(capacity_settlement_status(true, true, 0), "pass");
        assert_eq!(capacity_settlement_status(false, false, 0), "not_run");
        assert_eq!(capacity_path_status(false, false), "not_run");
        assert!(capacity_observed(1, 0, 0, 0));
        assert!(capacity_observed(0, 0, 0, 1));
        assert!(!capacity_observed(0, 0, 0, 0));
    }

    #[test]
    fn m18_sub_checks_do_not_turn_absence_into_a_pass() {
        assert_eq!(m18_restart_status(true, 0, 0), "incomplete");
        assert_eq!(m18_restart_status(true, 1, 0), "fail");
        assert_eq!(m18_restart_status(true, 1, 1), "pass");
        assert_eq!(m18_restart_status(false, 1, 1), "incomplete");

        assert_eq!(m18_typed_reject_status(true, 0, 0), "pass");
        assert_eq!(m18_typed_reject_status(true, 1, 0), "fail");
        assert_eq!(m18_typed_reject_status(true, 0, 1), "fail");
        assert_eq!(m18_typed_reject_status(false, 0, 0), "incomplete");

        assert_eq!(m18_reset_latency_status(true, 0), "incomplete");
        assert_eq!(m18_reset_latency_status(true, 1), "pass");
        assert_eq!(m18_reset_latency_status(false, 1), "incomplete");
    }

    #[test]
    fn m18_frames_appended_is_only_an_observational_estimate() {
        let soft = 64u64 * 1024 * 1024;
        assert_eq!(
            m18_reset_count_bound_observational_estimate(0, 4_096, soft),
            2
        );
        assert_eq!(
            m18_reset_count_bound_observational_estimate(16_384, 4_096, soft),
            3
        );
    }
}
