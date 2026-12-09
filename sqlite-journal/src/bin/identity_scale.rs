//! Bounded-memory identity-scale probe for the isolated SQLite admission
//! journal.
//!
//! This binary is Phase 1 identity tooling only. It does **not** change the
//! journal schema, the production authority contract, or any shared library.
//! It reuses the deterministic [`sqlite_journal::workload`] fixture and the
//! public point-lookup/admission APIs, and deliberately keeps no in-RAM
//! identity index or materialized identity table.
//!
//! Two commands make restart/open evidence explicit:
//!
//! * `prepare` creates a synthetic, disposable authority database and drains
//!   every admitted payload through the evaluation-only persisted/published
//!   path so the final database is at steady-state reclaim.
//! * `measure` opens that database in a separate process (`created == false`),
//!   replays deterministic old/recent/random duplicate identities, injects
//!   same-key/different-fingerprint conflicts, checks misses and an optional
//!   finite identity cap, and records query plans, DB/index sizes, RSS,
//!   storage and time.
//!
//! Evidence limits are printed in the result under `not_claimed`. In
//! particular this tool does not drop the OS page cache, does not run
//! concurrent readers/writers, and does not prove mixed/sustained workload or
//! any M-gate acceptance. A 100k+ dataset must be scheduled by the lead.

#![allow(clippy::too_many_arguments)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};

use sqlite_journal::checkpoint::CheckpointStats;
use sqlite_journal::config::JournalConfig;
use sqlite_journal::journal::{
    AdmissionRequest, AdmitOutcome, Journal, JournalError, KIND_ROOM, SettleBinding,
};
use sqlite_journal::storage::{file_size, free_disk_bytes, sidecar_path};
use sqlite_journal::workload::{
    SizeMode, WorkloadConfig, conflicting_request_with, request_for_with, splitmix64,
};

const HARNESS_VERSION: &str = "sqlite-journal-identity-scale/1";
const SIDECAR_FORMAT: u64 = 1;
const AUTHORITY_ID: [u8; 16] = [0x49; 16];
const DATASET_EPOCH: u64 = 1;
const MAX_COUNT: u64 = 10_000_000;
const DEFAULT_IDENTITY_CAP: u64 = 3_000_000;
const MAX_IDENTITY_CAP: u64 = 10_000_000;
const DEFAULT_BATCH: usize = 512;
const DEFAULT_CACHE_KIB: i64 = 8 * 1024;
const DEFAULT_MAX_STORAGE_MB: u64 = 8 * 1024;
const DEFAULT_DISK_RESERVE_MB: u64 = 640;
const DEFAULT_MIN_FREE_GB: u64 = 8;
const ESTIMATED_BYTES_PER_IDENTITY: u64 = 2_048;
const PREPARE_HEADROOM_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_COHORT_PROBES: u64 = 1_000_000;
const MAX_MISSES: u64 = 1_000_000;
const MAX_OPEN_REPEATS: usize = 10;
const MAX_RECLAIM_PASSES: usize = 16;

const RANDOM_START_SALT: u64 = 0x1111_2222_3333_4444;
const CONFLICT_START_SALT: u64 = 0xAAAA_BBBB_CCCC_DDDD;

const IDENTITY_LOOKUP_PLAN_SQL: &str = "SELECT admission_seq FROM identities \
     WHERE project_id = 'p' AND sender_id = 's' AND kind = 1 \
       AND destination_id = 'd' \
       AND client_message_id = x'00000000000000000000000000000000'";
const PENDING_BY_ADMISSION_PLAN_SQL: &str =
    "SELECT stream_seq FROM pending WHERE admission_seq = 1";
const PENDING_BY_STATE_PLAN_SQL: &str =
    "SELECT admission_seq FROM pending WHERE state = 1 ORDER BY admission_seq LIMIT 1";
const PENDING_STREAM_PLAN_SQL: &str = "SELECT admission_seq FROM pending \
     WHERE project_id = 'p' AND kind = 1 AND party_a = 'a' AND party_b = 'b' \
       AND stream_seq = 1";

const USAGE: &str = "\
identity_scale <command> [options]

Commands:
  prepare   Build a synthetic disposable identity dataset.
  measure   Reopen it and measure deterministic identity paths.

Common options:
  --db <path>                 Database path (required).
  --disposable-base <path>    Explicit disposable base directory (required).
                              The database and output must be inside it. The
                              base must not be a source/worktree/git path.
  --min-free-gb <n>           Explicit free-space floor in GiB (default 8).
                              A larger estimate is enforced for large counts.
  --allow-tmpfs               Permit a tmpfs base for a tiny smoke only.
  --allow-unknown-filesystem  Permit a base whose mount type cannot be read.
  --out <path>                Write the JSON evidence to this new file.
  --help                      This message.

prepare:
  --count <n>                 Identities to admit (required, 1..=10000000).
  --identity-cap <n>          Explicit journal identity cap (required,
                              1..=10000000). count must be <= this value.
  --seed <u64>                Deterministic fixture seed (default 42).
  --size-mode <mode>          mix|64|1024|4096|16000 (default mix).
  --batch <n>                 Settlement batch (default 512, 1..=1024).
  --cache-kib <n>             SQLite page cache KiB (default 8192).
  --max-storage-mb <n>        Finite storage cap (default 8192).
  --disk-reserve-mb <n>       Free-space reserve (default 640).
  --vacuum-after <n>          Incremental-vacuum threshold (default 0).
  --diagnostic                Run the explicit full COUNT diagnostic.

measure:
  --seed <u64>                Must match the prepared sidecar.
  --size-mode <mode>          Must match the prepared sidecar.
  --old <n>                   Oldest duplicate identities (default 32).
  --recent <n>                Newest duplicate identities (default 32).
  --random <n>                Deterministic random duplicates (default 256).
  --conflicts <n>             Same-key/different-content conflicts (default 64).
  --misses <n>                Unknown-key point lookups (default 16).
  --open-repeats <n>          Sequential open/close cycles (default 1, 1..=10).
  --cache-kib <n>             SQLite page cache KiB (default 8192).
  --max-storage-mb <n>        Finite storage cap (default 8192).
  --disk-reserve-mb <n>       Free-space reserve (default 640).
  --cap-check                 Exercise typed IdentityCap and known-key-at-cap.
  --new-admit                 Admit one new identity and verify lookup,
                              post-count and reclaim.
  --no-diagnostic             Skip the full COUNT/integrity gate. The run is
                              reported incomplete, never green.
  --no-dbstat                 Skip the dbstat table/index-size scan.

Exit codes: 0 all checks pass and run; 1 failed or incomplete evidence;
2 command-line validation failure.
";

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum Cli {
    Prepare(PrepareArgs),
    Measure(MeasureArgs),
}

#[derive(Debug)]
struct PrepareArgs {
    db: PathBuf,
    disposable_base: PathBuf,
    count: u64,
    identity_cap: u64,
    seed: u64,
    size_mode: SizeMode,
    batch: usize,
    cache_kib: i64,
    max_storage_mb: u64,
    disk_reserve_mb: u64,
    min_free_gb: u64,
    vacuum_after: u64,
    diagnostic: bool,
    allow_tmpfs: bool,
    allow_unknown_filesystem: bool,
    out: Option<PathBuf>,
}

#[derive(Debug)]
struct MeasureArgs {
    db: PathBuf,
    disposable_base: PathBuf,
    seed: Option<u64>,
    size_mode: Option<SizeMode>,
    old: u64,
    recent: u64,
    random: u64,
    conflicts: u64,
    misses: u64,
    open_repeats: usize,
    cache_kib: i64,
    max_storage_mb: u64,
    disk_reserve_mb: u64,
    min_free_gb: u64,
    cap_check: bool,
    new_admit: bool,
    diagnostic: bool,
    dbstat: bool,
    allow_tmpfs: bool,
    allow_unknown_filesystem: bool,
    out: Option<PathBuf>,
}

#[derive(Default)]
struct RawArgs {
    values: BTreeMap<String, String>,
    flags: BTreeSet<String>,
}

fn parse_cli() -> Result<Cli, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        return Err("missing command".into());
    }
    if args[0] == "--help" || args[0] == "-h" {
        print!("{USAGE}");
        std::process::exit(0);
    }
    let command = args[0].clone();
    let rest = &args[1..];
    match command.as_str() {
        "prepare" => parse_prepare(rest).map(Cli::Prepare),
        "measure" => parse_measure(rest).map(Cli::Measure),
        other => Err(format!("unknown command '{other}'")),
    }
}

fn parse_raw(
    rest: &[String],
    value_names: &[&str],
    flag_names: &[&str],
) -> Result<RawArgs, String> {
    let mut raw = RawArgs::default();
    let mut index = 0;
    while index < rest.len() {
        let argument = &rest[index];
        if argument == "--help" || argument == "-h" {
            print!("{USAGE}");
            std::process::exit(0);
        }
        let Some(name) = argument.strip_prefix("--") else {
            return Err(format!("unexpected positional argument '{argument}'"));
        };
        if name.contains('=') {
            return Err(format!("use '--{name}' as two arguments, not '='"));
        }
        if flag_names.contains(&name) {
            if !raw.flags.insert(name.to_string()) {
                return Err(format!("duplicate flag '--{name}'"));
            }
            index += 1;
            continue;
        }
        if value_names.contains(&name) {
            if raw.values.contains_key(name) {
                return Err(format!("duplicate option '--{name}'"));
            }
            let value = rest
                .get(index + 1)
                .ok_or_else(|| format!("'--{name}' needs a value"))?;
            if value.is_empty() {
                return Err(format!("'--{name}' needs a non-empty value"));
            }
            raw.values.insert(name.to_string(), value.clone());
            index += 2;
            continue;
        }
        return Err(format!("unknown option '--{name}'"));
    }
    Ok(raw)
}

fn required_value<'a>(raw: &'a RawArgs, name: &str) -> Result<&'a str, String> {
    raw.values
        .get(name)
        .map(String::as_str)
        .ok_or_else(|| format!("missing required option '--{name}'"))
}

fn optional_value<'a>(raw: &'a RawArgs, name: &str) -> Option<&'a str> {
    raw.values.get(name).map(String::as_str)
}

fn parse_u64(raw: &RawArgs, name: &str, default: Option<u64>) -> Result<u64, String> {
    match optional_value(raw, name) {
        Some(value) => value
            .parse::<u64>()
            .map_err(|error| format!("'--{name}' is not a u64: {error}")),
        None => default.ok_or_else(|| format!("missing required option '--{name}'")),
    }
}

fn parse_usize(raw: &RawArgs, name: &str, default: Option<usize>) -> Result<usize, String> {
    match optional_value(raw, name) {
        Some(value) => value
            .parse::<usize>()
            .map_err(|error| format!("'--{name}' is not a usize: {error}")),
        None => default.ok_or_else(|| format!("missing required option '--{name}'")),
    }
}

fn parse_i64(raw: &RawArgs, name: &str, default: i64) -> Result<i64, String> {
    match optional_value(raw, name) {
        Some(value) => value
            .parse::<i64>()
            .map_err(|error| format!("'--{name}' is not an i64: {error}")),
        None => Ok(default),
    }
}

fn parse_size_mode(raw: &RawArgs) -> Result<Option<SizeMode>, String> {
    optional_value(raw, "size-mode")
        .map(|value| {
            SizeMode::parse(value).ok_or_else(|| {
                format!("'--size-mode' must be mix|64|1024|4096|16000, got '{value}'")
            })
        })
        .transpose()
}

fn parse_out(raw: &RawArgs) -> Option<PathBuf> {
    optional_value(raw, "out").map(PathBuf::from)
}

fn parse_prepare(rest: &[String]) -> Result<PrepareArgs, String> {
    let raw = parse_raw(
        rest,
        &[
            "db",
            "disposable-base",
            "count",
            "identity-cap",
            "seed",
            "size-mode",
            "batch",
            "cache-kib",
            "max-storage-mb",
            "disk-reserve-mb",
            "min-free-gb",
            "vacuum-after",
            "out",
        ],
        &["diagnostic", "allow-tmpfs", "allow-unknown-filesystem"],
    )?;
    let db = PathBuf::from(required_value(&raw, "db")?);
    let disposable_base = PathBuf::from(required_value(&raw, "disposable-base")?);
    let count = parse_u64(&raw, "count", None)?;
    if !(1..=MAX_COUNT).contains(&count) {
        return Err(format!("'--count' must be in 1..={MAX_COUNT}"));
    }
    let identity_cap = parse_u64(&raw, "identity-cap", None)?;
    if !(1..=MAX_IDENTITY_CAP).contains(&identity_cap) {
        return Err(format!(
            "'--identity-cap' must be in 1..={MAX_IDENTITY_CAP}"
        ));
    }
    if count > identity_cap {
        return Err(format!(
            "'--count' {count} exceeds the explicit '--identity-cap' {identity_cap}"
        ));
    }
    let seed = parse_u64(&raw, "seed", Some(42))?;
    let size_mode = parse_size_mode(&raw)?.unwrap_or(SizeMode::Mix);
    let batch = parse_usize(&raw, "batch", Some(DEFAULT_BATCH))?;
    if !(1..=1_024).contains(&batch) {
        return Err("'--batch' must be in 1..=1024".into());
    }
    let cache_kib = parse_i64(&raw, "cache-kib", DEFAULT_CACHE_KIB)?;
    if !(1..=1_048_576).contains(&cache_kib) {
        return Err("'--cache-kib' must be in 1..=1048576".into());
    }
    let max_storage_mb = parse_u64(&raw, "max-storage-mb", Some(DEFAULT_MAX_STORAGE_MB))?;
    if !(256..=1_048_576).contains(&max_storage_mb) {
        return Err("'--max-storage-mb' must be in 256..=1048576".into());
    }
    let disk_reserve_mb = parse_u64(&raw, "disk-reserve-mb", Some(DEFAULT_DISK_RESERVE_MB))?;
    if disk_reserve_mb > 1_048_576 {
        return Err("'--disk-reserve-mb' is too large".into());
    }
    let min_free_gb = parse_u64(&raw, "min-free-gb", Some(DEFAULT_MIN_FREE_GB))?;
    if min_free_gb > 1_000_000 {
        return Err("'--min-free-gb' is too large".into());
    }
    let vacuum_after = parse_u64(&raw, "vacuum-after", Some(0))?;
    Ok(PrepareArgs {
        db,
        disposable_base,
        count,
        identity_cap,
        seed,
        size_mode,
        batch,
        cache_kib,
        max_storage_mb,
        disk_reserve_mb,
        min_free_gb,
        vacuum_after,
        diagnostic: raw.flags.contains("diagnostic"),
        allow_tmpfs: raw.flags.contains("allow-tmpfs"),
        allow_unknown_filesystem: raw.flags.contains("allow-unknown-filesystem"),
        out: parse_out(&raw),
    })
}

fn parse_measure(rest: &[String]) -> Result<MeasureArgs, String> {
    let raw = parse_raw(
        rest,
        &[
            "db",
            "disposable-base",
            "seed",
            "size-mode",
            "old",
            "recent",
            "random",
            "conflicts",
            "misses",
            "open-repeats",
            "cache-kib",
            "max-storage-mb",
            "disk-reserve-mb",
            "min-free-gb",
            "out",
        ],
        &[
            "cap-check",
            "new-admit",
            "no-diagnostic",
            "no-dbstat",
            "allow-tmpfs",
            "allow-unknown-filesystem",
        ],
    )?;
    let db = PathBuf::from(required_value(&raw, "db")?);
    let disposable_base = PathBuf::from(required_value(&raw, "disposable-base")?);
    let seed = optional_value(&raw, "seed")
        .map(|value| {
            value
                .parse::<u64>()
                .map_err(|error| format!("'--seed' is not a u64: {error}"))
        })
        .transpose()?;
    let size_mode = parse_size_mode(&raw)?;
    let old = parse_u64(&raw, "old", Some(32))?;
    let recent = parse_u64(&raw, "recent", Some(32))?;
    let random = parse_u64(&raw, "random", Some(256))?;
    let conflicts = parse_u64(&raw, "conflicts", Some(64))?;
    let misses = parse_u64(&raw, "misses", Some(16))?;
    for (name, value) in [
        ("old", old),
        ("recent", recent),
        ("random", random),
        ("conflicts", conflicts),
    ] {
        if value > MAX_COHORT_PROBES {
            return Err(format!(
                "'--{name}' must be <= {MAX_COHORT_PROBES} to keep the run bounded"
            ));
        }
    }
    if misses > MAX_MISSES {
        return Err(format!("'--misses' must be <= {MAX_MISSES}"));
    }
    let derived_probes = old
        .saturating_add(recent)
        .saturating_add(random)
        .saturating_add(conflicts)
        .saturating_add(misses);
    if derived_probes > 4_000_000 {
        return Err("total probe count is too large; keep it <= 4,000,000".into());
    }
    let open_repeats = parse_usize(&raw, "open-repeats", Some(1))?;
    if !(1..=MAX_OPEN_REPEATS).contains(&open_repeats) {
        return Err(format!(
            "'--open-repeats' must be in 1..={MAX_OPEN_REPEATS}"
        ));
    }
    let cache_kib = parse_i64(&raw, "cache-kib", DEFAULT_CACHE_KIB)?;
    if !(1..=1_048_576).contains(&cache_kib) {
        return Err("'--cache-kib' must be in 1..=1048576".into());
    }
    let max_storage_mb = parse_u64(&raw, "max-storage-mb", Some(DEFAULT_MAX_STORAGE_MB))?;
    if !(256..=1_048_576).contains(&max_storage_mb) {
        return Err("'--max-storage-mb' must be in 256..=1048576".into());
    }
    let disk_reserve_mb = parse_u64(&raw, "disk-reserve-mb", Some(DEFAULT_DISK_RESERVE_MB))?;
    if disk_reserve_mb > 1_048_576 {
        return Err("'--disk-reserve-mb' is too large".into());
    }
    let min_free_gb = parse_u64(&raw, "min-free-gb", Some(DEFAULT_MIN_FREE_GB))?;
    if min_free_gb > 1_000_000 {
        return Err("'--min-free-gb' is too large".into());
    }
    let cap_check = raw.flags.contains("cap-check");
    let new_admit = raw.flags.contains("new-admit");
    if cap_check && new_admit {
        return Err("'--cap-check' and '--new-admit' are mutually exclusive".into());
    }
    Ok(MeasureArgs {
        db,
        disposable_base,
        seed,
        size_mode,
        old,
        recent,
        random,
        conflicts,
        misses,
        open_repeats,
        cache_kib,
        max_storage_mb,
        disk_reserve_mb,
        min_free_gb,
        cap_check,
        new_admit,
        diagnostic: !raw.flags.contains("no-diagnostic"),
        dbstat: !raw.flags.contains("no-dbstat"),
        allow_tmpfs: raw.flags.contains("allow-tmpfs"),
        allow_unknown_filesystem: raw.flags.contains("allow-unknown-filesystem"),
        out: parse_out(&raw),
    })
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

fn main() {
    let cli = match parse_cli() {
        Ok(cli) => cli,
        Err(error) => {
            eprintln!("identity_scale: {error}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    let result = match cli {
        Cli::Prepare(args) => run_prepare(args),
        Cli::Measure(args) => run_measure(args),
    };
    match result {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("identity_scale: {error}");
            std::process::exit(1);
        }
    }
}

// ---------------------------------------------------------------------------
// prepare
// ---------------------------------------------------------------------------

#[derive(Default)]
struct PrepareAcc {
    admitted: u64,
    duplicates: u64,
    settle_ns: u128,
    persist_ns: u128,
    publish_ns: u128,
    reclaim_ns: u128,
    vacuum_ns: u128,
    vacuum_runs: u64,
    maintenance_max_ns: u128,
    reclaimed: u64,
    publication_batches: u64,
    publication_rows: u64,
    persist_hist: LogHist,
    publish_hist: LogHist,
    reclaim_hist: LogHist,
}

fn run_prepare(args: PrepareArgs) -> Result<i32, String> {
    let base = resolve_disposable_base(
        &args.disposable_base,
        args.allow_tmpfs,
        args.allow_unknown_filesystem,
    )?;
    ensure_disposable_path(&args.db, &base)?;
    if let Some(out) = &args.out {
        ensure_disposable_path(out, &base)?;
    }
    let required_free =
        required_prepare_free_bytes(args.count, args.disk_reserve_mb, args.min_free_gb);
    check_base_capacity(&base, required_free)?;

    let meta_path = sidecar_meta_path(&args.db);
    for candidate in [
        args.db.clone(),
        meta_path.clone(),
        sidecar_path(&args.db, "-wal"),
        sidecar_path(&args.db, "-shm"),
    ] {
        if candidate.exists() {
            return Err(format!(
                "prepare refuses an existing database/sidecar; no deletion is attempted: {}",
                candidate.display()
            ));
        }
    }
    if let Some(out) = &args.out
        && out.exists()
    {
        return Err(format!("evidence file already exists: {}", out.display()));
    }
    fs::create_dir_all(&base.base)
        .map_err(|error| format!("create {}: {error}", base.base.display()))?;
    if let Some(parent) = args.db.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create {}: {error}", parent.display()))?;
    }
    if let Some(out) = &args.out
        && let Some(parent) = out.parent()
    {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create {}: {error}", parent.display()))?;
    }

    let started = Instant::now();
    let provenance = Provenance::collect();
    let rss_start = rss_sample();
    let workload = WorkloadConfig {
        seed: args.seed,
        size_mode: args.size_mode,
        duplicate_per_mille: 0,
        duplicate_lag: 1,
    };
    let config = prepare_config(&args);
    let mut journal = Journal::initialize(config)
        .map_err(|error| format!("initialize {}: {error}", args.db.display()))?;
    let rss_after_open = rss_sample();

    let mut hasher = Sha256::new();
    hasher.update(b"peroxo.identity-scale.fixture.v1\0");
    hasher.update(args.seed.to_le_bytes());
    hasher.update(args.size_mode.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(args.count.to_le_bytes());

    let mut acc = PrepareAcc::default();
    let mut scope_mix = ScopeMix::default();
    let mut size_counts: BTreeMap<usize, u64> = BTreeMap::new();
    let mut content_bytes_total = 0u64;
    let mut pending: Vec<SettleBinding> = Vec::with_capacity(args.batch);

    for index in 0..args.count {
        let request = request_for_with(index, &workload);
        hash_request(&mut hasher, index, &request);
        scope_mix.add(classify_scope(&request));
        *size_counts.entry(request.content.len()).or_insert(0) += 1;
        content_bytes_total = content_bytes_total.saturating_add(request.content.len() as u64);
        match journal.admit(request) {
            Ok(AdmitOutcome::Accepted(admission)) => {
                acc.admitted += 1;
                pending.push((
                    admission.admission_seq,
                    admission.server_message_id,
                    admission.payload_fingerprint,
                ));
            }
            Ok(AdmitOutcome::Duplicate(_)) => acc.duplicates += 1,
            Err(error) => {
                return Err(format!(
                    "admission {index} failed after {} accepted: {error}",
                    acc.admitted
                ));
            }
        }
        if pending.len() >= args.batch {
            settle_and_reclaim(&mut journal, &mut pending, &mut acc)?;
        }
    }
    if !pending.is_empty() {
        settle_and_reclaim(&mut journal, &mut pending, &mut acc)?;
    }

    let stats = journal.stats().clone();
    let resource = journal
        .resource_state()
        .map_err(|error| format!("resource state: {error}"))?;
    let pending_incomplete = journal
        .pending_incomplete()
        .map_err(|error| format!("pending incomplete: {error}"))?;
    let pending_quarantined = journal
        .pending_quarantined()
        .map_err(|error| format!("pending quarantined: {error}"))?;
    let identities = (journal.meta().next_admission_seq - 1).max(0) as u64;
    let diagnostic = if args.diagnostic {
        let diagnostic_started = Instant::now();
        let report = journal
            .diagnostic()
            .map_err(|error| format!("diagnostic: {error}"))?;
        Some((report, diagnostic_started.elapsed().as_nanos()))
    } else {
        None
    };
    let runtime = journal
        .runtime()
        .map(ToString::to_string)
        .unwrap_or_default();
    let checkpoint_stats = journal.checkpoint_stats();
    let rss_after_prepare = rss_sample();
    let close_started = Instant::now();
    let close = journal
        .close_with_report()
        .map_err(|error| format!("close: {error}"))?;
    let close_ns = close_started.elapsed().as_nanos();
    let rss_final = rss_sample();
    let before_checkpoint = storage_sample(&args.db);
    let checkpoint = checkpoint_truncate(&args.db)?;
    let after_checkpoint = storage_sample(&args.db);
    let page_stats = open_read_only(&args.db)
        .and_then(|conn| page_stats(&conn))
        .map_err(|error| format!("page stats: {error}"))?;
    let dbstat = {
        let conn = open_read_only(&args.db)?;
        let result = dbstat_sizes(&conn).ok();
        drop(conn);
        result
    };
    let indexes = {
        let conn = open_read_only(&args.db)?;
        let result = index_inventory(&conn).ok();
        drop(conn);
        result
    };

    let fixture_digest = hex(&hasher.finalize());
    let sidecar = Sidecar {
        seed: args.seed,
        size_mode: args.size_mode,
        count: args.count,
        identity_cap: args.identity_cap,
        fixture_digest: fixture_digest.clone(),
        content_bytes_total,
        cache_kib: args.cache_kib,
        batch: args.batch as u64,
        created_at_ms: now_ms(),
    };
    write_sidecar(&meta_path, &sidecar)?;

    let checks = prepare_checks(
        &args,
        identities,
        &acc,
        &stats,
        &resource,
        pending_incomplete,
        pending_quarantined,
        provenance.git_known,
    );
    let pass = checks.iter().all(|(_, value)| *value);
    let status = if pass { "ok" } else { "failed" };
    let evidence_class = provenance.evidence_class();
    let scale_evidence_eligible = pass && provenance.scale_evidence_eligible();

    let json = json_obj(vec![
        ("harness_version", json_str(HARNESS_VERSION)),
        ("mode", json_str("prepare")),
        ("status", json_str(status)),
        ("evidence_class", json_str(&evidence_class)),
        (
            "scale_evidence_eligible",
            json_bool(scale_evidence_eligible),
        ),
        ("generated_at_ms", json_num(now_ms())),
        ("provenance", provenance.to_json()),
        (
            "disposable_base",
            base_json(&base, required_free, args.min_free_gb, args.allow_tmpfs),
        ),
        (
            "fixture",
            fixture_json(
                &args,
                &fixture_digest,
                &scope_mix,
                &size_counts,
                content_bytes_total,
            ),
        ),
        ("config", config_json(&args)),
        (
            "prepared",
            json_obj(vec![
                ("requested", json_num(args.count)),
                ("admitted", json_num(acc.admitted)),
                ("duplicates", json_num(acc.duplicates)),
                ("identities", json_num(identities)),
                ("pending_incomplete", json_num(pending_incomplete)),
                ("pending_quarantined", json_num(pending_quarantined)),
                (
                    "retained_envelope_bytes",
                    json_num(resource.retained_envelope_bytes),
                ),
                (
                    "retained_envelope_records",
                    json_num(resource.retained_envelope_records),
                ),
                (
                    "unsettled_charge_bytes",
                    json_num(resource.unsettled_charge_bytes),
                ),
                ("unsettled_records", json_num(resource.unsettled_records)),
                ("elapsed_ns", json_num(started.elapsed().as_nanos())),
                ("settle_ns", json_num(acc.settle_ns)),
                ("reclaim_ns", json_num(acc.reclaim_ns)),
                ("vacuum_ns", json_num(acc.vacuum_ns)),
                ("vacuum_runs", json_num(acc.vacuum_runs)),
                ("maintenance_max_ns", json_num(acc.maintenance_max_ns)),
                ("reclaimed_rows", json_num(acc.reclaimed)),
                ("stats", stats_json(&stats)),
                ("runtime", json_str(&runtime)),
                ("checkpoint", checkpoint_stats_json(&checkpoint_stats)),
                ("close_ns", json_num(close_ns)),
                ("close_checkpoint", checkpoint_json(&close.checkpoint)),
            ]),
        ),
        ("publication_cost", publication_cost_json(&acc)),
        (
            "rss",
            prepare_rss_json(&rss_start, &rss_after_open, &rss_after_prepare, &rss_final),
        ),
        ("diagnostic", diagnostic_json(diagnostic.as_ref())),
        (
            "storage",
            json_obj(vec![
                ("before_checkpoint", before_checkpoint.to_json()),
                ("after_checkpoint", after_checkpoint.to_json()),
                ("checkpoint_truncate", checkpoint.to_json()),
                ("page_stats", page_stats.to_json()),
                (
                    "per_identity",
                    per_identity_json(&after_checkpoint, &page_stats, identities),
                ),
                ("dbstat", dbstat_json(dbstat.as_ref())),
                ("index_inventory", indexes_json(indexes.as_ref())),
            ]),
        ),
        ("bounded_memory", bounded_memory_json(args.batch)),
        ("checks", bool_map_json(&checks)),
        ("pass", json_bool(pass)),
        ("not_claimed", not_claimed_json()),
    ]);
    emit(args.out.as_ref(), &json)?;
    Ok(if pass { 0 } else { 1 })
}

fn prepare_config(args: &PrepareArgs) -> JournalConfig {
    let mut config = JournalConfig::new(&args.db, AUTHORITY_ID, DATASET_EPOCH);
    config.cache_kib = args.cache_kib;
    config.start_checkpoint = true;
    config.max_storage_bytes = args.max_storage_mb.saturating_mul(1024 * 1024);
    config.disk_reserve_bytes = args.disk_reserve_mb.saturating_mul(1024 * 1024);
    config.max_identities = args.identity_cap;
    config.reclaim_batch = args.batch;
    config.vacuum_after_reclaimed = args.vacuum_after;
    config
}

fn settle_and_reclaim(
    journal: &mut Journal,
    pending: &mut Vec<SettleBinding>,
    acc: &mut PrepareAcc,
) -> Result<(), String> {
    if pending.is_empty() {
        return Ok(());
    }
    let bindings = std::mem::take(pending);
    let batch_rows = bindings.len() as u64;
    let settle_started = Instant::now();
    let persist_started = Instant::now();
    journal
        .mark_persisted(&bindings)
        .map_err(|error| format!("mark_persisted: {error}"))?;
    let persist_ns = persist_started.elapsed().as_nanos();
    let publish_started = Instant::now();
    journal
        .simulate_publish_admissions(&bindings)
        .map_err(|error| format!("simulate_publish_admissions: {error}"))?;
    let publish_ns = publish_started.elapsed().as_nanos();
    acc.persist_ns = acc.persist_ns.saturating_add(persist_ns);
    acc.publish_ns = acc.publish_ns.saturating_add(publish_ns);
    acc.persist_hist
        .add(persist_ns.min(u64::MAX as u128) as u64);
    acc.publish_hist
        .add(publish_ns.min(u64::MAX as u128) as u64);
    acc.publication_batches += 1;
    acc.publication_rows = acc.publication_rows.saturating_add(batch_rows);
    acc.settle_ns = acc
        .settle_ns
        .saturating_add(settle_started.elapsed().as_nanos());

    let mut passes = 0usize;
    loop {
        let reclaim_started = Instant::now();
        let report = journal
            .maintain_with_report()
            .map_err(|error| format!("maintain_with_report: {error}"))?;
        acc.reclaim_hist
            .add(reclaim_started.elapsed().as_nanos().min(u64::MAX as u128) as u64);
        acc.reclaim_ns = acc.reclaim_ns.saturating_add(report.reclaim_ns);
        acc.maintenance_max_ns = acc.maintenance_max_ns.max(report.total_ns);
        if report.vacuum_ran {
            acc.vacuum_runs += 1;
            acc.vacuum_ns = acc.vacuum_ns.saturating_add(report.vacuum_ns);
        }
        acc.reclaimed = acc.reclaimed.saturating_add(report.reclaimed_rows as u64);
        if report.reclaimed_rows == 0 {
            break;
        }
        passes += 1;
        if passes > MAX_RECLAIM_PASSES {
            return Err("reclaim did not drain within the bounded pass count".into());
        }
    }
    *pending = bindings;
    pending.clear();
    Ok(())
}

fn prepare_checks(
    args: &PrepareArgs,
    identities: u64,
    acc: &PrepareAcc,
    stats: &sqlite_journal::journal::JournalStats,
    resource: &sqlite_journal::journal::ResourceState,
    pending_incomplete: i64,
    pending_quarantined: i64,
    git_known: bool,
) -> Vec<(&'static str, bool)> {
    vec![
        ("provenance_git_known", git_known),
        ("all_requests_admitted", acc.admitted == args.count),
        ("no_duplicate_during_prepare", acc.duplicates == 0),
        ("identity_count_matches_requested", identities == args.count),
        ("no_incomplete_pending", pending_incomplete == 0),
        ("no_quarantined_pending", pending_quarantined == 0),
        (
            "all_payloads_reclaimed",
            resource.retained_envelope_records == 0 && resource.unsettled_records == 0,
        ),
        ("stats_accept_count_matches", stats.admits == args.count),
        (
            "stats_persisted_count_matches",
            stats.settled_persisted == args.count,
        ),
        (
            "stats_published_count_matches",
            stats.settled_published == args.count,
        ),
        (
            "stats_reclaimed_count_matches",
            stats.reclaimed == args.count,
        ),
        (
            "publication_rows_match",
            acc.publication_rows == args.count && acc.publication_batches > 0,
        ),
        (
            "identity_cap_at_least_count",
            args.identity_cap >= args.count,
        ),
        ("no_conflicts", stats.conflicts == 0),
        ("no_ambiguous_commits", stats.ambiguous_commits == 0),
        ("no_busy", stats.busy == 0),
        (
            "no_capacity_rejections",
            stats.identity_cap == 0
                && stats.resource_cap == 0
                && stats.storage_cap == 0
                && stats.storage_pressure == 0,
        ),
    ]
}

// ---------------------------------------------------------------------------
// measure
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ScopeMix {
    hot: u64,
    short: u64,
    one_message: u64,
    room: u64,
    other: u64,
}

#[derive(Clone, Copy, Debug)]
enum ScopeClass {
    Hot,
    Short,
    OneMessage,
    Room,
    Other,
}

#[derive(Clone, Copy, Debug)]
enum Selection {
    Range { start: u64 },
    Walk { start: u64, stride: u64, count: u64 },
}

impl Selection {
    fn index(&self, offset: u64) -> u64 {
        match self {
            Selection::Range { start } => start.saturating_add(offset),
            Selection::Walk {
                start,
                stride,
                count,
            } => walk_index(*start, *stride, *count, offset),
        }
    }
}

impl ScopeMix {
    fn add(&mut self, class: ScopeClass) {
        match class {
            ScopeClass::Hot => self.hot += 1,
            ScopeClass::Short => self.short += 1,
            ScopeClass::OneMessage => self.one_message += 1,
            ScopeClass::Room => self.room += 1,
            ScopeClass::Other => self.other += 1,
        }
    }

    fn to_json(&self) -> String {
        json_obj(vec![
            ("hot", json_num(self.hot)),
            ("short", json_num(self.short)),
            ("one_message", json_num(self.one_message)),
            ("room", json_num(self.room)),
            ("other", json_num(self.other)),
        ])
    }
}

fn classify_scope(request: &AdmissionRequest) -> ScopeClass {
    if request.kind == KIND_ROOM {
        return ScopeClass::Room;
    }
    if request.sender_id.starts_with("hot_") {
        ScopeClass::Hot
    } else if request.sender_id.starts_with("short_") {
        ScopeClass::Short
    } else if request.sender_id.starts_with("one_") {
        ScopeClass::OneMessage
    } else {
        ScopeClass::Other
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckState {
    Pass,
    Fail,
    NotRun,
}

impl CheckState {
    fn to_json(self) -> String {
        match self {
            CheckState::Pass => json_str("pass"),
            CheckState::Fail => json_str("fail"),
            CheckState::NotRun => json_str("not_run"),
        }
    }

    fn is_pass(self) -> bool {
        matches!(self, CheckState::Pass)
    }
}

struct DuplicateCohort {
    name: &'static str,
    requested_cli: u64,
    requested: u64,
    looked_up: u64,
    resolved: u64,
    missing: u64,
    mismatches: u64,
    unexpected: u64,
    first_error: Option<String>,
    lookup_hist: LogHist,
    admit_hist: LogHist,
    scopes: ScopeMix,
    description: String,
    indices_digest: String,
}

impl DuplicateCohort {
    fn safe(&self) -> bool {
        self.requested == 0
            || (self.looked_up == self.requested
                && self.resolved == self.requested
                && self.missing == 0
                && self.mismatches == 0
                && self.unexpected == 0)
    }

    fn check(&self) -> CheckState {
        if self.requested == 0 {
            CheckState::NotRun
        } else if self.safe() {
            CheckState::Pass
        } else {
            CheckState::Fail
        }
    }

    fn to_json(&self) -> String {
        json_obj(vec![
            ("name", json_str(self.name)),
            ("requested_cli", json_num(self.requested_cli)),
            ("requested", json_num(self.requested)),
            ("looked_up", json_num(self.looked_up)),
            ("resolved", json_num(self.resolved)),
            ("missing", json_num(self.missing)),
            ("mismatches", json_num(self.mismatches)),
            ("unexpected", json_num(self.unexpected)),
            ("first_error", json_opt_str(self.first_error.as_deref())),
            ("lookup_ns", self.lookup_hist.to_json()),
            ("admit_ns", self.admit_hist.to_json()),
            ("scopes", self.scopes.to_json()),
            ("description", json_str(&self.description)),
            ("indices_digest", json_str(&self.indices_digest)),
            ("check", self.check().to_json()),
            ("pass", json_bool(self.check().is_pass())),
        ])
    }
}

struct ConflictCohort {
    requested_cli: u64,
    requested: u64,
    typed_conflict: u64,
    unexpected: u64,
    missing_lookups: u64,
    canonical_unchanged: u64,
    canonical_changed: u64,
    first_error: Option<String>,
    admit_hist: LogHist,
    verify_hist: LogHist,
    scopes: ScopeMix,
    description: String,
    indices_digest: String,
}

impl ConflictCohort {
    fn safe(&self) -> bool {
        if self.requested_cli == 0 {
            return true;
        }
        self.requested > 0
            && self.typed_conflict == self.requested
            && self.unexpected == 0
            && self.missing_lookups == 0
            && self.canonical_unchanged == self.requested
            && self.canonical_changed == 0
    }

    fn check(&self) -> CheckState {
        if self.requested_cli == 0 || self.requested == 0 {
            CheckState::NotRun
        } else if self.safe() {
            CheckState::Pass
        } else {
            CheckState::Fail
        }
    }

    fn to_json(&self) -> String {
        json_obj(vec![
            ("requested_cli", json_num(self.requested_cli)),
            ("requested", json_num(self.requested)),
            ("typed_conflict", json_num(self.typed_conflict)),
            ("unexpected", json_num(self.unexpected)),
            ("missing_lookups", json_num(self.missing_lookups)),
            ("canonical_unchanged", json_num(self.canonical_unchanged)),
            ("canonical_changed", json_num(self.canonical_changed)),
            ("first_error", json_opt_str(self.first_error.as_deref())),
            ("admit_ns", self.admit_hist.to_json()),
            ("verify_ns", self.verify_hist.to_json()),
            ("scopes", self.scopes.to_json()),
            ("description", json_str(&self.description)),
            ("indices_digest", json_str(&self.indices_digest)),
            ("check", self.check().to_json()),
            ("pass", json_bool(self.check().is_pass())),
        ])
    }
}

struct MissCohort {
    requested: u64,
    none: u64,
    unexpected: u64,
    first_error: Option<String>,
    lookup_hist: LogHist,
    description: String,
}

impl MissCohort {
    fn safe(&self) -> bool {
        self.requested == 0 || (self.none == self.requested && self.unexpected == 0)
    }

    fn check(&self) -> CheckState {
        if self.requested == 0 {
            CheckState::NotRun
        } else if self.safe() {
            CheckState::Pass
        } else {
            CheckState::Fail
        }
    }

    fn to_json(&self) -> String {
        json_obj(vec![
            ("requested", json_num(self.requested)),
            ("none", json_num(self.none)),
            ("unexpected", json_num(self.unexpected)),
            ("first_error", json_opt_str(self.first_error.as_deref())),
            ("lookup_ns", self.lookup_hist.to_json()),
            ("description", json_str(&self.description)),
            ("check", self.check().to_json()),
            ("pass", json_bool(self.check().is_pass())),
        ])
    }
}

#[derive(Default)]
struct CapCheck {
    enabled: bool,
    cap: u64,
    identities_before: i64,
    new_key_index: u64,
    lookup_before: String,
    outcome: String,
    typed_identity_cap: bool,
    lookup_after: String,
    known_duplicate_outcome: String,
    admit_ns: u64,
    duplicate_ns: u64,
    error: Option<String>,
}

impl CapCheck {
    fn safe(&self) -> bool {
        if !self.enabled {
            return true;
        }
        self.typed_identity_cap
            && self.lookup_before == "none"
            && self.lookup_after == "none"
            && self.known_duplicate_outcome == "duplicate"
    }

    fn check(&self) -> CheckState {
        if !self.enabled {
            CheckState::NotRun
        } else if self.safe() {
            CheckState::Pass
        } else {
            CheckState::Fail
        }
    }

    fn to_json(&self) -> String {
        json_obj(vec![
            ("enabled", json_bool(self.enabled)),
            ("cap", json_num(self.cap)),
            ("identities_before", json_num(self.identities_before)),
            ("new_key_index", json_num(self.new_key_index)),
            ("lookup_before", json_str(&self.lookup_before)),
            ("outcome", json_str(&self.outcome)),
            ("typed_identity_cap", json_bool(self.typed_identity_cap)),
            ("lookup_after", json_str(&self.lookup_after)),
            (
                "known_duplicate_outcome",
                json_str(&self.known_duplicate_outcome),
            ),
            ("admit_ns", json_num(self.admit_ns)),
            ("duplicate_ns", json_num(self.duplicate_ns)),
            ("error", json_opt_str(self.error.as_deref())),
            ("check", self.check().to_json()),
            ("pass", json_bool(self.check().is_pass())),
        ])
    }
}

#[derive(Default)]
struct NewAdmit {
    enabled: bool,
    index: u64,
    lookup_before: String,
    outcome: String,
    admission_seq: i64,
    stream_seq: i64,
    identities_before: i64,
    identities_after: i64,
    lookup_after: String,
    postcount_ok: bool,
    admit_ns: u64,
    settle_ns: u64,
    publish_ns: u64,
    reclaim_ns: u64,
    reclaim_passes: u64,
    reclaimed_rows: u64,
    reclaim_ok: bool,
    settle_error: Option<String>,
    publish_error: Option<String>,
    reclaim_error: Option<String>,
    error: Option<String>,
}

impl NewAdmit {
    fn safe(&self) -> bool {
        !self.enabled
            || (self.lookup_before == "none"
                && self.outcome == "accepted"
                && self.lookup_after == "canonical"
                && self.postcount_ok
                && self.settle_error.is_none()
                && self.publish_error.is_none()
                && self.reclaim_error.is_none()
                && self.reclaim_ok)
    }

    fn check(&self) -> CheckState {
        if !self.enabled {
            CheckState::NotRun
        } else if self.safe() {
            CheckState::Pass
        } else {
            CheckState::Fail
        }
    }

    fn to_json(&self) -> String {
        json_obj(vec![
            ("enabled", json_bool(self.enabled)),
            ("index", json_num(self.index)),
            ("lookup_before", json_str(&self.lookup_before)),
            ("outcome", json_str(&self.outcome)),
            ("admission_seq", json_num(self.admission_seq)),
            ("stream_seq", json_num(self.stream_seq)),
            ("identities_before", json_num(self.identities_before)),
            ("identities_after", json_num(self.identities_after)),
            ("lookup_after", json_str(&self.lookup_after)),
            ("postcount_ok", json_bool(self.postcount_ok)),
            ("admit_ns", json_num(self.admit_ns)),
            ("settle_ns", json_num(self.settle_ns)),
            ("publish_ns", json_num(self.publish_ns)),
            ("reclaim_ns", json_num(self.reclaim_ns)),
            ("reclaim_passes", json_num(self.reclaim_passes)),
            ("reclaimed_rows", json_num(self.reclaimed_rows)),
            ("reclaim_ok", json_bool(self.reclaim_ok)),
            ("settle_error", json_opt_str(self.settle_error.as_deref())),
            ("publish_error", json_opt_str(self.publish_error.as_deref())),
            ("reclaim_error", json_opt_str(self.reclaim_error.as_deref())),
            ("error", json_opt_str(self.error.as_deref())),
            ("check", self.check().to_json()),
            ("pass", json_bool(self.check().is_pass())),
        ])
    }
}

struct PlanEvidence {
    label: String,
    kind: &'static str,
    sql: String,
    lines: Vec<String>,
    full_table_scan: bool,
    unbounded_index_scan: bool,
    bounded_intentional_scan: bool,
}

impl PlanEvidence {
    fn new(
        label: &str,
        kind: &'static str,
        sql: &str,
        lines: Vec<String>,
        bounded_intentional: bool,
    ) -> Self {
        let full_table_scan = lines.iter().any(|line| plan_line_is_full_scan(line));
        let index_scan = lines.iter().any(|line| plan_line_is_index_scan(line));
        let unbounded_index_scan =
            index_scan && !bounded_intentional && !sql.to_ascii_uppercase().contains("LIMIT");
        let bounded_intentional_scan = index_scan && !unbounded_index_scan;
        Self {
            label: label.to_string(),
            kind,
            sql: sql.to_string(),
            lines,
            full_table_scan,
            unbounded_index_scan,
            bounded_intentional_scan,
        }
    }

    fn forbidden_scan(&self) -> bool {
        self.full_table_scan || self.unbounded_index_scan
    }

    fn to_json(&self) -> String {
        json_obj(vec![
            ("label", json_str(&self.label)),
            ("kind", json_str(self.kind)),
            (
                "synthetic_explain",
                json_bool(self.kind == "synthetic_explain"),
            ),
            ("executed", json_bool(false)),
            ("cost_measured", json_bool(false)),
            ("sql", json_str(&self.sql)),
            (
                "lines",
                json_array(self.lines.iter().map(|line| json_str(line)).collect()),
            ),
            ("full_table_scan", json_bool(self.full_table_scan)),
            ("unbounded_index_scan", json_bool(self.unbounded_index_scan)),
            (
                "bounded_intentional_scan",
                json_bool(self.bounded_intentional_scan),
            ),
        ])
    }
}

struct PlansEvidence {
    journal_reclaim: PlanEvidence,
    journal_identity_status: PlanEvidence,
    journal_publish_identity_status: PlanEvidence,
    identity_lookup: PlanEvidence,
    pending_by_admission: PlanEvidence,
    pending_by_state: PlanEvidence,
    pending_stream: PlanEvidence,
}

impl PlansEvidence {
    fn core_ok(&self) -> bool {
        !self.journal_reclaim.forbidden_scan()
            && !self.journal_identity_status.forbidden_scan()
            && !self.journal_publish_identity_status.forbidden_scan()
    }

    fn synthetic_ok(&self) -> bool {
        !self.identity_lookup.forbidden_scan()
            && !self.pending_by_admission.forbidden_scan()
            && !self.pending_by_state.forbidden_scan()
            && !self.pending_stream.forbidden_scan()
    }

    fn to_json(&self) -> String {
        json_obj(vec![
            (
                "core",
                json_obj(vec![
                    ("source", json_str("journal.query_plans()")),
                    ("journal_reclaim", self.journal_reclaim.to_json()),
                    (
                        "journal_identity_status",
                        self.journal_identity_status.to_json(),
                    ),
                    (
                        "journal_publish_identity_status",
                        self.journal_publish_identity_status.to_json(),
                    ),
                    ("no_full_or_unbounded_index_scan", json_bool(self.core_ok())),
                ]),
            ),
            (
                "synthetic_explain",
                json_obj(vec![
                    ("not_core_path", json_bool(true)),
                    ("executed", json_bool(false)),
                    ("access_path_only", json_bool(true)),
                    ("cost_measured", json_bool(false)),
                    (
                        "warning",
                        json_str(
                            "literal-parameter EXPLAIN probes; not a core journal path and not a cost measurement",
                        ),
                    ),
                    ("identity_lookup", self.identity_lookup.to_json()),
                    ("pending_by_admission", self.pending_by_admission.to_json()),
                    ("pending_by_state", self.pending_by_state.to_json()),
                    ("pending_stream", self.pending_stream.to_json()),
                    (
                        "no_full_or_unbounded_index_scan",
                        json_bool(self.synthetic_ok()),
                    ),
                ]),
            ),
            ("plan_evidence", json_str("access_path_only")),
            ("cost_measured", json_bool(false)),
        ])
    }
}

fn run_measure(args: MeasureArgs) -> Result<i32, String> {
    let base = resolve_disposable_base(
        &args.disposable_base,
        args.allow_tmpfs,
        args.allow_unknown_filesystem,
    )?;
    ensure_disposable_path(&args.db, &base)?;
    if let Some(out) = &args.out {
        ensure_disposable_path(out, &base)?;
    }
    if !args.db.is_file() {
        return Err(format!(
            "measure requires an existing database: {}",
            args.db.display()
        ));
    }
    let meta_path = sidecar_meta_path(&args.db);
    let sidecar = read_sidecar(&meta_path)?;
    let required_free =
        required_measure_free_bytes(args.disk_reserve_mb, args.min_free_gb, args.new_admit);
    check_base_capacity(&base, required_free)?;
    let seed = match args.seed {
        Some(seed) if seed != sidecar.seed => {
            return Err(format!(
                "'--seed' {seed} does not match prepared seed {}",
                sidecar.seed
            ));
        }
        Some(seed) => seed,
        None => sidecar.seed,
    };
    let size_mode = match args.size_mode {
        Some(mode) if mode != sidecar.size_mode => {
            return Err(format!(
                "'--size-mode' {:?} does not match prepared mode {:?}",
                mode, sidecar.size_mode
            ));
        }
        Some(mode) => mode,
        None => sidecar.size_mode,
    };
    if let Some(out) = &args.out {
        if out.exists() {
            return Err(format!("evidence file already exists: {}", out.display()));
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("create {}: {error}", parent.display()))?;
        }
    }

    let run_started = Instant::now();
    let provenance = Provenance::collect();
    let provenance_ns = run_started.elapsed().as_nanos();
    let probe_started = Instant::now();
    let workload = WorkloadConfig {
        seed,
        size_mode,
        duplicate_per_mille: 0,
        duplicate_lag: 1,
    };
    let identity_cap = if args.new_admit {
        sidecar.count.saturating_add(1)
    } else {
        sidecar.count
    };
    let config = measure_config(&args, identity_cap);
    let rss_start = rss_sample();

    let mut open_samples = Vec::new();
    let mut journal: Option<Journal> = None;
    for repeat in 0..args.open_repeats {
        let open_started = Instant::now();
        let opened = Journal::open_existing(config.clone())
            .map_err(|error| format!("open_existing: {error}"))?;
        let open_ns = open_started.elapsed().as_nanos();
        let report = opened.open_report().clone();
        let storage = storage_sample(&args.db);
        let rss = rss_sample();
        open_samples.push(OpenSample {
            repeat,
            open_ns,
            created: report.created,
            identities: report.identities,
            pending_incomplete: report.pending_incomplete,
            pending_quarantined: report.pending_quarantined,
            corrupt_pending: report.corrupt_pending,
            db_bytes: storage.db_bytes,
            wal_bytes: storage.wal_bytes,
            rss_kb: rss.rss_kb,
        });
        if repeat + 1 == args.open_repeats {
            journal = Some(opened);
        } else {
            opened
                .close()
                .map_err(|error| format!("close after open repeat: {error}"))?;
        }
    }
    let mut journal = journal.ok_or_else(|| "no journal opened".to_string())?;
    let open_report = journal.open_report().clone();
    let open_to_first_probe_ns = probe_started.elapsed().as_nanos();
    let identities = open_report.identities;
    let identity_count_matches = identities == sidecar.count as i64;
    let rss_after_open = rss_sample();

    let mut first_lookup_ns: Option<u64> = None;
    let mut first_duplicate_ns: Option<u64> = None;
    let mut first_duplicate_completed: Option<u128> = None;
    let mut cohorts = Vec::new();
    let mut probe_error: Option<String> = None;

    if identity_count_matches {
        let old_count = args.old.min(sidecar.count);
        let old = run_duplicate_cohort(
            &mut journal,
            &workload,
            "old",
            args.old,
            old_count,
            Selection::Range { start: 0 },
            format!("range=0..{old_count}"),
            &mut first_lookup_ns,
            &mut first_duplicate_ns,
            &mut first_duplicate_completed,
            &probe_started,
        );
        let recent_count = args.recent.min(sidecar.count);
        let recent_start = sidecar.count.saturating_sub(recent_count);
        let recent = run_duplicate_cohort(
            &mut journal,
            &workload,
            "recent",
            args.recent,
            recent_count,
            Selection::Range {
                start: recent_start,
            },
            format!("range={recent_start}..{}", recent_start + recent_count),
            &mut first_lookup_ns,
            &mut first_duplicate_ns,
            &mut first_duplicate_completed,
            &probe_started,
        );
        let (random_start, random_stride, random_count) =
            random_walk(sidecar.count, seed, RANDOM_START_SALT, args.random);
        let random = run_duplicate_cohort(
            &mut journal,
            &workload,
            "random",
            args.random,
            random_count,
            Selection::Walk {
                start: random_start,
                stride: random_stride,
                count: sidecar.count,
            },
            format!("start={random_start} stride={random_stride} probes={random_count}"),
            &mut first_lookup_ns,
            &mut first_duplicate_ns,
            &mut first_duplicate_completed,
            &probe_started,
        );
        let duplicates_safe = old.safe() && recent.safe() && random.safe();
        let duplicates_checked = old.looked_up + recent.looked_up + random.looked_up;
        cohorts.push(old);
        cohorts.push(recent);
        cohorts.push(random);

        let conflict = if duplicates_safe && duplicates_checked > 0 {
            let (conflict_start, conflict_stride, conflict_count) =
                random_walk(sidecar.count, seed, CONFLICT_START_SALT, args.conflicts);
            run_conflict_cohort(
                &mut journal,
                &workload,
                args.conflicts,
                conflict_count,
                conflict_start,
                conflict_stride,
                sidecar.count,
            )
        } else {
            ConflictCohort {
                requested_cli: args.conflicts,
                requested: 0,
                typed_conflict: 0,
                unexpected: 0,
                missing_lookups: 0,
                canonical_unchanged: 0,
                canonical_changed: 0,
                first_error: Some(if !duplicates_safe {
                    "skipped: duplicate preflight did not pass; no conflict write attempted".into()
                } else {
                    "skipped: no duplicate preflight lookups completed".into()
                }),
                admit_hist: LogHist::new(),
                verify_hist: LogHist::new(),
                scopes: ScopeMix::default(),
                description: "skipped".into(),
                indices_digest: String::new(),
            }
        };

        let misses = run_miss_cohort(&mut journal, &workload, sidecar.count, args.misses);

        let mut cap = CapCheck::default();
        if args.cap_check {
            cap = run_cap_check(&mut journal, &workload, sidecar.count, identities);
        }
        let mut new_admit = NewAdmit::default();
        if args.new_admit {
            new_admit = run_new_admit(&mut journal, &workload, sidecar.count, identities);
        }

        let plans = if let Ok(conn) = open_read_only(&args.db) {
            let plans = collect_plans(&conn, &journal);
            drop(conn);
            plans
        } else {
            None
        };
        let indexes = open_read_only(&args.db)
            .ok()
            .and_then(|conn| index_inventory(&conn).ok());
        let dbstat = if args.dbstat {
            open_read_only(&args.db).ok().and_then(|conn| {
                let result = dbstat_sizes(&conn);
                drop(conn);
                result.ok()
            })
        } else {
            None
        };
        let dbstat_error = if args.dbstat && dbstat.is_none() {
            Some("dbstat query failed or is unavailable".to_string())
        } else {
            None
        };
        let page_stats = open_read_only(&args.db)
            .ok()
            .and_then(|conn| page_stats(&conn).ok());
        let (diagnostic, diagnostic_error) = if args.diagnostic {
            let diagnostic_started = Instant::now();
            match journal.diagnostic() {
                Ok(report) => (
                    Some((report, diagnostic_started.elapsed().as_nanos())),
                    None,
                ),
                Err(error) => (None, Some(format!("diagnostic: {error}"))),
            }
        } else {
            (None, None)
        };
        let stats = journal.stats().clone();
        let pending_incomplete = journal.pending_incomplete().unwrap_or(-1);
        let pending_quarantined = journal.pending_quarantined().unwrap_or(-1);
        let resource = journal.resource_state().ok();
        let runtime = journal
            .runtime()
            .map(ToString::to_string)
            .unwrap_or_default();
        let rss_after_probes = rss_sample();
        let storage_before_close = storage_sample(&args.db);
        let close_started = Instant::now();
        journal.close().map_err(|error| format!("close: {error}"))?;
        let close_ns = close_started.elapsed().as_nanos();
        let storage_after_close = storage_sample(&args.db);
        let rss_final = rss_sample();

        let expected_rows =
            sidecar
                .count
                .saturating_add(if args.new_admit && new_admit.outcome == "accepted" {
                    1
                } else {
                    0
                });
        let mut checks = measure_checks(
            identity_count_matches,
            &cohorts,
            &conflict,
            &misses,
            &cap,
            &new_admit,
            plans.as_ref(),
            &open_report,
            resource.as_ref(),
            diagnostic.as_ref(),
            expected_rows,
        );
        if args.diagnostic {
            checks.push((
                "diagnostic_available",
                if diagnostic.is_some() {
                    CheckState::Pass
                } else {
                    CheckState::Fail
                },
            ));
        }
        if pending_incomplete < 0 || pending_quarantined < 0 {
            checks.push(("integrity_queries_available", CheckState::Fail));
        }
        checks.push((
            "provenance_git_known",
            if provenance.git_known {
                CheckState::Pass
            } else {
                CheckState::Fail
            },
        ));
        let (status, pass, pass_count, fail_count, not_run_count, required_not_run_count) =
            summarize_checks(&checks);
        let evidence_class = provenance.evidence_class();
        let scale_evidence_eligible = pass && provenance.scale_evidence_eligible();

        let json = json_obj(vec![
            ("harness_version", json_str(HARNESS_VERSION)),
            ("mode", json_str("measure")),
            ("status", json_str(&status)),
            ("evidence_class", json_str(&evidence_class)),
            (
                "scale_evidence_eligible",
                json_bool(scale_evidence_eligible),
            ),
            ("generated_at_ms", json_num(now_ms())),
            ("provenance", provenance.to_json()),
            (
                "disposable_base",
                base_json(&base, required_free, args.min_free_gb, args.allow_tmpfs),
            ),
            (
                "fixture",
                json_obj(vec![
                    ("seed", json_num(seed)),
                    ("size_mode", json_str(&size_mode.as_str())),
                    ("count", json_num(sidecar.count)),
                    ("fixture_digest", json_str(&sidecar.fixture_digest)),
                    ("content_bytes_total", json_num(sidecar.content_bytes_total)),
                    ("prepared_cache_kib", json_num(sidecar.cache_kib)),
                    ("prepared_batch", json_num(sidecar.batch)),
                    ("prepared_identity_cap", json_num(sidecar.identity_cap)),
                    ("prepared_at_ms", json_num(sidecar.created_at_ms)),
                ]),
            ),
            ("config", measure_config_json(&args, identity_cap)),
            ("restart", open_json(&open_samples, open_report.created)),
            (
                "identity_count_matches_sidecar",
                json_bool(identity_count_matches),
            ),
            (
                "duplicates",
                json_obj(vec![
                    (
                        "cohorts",
                        json_array(cohorts.iter().map(DuplicateCohort::to_json).collect()),
                    ),
                    (
                        "all_pass",
                        json_bool(cohorts.iter().all(|cohort| cohort.check().is_pass())),
                    ),
                    (
                        "any_not_run",
                        json_bool(
                            cohorts
                                .iter()
                                .any(|cohort| cohort.check() == CheckState::NotRun),
                        ),
                    ),
                ]),
            ),
            ("conflicts", conflict.to_json()),
            ("misses", misses.to_json()),
            ("cap_check", cap.to_json()),
            ("new_admit", new_admit.to_json()),
            (
                "plans",
                plans
                    .as_ref()
                    .map(PlansEvidence::to_json)
                    .unwrap_or_else(|| json_obj(vec![("available", json_bool(false))])),
            ),
            (
                "storage",
                json_obj(vec![
                    ("before_close", storage_before_close.to_json()),
                    ("after_close", storage_after_close.to_json()),
                    (
                        "page_stats",
                        page_stats
                            .as_ref()
                            .map(PageStats::to_json)
                            .unwrap_or_else(|| "null".into()),
                    ),
                    ("dbstat", dbstat_json(dbstat.as_ref())),
                    ("dbstat_error", json_opt_str(dbstat_error.as_deref())),
                    ("index_inventory", indexes_json(indexes.as_ref())),
                    (
                        "bytes_per_identity",
                        json_num_f64(if identities > 0 {
                            storage_before_close.db_bytes as f64 / identities as f64
                        } else {
                            0.0
                        }),
                    ),
                    (
                        "per_identity",
                        page_stats
                            .as_ref()
                            .map(|pages| {
                                per_identity_json(
                                    &storage_before_close,
                                    pages,
                                    identities.max(0) as u64,
                                )
                            })
                            .unwrap_or_else(|| "null".into()),
                    ),
                ]),
            ),
            (
                "rss",
                json_obj(vec![
                    ("start_kb", json_num(rss_start.rss_kb)),
                    ("after_open_kb", json_num(rss_after_open.rss_kb)),
                    ("after_probes_kb", json_num(rss_after_probes.rss_kb)),
                    ("final_kb", json_num(rss_final.rss_kb)),
                    ("peak_kb", json_num(rss_final.hwm_kb)),
                    (
                        "growth_kb",
                        json_num(rss_final.rss_kb as i64 - rss_start.rss_kb as i64),
                    ),
                    ("start", rss_start.to_json()),
                    ("after_open", rss_after_open.to_json()),
                    ("after_probes", rss_after_probes.to_json()),
                    ("final", rss_final.to_json()),
                ]),
            ),
            (
                "time",
                json_obj(vec![
                    ("provenance_ns", json_num(provenance_ns)),
                    ("open_to_first_probe_ns", json_num(open_to_first_probe_ns)),
                    ("first_lookup_ns", json_num(first_lookup_ns.unwrap_or(0))),
                    (
                        "first_duplicate_ns",
                        json_num(first_duplicate_ns.unwrap_or(0)),
                    ),
                    (
                        "open_to_first_duplicate_ns",
                        json_num(first_duplicate_completed.unwrap_or(0)),
                    ),
                    ("close_ns", json_num(close_ns)),
                    (
                        "measure_phases_ns",
                        json_num(probe_started.elapsed().as_nanos()),
                    ),
                    (
                        "process_total_ns",
                        json_num(run_started.elapsed().as_nanos()),
                    ),
                ]),
            ),
            ("stats", stats_json(&stats)),
            (
                "integrity",
                json_obj(vec![
                    ("pending_incomplete", json_num(pending_incomplete)),
                    ("pending_quarantined", json_num(pending_quarantined)),
                    ("resource", resource_json(resource.as_ref())),
                    ("diagnostic", diagnostic_json(diagnostic.as_ref())),
                    (
                        "diagnostic_error",
                        json_opt_str(diagnostic_error.as_deref()),
                    ),
                    ("runtime", json_str(&runtime)),
                ]),
            ),
            ("bounded_memory", bounded_memory_json(0)),
            ("checks", check_map_json(&checks)),
            (
                "checks_summary",
                json_obj(vec![
                    ("status", json_str(&status)),
                    ("pass", json_bool(pass)),
                    ("pass_count", json_num(pass_count)),
                    ("fail_count", json_num(fail_count)),
                    ("not_run_count", json_num(not_run_count)),
                    ("required_not_run_count", json_num(required_not_run_count)),
                ]),
            ),
            (
                "failed_checks",
                json_array(
                    checks
                        .iter()
                        .filter(|(_, state)| *state == CheckState::Fail)
                        .map(|(name, _)| json_str(*name))
                        .collect(),
                ),
            ),
            (
                "not_run_checks",
                json_array(
                    checks
                        .iter()
                        .filter(|(_, state)| *state == CheckState::NotRun)
                        .map(|(name, _)| json_str(*name))
                        .collect(),
                ),
            ),
            ("pass", json_bool(pass)),
            ("probe_error", json_opt_str(probe_error.as_deref())),
            ("not_claimed", not_claimed_json()),
        ]);
        emit(args.out.as_ref(), &json)?;
        return Ok(if pass { 0 } else { 1 });
    }

    // The sidecar and database disagree on the identity count. Do not attempt
    // duplicate or conflict admissions: a missing identity could otherwise be
    // inserted as a new one. Only structural evidence is safe here.
    let plans = open_read_only(&args.db)
        .ok()
        .and_then(|conn| collect_plans(&conn, &journal));
    let indexes = open_read_only(&args.db)
        .ok()
        .and_then(|conn| index_inventory(&conn).ok());
    let dbstat = if args.dbstat {
        open_read_only(&args.db).ok().and_then(|conn| {
            let result = dbstat_sizes(&conn);
            drop(conn);
            result.ok()
        })
    } else {
        None
    };
    let page_stats = open_read_only(&args.db)
        .ok()
        .and_then(|conn| page_stats(&conn).ok());
    probe_error = Some(format!(
        "database has {identities} identities but sidecar says {}; re-prepare required",
        sidecar.count
    ));
    let storage_before_close = storage_sample(&args.db);
    let rss_final = rss_sample();
    journal.close().map_err(|error| format!("close: {error}"))?;
    let storage_after_close = storage_sample(&args.db);
    let json = json_obj(vec![
        ("harness_version", json_str(HARNESS_VERSION)),
        ("mode", json_str("measure")),
        ("status", json_str("failed")),
        ("evidence_class", json_str(&provenance.evidence_class())),
        ("scale_evidence_eligible", json_bool(false)),
        ("generated_at_ms", json_num(now_ms())),
        ("provenance", provenance.to_json()),
        (
            "disposable_base",
            base_json(&base, required_free, args.min_free_gb, args.allow_tmpfs),
        ),
        (
            "fixture",
            json_obj(vec![
                ("seed", json_num(seed)),
                ("size_mode", json_str(&size_mode.as_str())),
                ("count", json_num(sidecar.count)),
                ("fixture_digest", json_str(&sidecar.fixture_digest)),
            ]),
        ),
        ("config", measure_config_json(&args, identity_cap)),
        ("restart", open_json(&open_samples, open_report.created)),
        ("identity_count_matches_sidecar", json_bool(false)),
        (
            "duplicates",
            json_obj(vec![
                ("cohorts", "[]".into()),
                ("all_pass", json_bool(false)),
            ]),
        ),
        (
            "conflicts",
            json_obj(vec![("requested", json_num(0)), ("pass", json_bool(false))]),
        ),
        (
            "misses",
            json_obj(vec![("requested", json_num(0)), ("pass", json_bool(false))]),
        ),
        ("cap_check", json_obj(vec![("enabled", json_bool(false))])),
        ("new_admit", json_obj(vec![("enabled", json_bool(false))])),
        (
            "plans",
            plans
                .as_ref()
                .map(PlansEvidence::to_json)
                .unwrap_or_else(|| "null".into()),
        ),
        (
            "storage",
            json_obj(vec![
                ("before_close", storage_before_close.to_json()),
                ("after_close", storage_after_close.to_json()),
                (
                    "page_stats",
                    page_stats
                        .as_ref()
                        .map(PageStats::to_json)
                        .unwrap_or_else(|| "null".into()),
                ),
                ("dbstat", dbstat_json(dbstat.as_ref())),
                ("index_inventory", indexes_json(indexes.as_ref())),
            ]),
        ),
        ("rss", rss_final.to_json()),
        (
            "time",
            json_obj(vec![
                ("provenance_ns", json_num(provenance_ns)),
                (
                    "measure_phases_ns",
                    json_num(probe_started.elapsed().as_nanos()),
                ),
                (
                    "process_total_ns",
                    json_num(run_started.elapsed().as_nanos()),
                ),
            ]),
        ),
        ("bounded_memory", bounded_memory_json(0)),
        ("probe_error", json_opt_str(probe_error.as_deref())),
        ("not_claimed", not_claimed_json()),
        ("pass", json_bool(false)),
    ]);
    emit(args.out.as_ref(), &json)?;
    Ok(1)
}

fn measure_config(args: &MeasureArgs, max_identities: u64) -> JournalConfig {
    let mut config = JournalConfig::new(&args.db, AUTHORITY_ID, DATASET_EPOCH);
    config.cache_kib = args.cache_kib;
    config.start_checkpoint = false;
    config.max_storage_bytes = args.max_storage_mb.saturating_mul(1024 * 1024);
    config.disk_reserve_bytes = args.disk_reserve_mb.saturating_mul(1024 * 1024);
    config.max_identities = max_identities.max(1);
    config.reclaim_batch = 256;
    config
}

fn run_duplicate_cohort(
    journal: &mut Journal,
    workload: &WorkloadConfig,
    name: &'static str,
    requested_cli: u64,
    requested: u64,
    selection: Selection,
    description: String,
    first_lookup_ns: &mut Option<u64>,
    first_duplicate_ns: &mut Option<u64>,
    first_duplicate_completed: &mut Option<u128>,
    measure_started: &Instant,
) -> DuplicateCohort {
    let mut cohort = DuplicateCohort {
        name,
        requested_cli,
        requested,
        looked_up: 0,
        resolved: 0,
        missing: 0,
        mismatches: 0,
        unexpected: 0,
        first_error: None,
        lookup_hist: LogHist::new(),
        admit_hist: LogHist::new(),
        scopes: ScopeMix::default(),
        description,
        indices_digest: String::new(),
    };
    let mut hasher = Sha256::new();
    hasher.update(b"peroxo.identity-scale.duplicate-cohort.v1\0");
    hasher.update(name.as_bytes());
    for offset in 0..requested {
        let index = selection.index(offset);
        hasher.update(index.to_le_bytes());
        let request = request_for_with(index, workload);
        cohort.scopes.add(classify_scope(&request));
        let lookup_started = Instant::now();
        let found = journal.lookup_scope(
            &request.project_id,
            &request.sender_id,
            request.kind,
            &request.destination_id,
            &request.client_message_id,
        );
        let lookup_ns = lookup_started.elapsed().as_nanos() as u64;
        cohort.lookup_hist.add(lookup_ns);
        if first_lookup_ns.is_none() {
            *first_lookup_ns = Some(lookup_ns);
        }
        let lookup = match found {
            Ok(Some(lookup)) => {
                cohort.looked_up += 1;
                lookup
            }
            Ok(None) => {
                cohort.missing += 1;
                if cohort.first_error.is_none() {
                    cohort.first_error = Some(format!("identity {index} was not found"));
                }
                continue;
            }
            Err(error) => {
                cohort.unexpected += 1;
                if cohort.first_error.is_none() {
                    cohort.first_error = Some(format!("lookup {index}: {error}"));
                }
                continue;
            }
        };
        let admit_started = Instant::now();
        let outcome = journal.admit(request);
        let admit_ns = admit_started.elapsed().as_nanos() as u64;
        cohort.admit_hist.add(admit_ns);
        if first_duplicate_ns.is_none() {
            *first_duplicate_ns = Some(admit_ns);
        }
        match outcome {
            Ok(AdmitOutcome::Duplicate(duplicate)) => {
                cohort.resolved += 1;
                if first_duplicate_completed.is_none() {
                    *first_duplicate_completed = Some(measure_started.elapsed().as_nanos());
                }
                if duplicate.admission_seq != lookup.admission_seq
                    || duplicate.stream_seq != lookup.stream_seq
                    || duplicate.server_message_id != lookup.server_message_id
                    || duplicate.payload_fingerprint != lookup.payload_fingerprint
                    || duplicate.canonical_timestamp_ms != lookup.canonical_timestamp_ms
                {
                    cohort.mismatches += 1;
                    if cohort.first_error.is_none() {
                        cohort.first_error = Some(format!(
                            "duplicate {index} did not match the canonical lookup"
                        ));
                    }
                }
            }
            Ok(AdmitOutcome::Accepted(admission)) => {
                cohort.unexpected += 1;
                if cohort.first_error.is_none() {
                    cohort.first_error = Some(format!(
                        "known identity {index} was accepted as new (seq {})",
                        admission.admission_seq
                    ));
                }
            }
            Err(error) => {
                cohort.unexpected += 1;
                if cohort.first_error.is_none() {
                    cohort.first_error = Some(format!("duplicate {index}: {error}"));
                }
            }
        }
    }
    cohort.indices_digest = hex(&hasher.finalize());
    cohort
}

fn run_conflict_cohort(
    journal: &mut Journal,
    workload: &WorkloadConfig,
    requested_cli: u64,
    requested: u64,
    start: u64,
    stride: u64,
    count: u64,
) -> ConflictCohort {
    let mut cohort = ConflictCohort {
        requested_cli,
        requested,
        typed_conflict: 0,
        unexpected: 0,
        missing_lookups: 0,
        canonical_unchanged: 0,
        canonical_changed: 0,
        first_error: None,
        admit_hist: LogHist::new(),
        verify_hist: LogHist::new(),
        scopes: ScopeMix::default(),
        description: format!("start={start} stride={stride} probes={requested}"),
        indices_digest: String::new(),
    };
    let mut hasher = Sha256::new();
    hasher.update(b"peroxo.identity-scale.conflict-cohort.v1\0");
    let mut offset = 0u64;
    while offset < requested {
        let index = walk_index(start, stride, count, offset);
        hasher.update(index.to_le_bytes());
        let original = request_for_with(index, workload);
        cohort.scopes.add(classify_scope(&original));
        let before = journal.lookup_scope(
            &original.project_id,
            &original.sender_id,
            original.kind,
            &original.destination_id,
            &original.client_message_id,
        );
        let before = match before {
            Ok(Some(lookup)) => lookup,
            Ok(None) => {
                cohort.missing_lookups += 1;
                if cohort.first_error.is_none() {
                    cohort.first_error = Some(format!("conflict target {index} was not found"));
                }
                offset += 1;
                continue;
            }
            Err(error) => {
                cohort.unexpected += 1;
                if cohort.first_error.is_none() {
                    cohort.first_error = Some(format!("conflict lookup {index}: {error}"));
                }
                offset += 1;
                continue;
            }
        };
        let conflicting = conflicting_request_with(index, workload);
        let admit_started = Instant::now();
        let outcome = journal.admit(conflicting);
        cohort
            .admit_hist
            .add(admit_started.elapsed().as_nanos() as u64);
        match outcome {
            Err(JournalError::Conflict { client_message_id })
                if client_message_id == original.client_message_id =>
            {
                cohort.typed_conflict += 1;
            }
            Err(error) => {
                cohort.unexpected += 1;
                if cohort.first_error.is_none() {
                    cohort.first_error = Some(format!("conflict {index}: {error}"));
                }
            }
            Ok(outcome) => {
                cohort.unexpected += 1;
                if cohort.first_error.is_none() {
                    cohort.first_error = Some(format!("conflict {index} returned {outcome:?}"));
                }
            }
        }
        let verify_started = Instant::now();
        let after = journal.lookup_scope(
            &original.project_id,
            &original.sender_id,
            original.kind,
            &original.destination_id,
            &original.client_message_id,
        );
        cohort
            .verify_hist
            .add(verify_started.elapsed().as_nanos() as u64);
        match after {
            Ok(Some(lookup))
                if lookup.admission_seq == before.admission_seq
                    && lookup.stream_seq == before.stream_seq
                    && lookup.server_message_id == before.server_message_id
                    && lookup.payload_fingerprint == before.payload_fingerprint
                    && lookup.canonical_timestamp_ms == before.canonical_timestamp_ms =>
            {
                cohort.canonical_unchanged += 1;
            }
            Ok(Some(_)) => {
                cohort.canonical_changed += 1;
                if cohort.first_error.is_none() {
                    cohort.first_error =
                        Some(format!("conflict {index} changed the canonical binding"));
                }
            }
            Ok(None) => {
                cohort.canonical_changed += 1;
                if cohort.first_error.is_none() {
                    cohort.first_error = Some(format!("conflict {index} lost the binding"));
                }
            }
            Err(error) => {
                cohort.unexpected += 1;
                if cohort.first_error.is_none() {
                    cohort.first_error = Some(format!("conflict verify {index}: {error}"));
                }
            }
        }
        offset += 1;
    }
    cohort.indices_digest = hex(&hasher.finalize());
    cohort
}

fn run_miss_cohort(
    journal: &mut Journal,
    workload: &WorkloadConfig,
    count: u64,
    requested: u64,
) -> MissCohort {
    let start = count.saturating_add(1);
    let mut cohort = MissCohort {
        requested,
        none: 0,
        unexpected: 0,
        first_error: None,
        lookup_hist: LogHist::new(),
        description: format!("start={start} probes={requested}"),
    };
    for offset in 0..requested {
        let index = start.saturating_add(offset);
        let request = request_for_with(index, workload);
        let started = Instant::now();
        let result = journal.lookup_scope(
            &request.project_id,
            &request.sender_id,
            request.kind,
            &request.destination_id,
            &request.client_message_id,
        );
        cohort.lookup_hist.add(started.elapsed().as_nanos() as u64);
        match result {
            Ok(None) => cohort.none += 1,
            Ok(Some(_)) => {
                cohort.unexpected += 1;
                if cohort.first_error.is_none() {
                    cohort.first_error = Some(format!("unknown key {index} unexpectedly resolved"));
                }
            }
            Err(error) => {
                cohort.unexpected += 1;
                if cohort.first_error.is_none() {
                    cohort.first_error = Some(format!("miss lookup {index}: {error}"));
                }
            }
        }
    }
    cohort
}

fn run_cap_check(
    journal: &mut Journal,
    workload: &WorkloadConfig,
    count: u64,
    identities: i64,
) -> CapCheck {
    let mut result = CapCheck {
        enabled: true,
        cap: count,
        identities_before: identities,
        new_key_index: count,
        ..CapCheck::default()
    };
    let new_request = request_for_with(count, workload);
    let before = journal.lookup_scope(
        &new_request.project_id,
        &new_request.sender_id,
        new_request.kind,
        &new_request.destination_id,
        &new_request.client_message_id,
    );
    result.lookup_before = match before {
        Ok(None) => "none".into(),
        Ok(Some(_)) => "unexpectedly_present".into(),
        Err(error) => format!("error: {error}"),
    };
    let admit_started = Instant::now();
    let outcome = journal.admit(new_request);
    result.admit_ns = admit_started.elapsed().as_nanos() as u64;
    match outcome {
        Err(JournalError::IdentityCap { identities, cap }) => {
            result.outcome = format!("identity_cap(identities={identities},cap={cap})");
            result.typed_identity_cap = identities == count && cap == count;
        }
        Err(error) => result.outcome = format!("unexpected_error: {error}"),
        Ok(outcome) => {
            result.outcome = format!("unexpected_outcome: {outcome:?}");
            result.error = Some("new identity was not rejected at the cap".into());
        }
    }
    let new_request = request_for_with(count, workload);
    let after = journal.lookup_scope(
        &new_request.project_id,
        &new_request.sender_id,
        new_request.kind,
        &new_request.destination_id,
        &new_request.client_message_id,
    );
    result.lookup_after = match after {
        Ok(None) => "none".into(),
        Ok(Some(_)) => "unexpectedly_present".into(),
        Err(error) => format!("error: {error}"),
    };
    let known = request_for_with(0, workload);
    let duplicate_started = Instant::now();
    let duplicate = journal.admit(known);
    result.duplicate_ns = duplicate_started.elapsed().as_nanos() as u64;
    result.known_duplicate_outcome = match duplicate {
        Ok(AdmitOutcome::Duplicate(_)) => "duplicate".into(),
        Ok(other) => format!("unexpected: {other:?}"),
        Err(error) => format!("error: {error}"),
    };
    if !result.typed_identity_cap && result.error.is_none() {
        result.error = Some("identity cap did not produce the typed rejection".into());
    }
    result
}

fn run_new_admit(
    journal: &mut Journal,
    workload: &WorkloadConfig,
    count: u64,
    identities_before: i64,
) -> NewAdmit {
    let mut result = NewAdmit {
        enabled: true,
        index: count,
        identities_before,
        identities_after: identities_before,
        ..NewAdmit::default()
    };
    let request = request_for_with(count, workload);
    let before = journal.lookup_scope(
        &request.project_id,
        &request.sender_id,
        request.kind,
        &request.destination_id,
        &request.client_message_id,
    );
    result.lookup_before = match before {
        Ok(None) => "none".into(),
        Ok(Some(_)) => "unexpectedly_present".into(),
        Err(error) => format!("error: {error}"),
    };
    if result.lookup_before != "none" {
        result.error = Some("new-admit key was not absent before the admission".into());
        return result;
    }
    let request = request_for_with(count, workload);
    let admit_started = Instant::now();
    let outcome = journal.admit(request);
    result.admit_ns = admit_started.elapsed().as_nanos() as u64;
    match outcome {
        Ok(AdmitOutcome::Accepted(admission)) => {
            result.outcome = "accepted".into();
            result.admission_seq = admission.admission_seq;
            result.stream_seq = admission.stream_seq;
            result.identities_after = (journal.meta().next_admission_seq - 1).max(0);
            result.postcount_ok = result.identities_after == identities_before + 1;
            let request = request_for_with(count, workload);
            let after = journal.lookup_scope(
                &request.project_id,
                &request.sender_id,
                request.kind,
                &request.destination_id,
                &request.client_message_id,
            );
            result.lookup_after = match after {
                Ok(Some(lookup))
                    if lookup.admission_seq == admission.admission_seq
                        && lookup.server_message_id == admission.server_message_id
                        && lookup.payload_fingerprint == admission.payload_fingerprint
                        && lookup.canonical_timestamp_ms == admission.canonical_timestamp_ms =>
                {
                    "canonical".into()
                }
                Ok(Some(_)) => "mismatch".into(),
                Ok(None) => "missing".into(),
                Err(error) => format!("error: {error}"),
            };
            let binding: SettleBinding = (
                admission.admission_seq,
                admission.server_message_id,
                admission.payload_fingerprint,
            );
            let persist_started = Instant::now();
            if let Err(error) = journal.mark_persisted(&[binding]) {
                result.settle_error = Some(format!("mark_persisted: {error}"));
                result.settle_ns = persist_started.elapsed().as_nanos() as u64;
                return result;
            }
            let persist_ns = persist_started.elapsed().as_nanos();
            let publish_started = Instant::now();
            if let Err(error) = journal.simulate_publish_admissions(&[binding]) {
                result.publish_error = Some(format!("simulate_publish_admissions: {error}"));
                result.settle_ns =
                    persist_ns.saturating_add(publish_started.elapsed().as_nanos()) as u64;
                return result;
            }
            result.publish_ns = publish_started.elapsed().as_nanos() as u64;
            result.settle_ns = persist_ns.saturating_add(result.publish_ns as u128) as u64;
            let reclaim_started = Instant::now();
            for _ in 0..MAX_RECLAIM_PASSES {
                match journal.reclaim() {
                    Ok(0) => break,
                    Ok(rows) => {
                        result.reclaim_passes += 1;
                        result.reclaimed_rows = result.reclaimed_rows.saturating_add(rows as u64);
                    }
                    Err(error) => {
                        result.reclaim_error = Some(format!("{error}"));
                        break;
                    }
                }
            }
            result.reclaim_ns = reclaim_started.elapsed().as_nanos() as u64;
            match journal.resource_state() {
                Ok(resource) => {
                    result.reclaim_ok = result.reclaimed_rows > 0
                        && resource.retained_envelope_records == 0
                        && resource.unsettled_records == 0;
                }
                Err(error) => {
                    result.reclaim_error = Some(format!("resource_state: {error}"));
                }
            }
        }
        Ok(AdmitOutcome::Duplicate(admission)) => {
            result.outcome = "duplicate".into();
            result.admission_seq = admission.admission_seq;
            result.stream_seq = admission.stream_seq;
            result.error = Some("new key unexpectedly resolved as a duplicate".into());
        }
        Err(error) => {
            result.outcome = "rejected".into();
            result.error = Some(format!("{error}"));
        }
    }
    result
}

fn measure_checks(
    identity_count_matches: bool,
    cohorts: &[DuplicateCohort],
    conflict: &ConflictCohort,
    misses: &MissCohort,
    cap: &CapCheck,
    new_admit: &NewAdmit,
    plans: Option<&PlansEvidence>,
    open_report: &sqlite_journal::journal::OpenReport,
    resource: Option<&sqlite_journal::journal::ResourceState>,
    diagnostic: Option<&(sqlite_journal::journal::IntegrityReport, u128)>,
    sidecar_count: u64,
) -> Vec<(&'static str, CheckState)> {
    let mut checks = Vec::new();
    checks.push((
        "identity_count_matches_sidecar",
        if identity_count_matches {
            CheckState::Pass
        } else {
            CheckState::Fail
        },
    ));
    checks.push((
        "old_duplicates_all_resolved",
        cohorts
            .first()
            .map(DuplicateCohort::check)
            .unwrap_or(CheckState::NotRun),
    ));
    checks.push((
        "recent_duplicates_all_resolved",
        cohorts
            .get(1)
            .map(DuplicateCohort::check)
            .unwrap_or(CheckState::NotRun),
    ));
    checks.push((
        "random_duplicates_all_resolved",
        cohorts
            .get(2)
            .map(DuplicateCohort::check)
            .unwrap_or(CheckState::NotRun),
    ));
    checks.push(("conflicts_all_typed", conflict.check()));
    checks.push(("misses_all_none", misses.check()));
    checks.push(("cap_check_pass", cap.check()));
    checks.push(("new_admit_pass", new_admit.check()));
    checks.push((
        "open_pending_incomplete_zero",
        if open_report.pending_incomplete == 0 {
            CheckState::Pass
        } else {
            CheckState::Fail
        },
    ));
    checks.push((
        "open_pending_quarantined_zero",
        if open_report.pending_quarantined == 0 {
            CheckState::Pass
        } else {
            CheckState::Fail
        },
    ));
    checks.push((
        "open_corrupt_pending_zero",
        if open_report.corrupt_pending == 0 {
            CheckState::Pass
        } else {
            CheckState::Fail
        },
    ));
    checks.push((
        "resource_retained_envelope_zero",
        match resource {
            Some(resource) if resource.retained_envelope_records == 0 => CheckState::Pass,
            Some(_) => CheckState::Fail,
            None => CheckState::Fail,
        },
    ));
    checks.push((
        "resource_unsettled_zero",
        match resource {
            Some(resource) if resource.unsettled_records == 0 => CheckState::Pass,
            Some(_) => CheckState::Fail,
            None => CheckState::Fail,
        },
    ));
    if let Some((report, _)) = diagnostic {
        checks.push((
            "diagnostic_identity_rows_match",
            if report.identity_rows == sidecar_count as i64
                && report.pending_rows == sidecar_count as i64
            {
                CheckState::Pass
            } else {
                CheckState::Fail
            },
        ));
        checks.push((
            "diagnostic_published_rows_match",
            if report.published_rows == sidecar_count as i64 {
                CheckState::Pass
            } else {
                CheckState::Fail
            },
        ));
        checks.push((
            "diagnostic_no_incomplete",
            if report.incomplete_rows == 0 {
                CheckState::Pass
            } else {
                CheckState::Fail
            },
        ));
        checks.push((
            "diagnostic_no_quarantine",
            if report.quarantined_rows == 0 {
                CheckState::Pass
            } else {
                CheckState::Fail
            },
        ));
        checks.push((
            "diagnostic_no_published_beyond_watermark",
            if report.published_beyond_watermark == 0 {
                CheckState::Pass
            } else {
                CheckState::Fail
            },
        ));
        checks.push((
            "diagnostic_stream_counters_match",
            if report.stream_counter_mismatches == 0 {
                CheckState::Pass
            } else {
                CheckState::Fail
            },
        ));
        checks.push((
            "diagnostic_retained_envelope_zero",
            if report.retained_envelope_records == 0 {
                CheckState::Pass
            } else {
                CheckState::Fail
            },
        ));
        checks.push((
            "diagnostic_unsettled_zero",
            if report.unsettled_records == 0 {
                CheckState::Pass
            } else {
                CheckState::Fail
            },
        ));
    } else {
        for name in [
            "diagnostic_identity_rows_match",
            "diagnostic_published_rows_match",
            "diagnostic_no_incomplete",
            "diagnostic_no_quarantine",
            "diagnostic_no_published_beyond_watermark",
            "diagnostic_stream_counters_match",
            "diagnostic_retained_envelope_zero",
            "diagnostic_unsettled_zero",
        ] {
            checks.push((name, CheckState::NotRun));
        }
    }
    checks.push((
        "query_plans_core_no_full_or_unbounded_index_scan",
        plans
            .map(|plans| {
                if plans.core_ok() {
                    CheckState::Pass
                } else {
                    CheckState::Fail
                }
            })
            .unwrap_or(CheckState::NotRun),
    ));
    checks.push((
        "synthetic_explain_no_forbidden_scan",
        plans
            .map(|plans| {
                if plans.synthetic_ok() {
                    CheckState::Pass
                } else {
                    CheckState::Fail
                }
            })
            .unwrap_or(CheckState::NotRun),
    ));
    checks
}

fn optional_check(name: &str) -> bool {
    matches!(
        name,
        "new_admit_pass" | "synthetic_explain_no_forbidden_scan"
    )
}

fn summarize_checks(
    checks: &[(&'static str, CheckState)],
) -> (String, bool, usize, usize, usize, usize) {
    let pass_count = checks
        .iter()
        .filter(|(_, state)| *state == CheckState::Pass)
        .count();
    let fail_count = checks
        .iter()
        .filter(|(_, state)| *state == CheckState::Fail)
        .count();
    let not_run_count = checks
        .iter()
        .filter(|(_, state)| *state == CheckState::NotRun)
        .count();
    let required_not_run_count = checks
        .iter()
        .filter(|(name, state)| *state == CheckState::NotRun && !optional_check(*name))
        .count();
    let status = if fail_count > 0 {
        "failed"
    } else if required_not_run_count > 0 {
        "incomplete"
    } else {
        "ok"
    };
    (
        status.to_string(),
        status == "ok",
        pass_count,
        fail_count,
        not_run_count,
        required_not_run_count,
    )
}

// ---------------------------------------------------------------------------
// Indices / walking
// ---------------------------------------------------------------------------

fn random_walk(count: u64, seed: u64, salt: u64, requested: u64) -> (u64, u64, u64) {
    if count == 0 {
        return (0, 1, 0);
    }
    let probes = requested.min(count);
    let start = splitmix64(seed ^ salt) % count;
    let mut stride = splitmix64(seed ^ salt.rotate_left(17)) % count;
    if stride == 0 {
        stride = 1;
    }
    while gcd(stride, count) != 1 {
        stride = (stride + 1) % count;
        if stride == 0 {
            stride = 1;
        }
    }
    (start, stride, probes)
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let next = a % b;
        a = b;
        b = next;
    }
    a
}

fn walk_index(start: u64, stride: u64, count: u64, offset: u64) -> u64 {
    if count == 0 {
        return 0;
    }
    ((start as u128 + offset as u128 * stride as u128) % count as u128) as u64
}

// ---------------------------------------------------------------------------
// Evidence helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct OpenSample {
    repeat: usize,
    open_ns: u128,
    created: bool,
    identities: i64,
    pending_incomplete: i64,
    pending_quarantined: i64,
    corrupt_pending: i64,
    db_bytes: u64,
    wal_bytes: u64,
    rss_kb: u64,
}

fn open_json(samples: &[OpenSample], created: bool) -> String {
    let sample_count = samples.len() as u64;
    let values = samples
        .iter()
        .map(|sample| {
            json_obj(vec![
                ("repeat", json_num(sample.repeat)),
                ("open_ns", json_num(sample.open_ns)),
                ("created", json_bool(sample.created)),
                ("identities", json_num(sample.identities)),
                ("pending_incomplete", json_num(sample.pending_incomplete)),
                ("pending_quarantined", json_num(sample.pending_quarantined)),
                ("corrupt_pending", json_num(sample.corrupt_pending)),
                ("db_bytes", json_num(sample.db_bytes)),
                ("wal_bytes", json_num(sample.wal_bytes)),
                ("rss_kb", json_num(sample.rss_kb)),
            ])
        })
        .collect::<Vec<_>>();
    let last = values.last().cloned().unwrap_or_else(|| "null".into());
    json_obj(vec![
        ("samples", json_array(values)),
        ("last", last),
        ("created", json_bool(created)),
        ("separate_process", json_bool(true)),
        ("open_repeats", json_num(sample_count)),
    ])
}

#[derive(Clone, Copy, Debug, Default)]
struct RssSample {
    rss_kb: u64,
    hwm_kb: u64,
    peak_kb: u64,
    size_kb: u64,
}

impl RssSample {
    fn to_json(self) -> String {
        json_obj(vec![
            ("rss_kb", json_num(self.rss_kb)),
            ("hwm_kb", json_num(self.hwm_kb)),
            ("peak_kb", json_num(self.peak_kb)),
            ("size_kb", json_num(self.size_kb)),
        ])
    }
}

fn rss_sample() -> RssSample {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    RssSample {
        rss_kb: proc_kb(&status, "VmRSS:"),
        hwm_kb: proc_kb(&status, "VmHWM:"),
        peak_kb: proc_kb(&status, "VmPeak:"),
        size_kb: proc_kb(&status, "VmSize:"),
    }
}

fn proc_kb(status: &str, key: &str) -> u64 {
    status
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

#[derive(Clone, Debug, Default)]
struct StorageSample {
    db_bytes: u64,
    wal_bytes: u64,
    shm_bytes: u64,
    total_bytes: u64,
    free_bytes: u64,
    free_known: bool,
}

impl StorageSample {
    fn to_json(&self) -> String {
        json_obj(vec![
            ("db_bytes", json_num(self.db_bytes)),
            ("wal_bytes", json_num(self.wal_bytes)),
            ("shm_bytes", json_num(self.shm_bytes)),
            ("total_bytes", json_num(self.total_bytes)),
            ("free_bytes", json_num(self.free_bytes)),
            ("free_known", json_bool(self.free_known)),
        ])
    }
}

fn storage_sample(db: &Path) -> StorageSample {
    let db_bytes = file_size(db);
    let wal_bytes = file_size(&sidecar_path(db, "-wal"));
    let shm_bytes = file_size(&sidecar_path(db, "-shm"));
    let (free_bytes, free_known) = match free_disk_bytes(db) {
        Ok(bytes) => (bytes, true),
        Err(_) => (0, false),
    };
    StorageSample {
        db_bytes,
        wal_bytes,
        shm_bytes,
        total_bytes: db_bytes.saturating_add(wal_bytes).saturating_add(shm_bytes),
        free_bytes,
        free_known,
    }
}

#[derive(Clone, Debug, Default)]
struct PageStats {
    page_size: i64,
    page_count: i64,
    freelist_count: i64,
    used_bytes: u64,
    freelist_bytes: u64,
    journal_mode: String,
    auto_vacuum: i64,
    schema_version: i64,
    user_version: i64,
    application_id: i64,
}

impl PageStats {
    fn to_json(&self) -> String {
        json_obj(vec![
            ("page_size", json_num(self.page_size)),
            ("page_count", json_num(self.page_count)),
            ("freelist_count", json_num(self.freelist_count)),
            ("used_bytes", json_num(self.used_bytes)),
            ("freelist_bytes", json_num(self.freelist_bytes)),
            ("journal_mode", json_str(&self.journal_mode)),
            ("auto_vacuum", json_num(self.auto_vacuum)),
            ("schema_version", json_num(self.schema_version)),
            ("user_version", json_num(self.user_version)),
            ("application_id", json_num(self.application_id)),
        ])
    }
}

fn page_stats(connection: &Connection) -> Result<PageStats, String> {
    let pragma = |name: &str| -> Result<i64, String> {
        connection
            .query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
            .map_err(|error| format!("PRAGMA {name}: {error}"))
    };
    let page_size = pragma("page_size")?;
    let page_count = pragma("page_count")?;
    let freelist_count = pragma("freelist_count")?;
    let journal_mode: String = connection
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .map_err(|error| format!("PRAGMA journal_mode: {error}"))?;
    let auto_vacuum = pragma("auto_vacuum")?;
    let schema_version = pragma("schema_version")?;
    let user_version = pragma("user_version")?;
    let application_id = pragma("application_id")?;
    let used_pages = (page_count - freelist_count).max(0) as u64;
    let free_pages = freelist_count.max(0) as u64;
    let page = page_size.max(1) as u64;
    Ok(PageStats {
        page_size,
        page_count,
        freelist_count,
        used_bytes: used_pages.saturating_mul(page),
        freelist_bytes: free_pages.saturating_mul(page),
        journal_mode,
        auto_vacuum,
        schema_version,
        user_version,
        application_id,
    })
}

fn plan_line_is_full_scan(line: &str) -> bool {
    let upper = line.to_ascii_uppercase();
    let starts_with_scan = upper.starts_with("SCAN ");
    if !starts_with_scan || upper.contains(" USING ") {
        return false;
    }
    upper.contains("IDENTITIES")
        || upper.contains("PENDING")
        || upper == "SCAN P"
        || upper.starts_with("SCAN P ")
        || upper == "SCAN S"
        || upper.starts_with("SCAN S ")
}

fn plan_line_is_index_scan(line: &str) -> bool {
    let upper = line.to_ascii_uppercase();
    upper.starts_with("SCAN ")
        && upper.contains(" USING ")
        && (upper.contains("IDENTITIES")
            || upper.contains("PENDING")
            || upper == "SCAN P"
            || upper.starts_with("SCAN P ")
            || upper == "SCAN S"
            || upper.starts_with("SCAN S "))
}

fn collect_plans(connection: &Connection, journal: &Journal) -> Option<PlansEvidence> {
    let library = journal.query_plans().ok()?;
    let core = |label: &str, lines: Vec<String>, bounded_intentional: bool| {
        PlanEvidence::new(
            label,
            "core",
            "journal.query_plans()",
            lines,
            bounded_intentional,
        )
    };
    let synthetic = |label: &str, sql: &str| -> Option<PlanEvidence> {
        let lines = explain_query_plan(connection, sql).ok()?;
        Some(PlanEvidence::new(
            label,
            "synthetic_explain",
            sql,
            lines,
            false,
        ))
    };
    Some(PlansEvidence {
        journal_reclaim: core("journal.query_plans().reclaim", library.reclaim, true),
        journal_identity_status: core(
            "journal.query_plans().identity_status",
            library.identity_status,
            false,
        ),
        journal_publish_identity_status: core(
            "journal.query_plans().publish_identity_status",
            library.publish_identity_status,
            false,
        ),
        identity_lookup: synthetic("identity_lookup", IDENTITY_LOOKUP_PLAN_SQL)?,
        pending_by_admission: synthetic("pending_by_admission", PENDING_BY_ADMISSION_PLAN_SQL)?,
        pending_by_state: synthetic("pending_by_state", PENDING_BY_STATE_PLAN_SQL)?,
        pending_stream: synthetic("pending_stream", PENDING_STREAM_PLAN_SQL)?,
    })
}

fn explain_query_plan(connection: &Connection, sql: &str) -> Result<Vec<String>, String> {
    let mut statement = connection
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .map_err(|error| format!("prepare EXPLAIN QUERY PLAN: {error}"))?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(3))
        .map_err(|error| format!("query EXPLAIN QUERY PLAN: {error}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("read EXPLAIN QUERY PLAN: {error}"))
}

fn dbstat_sizes(connection: &Connection) -> Result<BTreeMap<String, u64>, String> {
    let mut statement = connection
        .prepare("SELECT name, pgsize FROM dbstat")
        .map_err(|error| format!("prepare dbstat: {error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(|error| format!("query dbstat: {error}"))?;
    let mut sizes = BTreeMap::new();
    for row in rows {
        let (name, bytes) = row.map_err(|error| format!("read dbstat: {error}"))?;
        *sizes.entry(name).or_insert(0u64) += bytes.max(0) as u64;
    }
    Ok(sizes)
}

#[derive(Clone, Debug)]
struct IndexInfo {
    table: String,
    name: String,
    unique: bool,
    partial: bool,
    columns: Vec<String>,
}

fn index_inventory(connection: &Connection) -> Result<Vec<IndexInfo>, String> {
    let mut out = Vec::new();
    for table in ["identities", "pending", "streams"] {
        let mut statement = connection
            .prepare(&format!("PRAGMA index_list('{table}')"))
            .map_err(|error| format!("index_list({table}): {error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .map_err(|error| format!("index_list rows({table}): {error}"))?;
        for row in rows {
            let (name, unique, partial) =
                row.map_err(|error| format!("index_list({table}): {error}"))?;
            let mut info = connection
                .prepare(&format!("PRAGMA index_info('{name}')"))
                .map_err(|error| format!("index_info({name}): {error}"))?;
            let columns = info
                .query_map([], |row| row.get::<_, String>(2))
                .map_err(|error| format!("index_info rows({name}): {error}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| format!("index_info read({name}): {error}"))?;
            out.push(IndexInfo {
                table: table.to_string(),
                name,
                unique: unique != 0,
                partial: partial != 0,
                columns,
            });
        }
    }
    Ok(out)
}

fn dbstat_json(sizes: Option<&BTreeMap<String, u64>>) -> String {
    match sizes {
        Some(sizes) => {
            let fields = sizes
                .iter()
                .map(|(name, bytes)| (name.as_str(), json_num(*bytes)))
                .collect();
            json_obj(fields)
        }
        None => "null".into(),
    }
}

fn indexes_json(indexes: Option<&Vec<IndexInfo>>) -> String {
    match indexes {
        Some(indexes) => json_array(
            indexes
                .iter()
                .map(|index| {
                    json_obj(vec![
                        ("table", json_str(&index.table)),
                        ("name", json_str(&index.name)),
                        ("unique", json_bool(index.unique)),
                        ("partial", json_bool(index.partial)),
                        (
                            "columns",
                            json_array(index.columns.iter().map(|c| json_str(c)).collect()),
                        ),
                    ])
                })
                .collect(),
        ),
        None => "null".into(),
    }
}

fn checkpoint_truncate(db: &Path) -> Result<CheckpointOutcome, String> {
    let connection = Connection::open(db).map_err(|error| format!("checkpoint open: {error}"))?;
    connection
        .busy_timeout(Duration::from_millis(5_000))
        .map_err(|error| format!("checkpoint busy_timeout: {error}"))?;
    let (busy, log, done): (i64, i64, i64) = connection
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(|error| format!("wal_checkpoint(TRUNCATE): {error}"))?;
    connection
        .close()
        .map_err(|(_, error)| format!("checkpoint close: {error}"))?;
    Ok(CheckpointOutcome { busy, log, done })
}

#[derive(Clone, Copy, Debug, Default)]
struct CheckpointOutcome {
    busy: i64,
    log: i64,
    done: i64,
}

impl CheckpointOutcome {
    fn to_json(self) -> String {
        json_obj(vec![
            ("busy", json_num(self.busy)),
            ("log", json_num(self.log)),
            ("done", json_num(self.done)),
        ])
    }
}

fn open_read_only(db: &Path) -> Result<Connection, String> {
    let connection = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("open read-only: {error}"))?;
    connection
        .busy_timeout(Duration::from_millis(100))
        .map_err(|error| format!("read-only busy_timeout: {error}"))?;
    connection
        .pragma_update(None, "query_only", true)
        .map_err(|error| format!("query_only: {error}"))?;
    connection
        .pragma_update(None, "cache_size", -1024)
        .map_err(|error| format!("read-only cache_size: {error}"))?;
    connection
        .pragma_update(None, "temp_store", "FILE")
        .map_err(|error| format!("read-only temp_store: {error}"))?;
    Ok(connection)
}

// ---------------------------------------------------------------------------
// JSON (no serde dependency; the library manifest is fixed)
// ---------------------------------------------------------------------------

fn json_obj(fields: Vec<(&str, String)>) -> String {
    let mut out = String::from("{");
    for (index, (key, value)) in fields.into_iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push('"');
        out.push_str(key);
        out.push_str("\":");
        out.push_str(&value);
    }
    out.push('}');
    out
}

fn json_array(values: Vec<String>) -> String {
    format!("[{}]", values.join(","))
}

fn json_str(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_opt_str(value: Option<&str>) -> String {
    value.map(json_str).unwrap_or_else(|| "null".into())
}

fn json_num<T: std::fmt::Display>(value: T) -> String {
    value.to_string()
}

fn json_num_f64(value: f64) -> String {
    if value.is_finite() {
        format!("{value:.6}")
    } else {
        "null".into()
    }
}

fn json_bool(value: bool) -> String {
    if value { "true".into() } else { "false".into() }
}

fn bool_map_json(fields: &[(&'static str, bool)]) -> String {
    json_obj(
        fields
            .iter()
            .map(|(key, value)| (*key, json_bool(*value)))
            .collect(),
    )
}

fn check_map_json(fields: &[(&'static str, CheckState)]) -> String {
    json_obj(
        fields
            .iter()
            .map(|(key, state)| (*key, (*state).to_json()))
            .collect(),
    )
}

fn fixture_json(
    args: &PrepareArgs,
    digest: &str,
    scope_mix: &ScopeMix,
    size_counts: &BTreeMap<usize, u64>,
    content_bytes_total: u64,
) -> String {
    let sizes = size_counts
        .iter()
        .map(|(size, count)| (format!("{size}"), json_num(*count)))
        .collect::<Vec<_>>();
    let sizes = sizes
        .iter()
        .map(|(key, value)| format!("\"{key}\":{value}"))
        .collect::<Vec<_>>();
    json_obj(vec![
        ("seed", json_num(args.seed)),
        ("size_mode", json_str(&args.size_mode.as_str())),
        ("count", json_num(args.count)),
        ("duplicate_per_mille", json_num(0)),
        ("duplicate_lag", json_num(1)),
        ("fixture_digest", json_str(digest)),
        ("content_bytes_total", json_num(content_bytes_total)),
        ("scope_mix", scope_mix.to_json()),
        ("size_counts", format!("{{{}}}", sizes.join(","))),
    ])
}

fn config_json(args: &PrepareArgs) -> String {
    json_obj(vec![
        ("cache_kib", json_num(args.cache_kib)),
        ("start_checkpoint", json_bool(true)),
        (
            "max_storage_bytes",
            json_num(args.max_storage_mb * 1024 * 1024),
        ),
        (
            "disk_reserve_bytes",
            json_num(args.disk_reserve_mb * 1024 * 1024),
        ),
        ("max_identities", json_num(args.identity_cap)),
        ("identity_cap_reason", json_str("explicit --identity-cap")),
        ("batch", json_num(args.batch)),
        ("vacuum_after_reclaimed", json_num(args.vacuum_after)),
        ("min_free_gb", json_num(args.min_free_gb)),
        ("authority_id", json_str(&hex(&AUTHORITY_ID))),
        ("dataset_epoch", json_num(DATASET_EPOCH)),
    ])
}

fn measure_config_json(args: &MeasureArgs, max_identities: u64) -> String {
    json_obj(vec![
        ("cache_kib", json_num(args.cache_kib)),
        ("start_checkpoint", json_bool(false)),
        (
            "max_storage_bytes",
            json_num(args.max_storage_mb * 1024 * 1024),
        ),
        (
            "disk_reserve_bytes",
            json_num(args.disk_reserve_mb * 1024 * 1024),
        ),
        ("max_identities", json_num(max_identities)),
        (
            "max_identities_reason",
            json_str("tool safety cap; not a production cap"),
        ),
        ("min_free_gb", json_num(args.min_free_gb)),
        ("authority_id", json_str(&hex(&AUTHORITY_ID))),
        ("dataset_epoch", json_num(DATASET_EPOCH)),
    ])
}

fn stats_json(stats: &sqlite_journal::journal::JournalStats) -> String {
    json_obj(vec![
        ("admits", json_num(stats.admits)),
        ("duplicates", json_num(stats.duplicates)),
        ("conflicts", json_num(stats.conflicts)),
        ("settled_persisted", json_num(stats.settled_persisted)),
        ("settled_published", json_num(stats.settled_published)),
        ("quarantined", json_num(stats.quarantined)),
        ("reclaimed", json_num(stats.reclaimed)),
        ("reclaim_runs", json_num(stats.reclaim_runs)),
        (
            "identity_status_synced",
            json_num(stats.identity_status_synced),
        ),
        ("busy", json_num(stats.busy)),
        ("storage_pressure", json_num(stats.storage_pressure)),
        ("storage_cap", json_num(stats.storage_cap)),
        ("backlog_pressure", json_num(stats.backlog_pressure)),
        ("wal_pressure", json_num(stats.wal_pressure)),
        ("physical_soft_alarms", json_num(stats.physical_soft_alarms)),
        ("physical_hard_alarms", json_num(stats.physical_hard_alarms)),
        ("stat_failures", json_num(stats.stat_failures)),
        ("identity_cap", json_num(stats.identity_cap)),
        ("resource_cap", json_num(stats.resource_cap)),
        ("ambiguous_commits", json_num(stats.ambiguous_commits)),
        ("publication_stalled", json_num(stats.publication_stalled)),
        ("invalid_transitions", json_num(stats.invalid_transitions)),
        ("maintenance_runs", json_num(stats.maintenance_runs)),
        ("maintenance_total_ns", json_num(stats.maintenance_total_ns)),
        ("maintenance_max_ns", json_num(stats.maintenance_max_ns)),
        (
            "maintenance_reclaim_ns",
            json_num(stats.maintenance_reclaim_ns),
        ),
        (
            "maintenance_vacuum_ns",
            json_num(stats.maintenance_vacuum_ns),
        ),
        (
            "maintenance_vacuum_runs",
            json_num(stats.maintenance_vacuum_runs),
        ),
        ("max_wal_bytes", json_num(stats.max_wal_bytes)),
        ("last_db_bytes", json_num(stats.last_db_bytes)),
        ("last_wal_bytes", json_num(stats.last_wal_bytes)),
        ("last_shm_bytes", json_num(stats.last_shm_bytes)),
        ("last_free_bytes", json_num(stats.last_free_bytes)),
    ])
}

fn checkpoint_stats_json(stats: &CheckpointStats) -> String {
    json_obj(vec![
        ("passes", json_num(stats.passes)),
        ("work_passes", json_num(stats.work_passes)),
        ("passive", json_num(stats.passive)),
        ("full", json_num(stats.full)),
        ("restart", json_num(stats.restart)),
        ("truncate", json_num(stats.truncate)),
        ("resets", json_num(stats.resets)),
        ("busy", json_num(stats.busy)),
        ("stalled", json_num(stats.stalled)),
        ("escalations", json_num(stats.escalations)),
        ("physical_soft_alarms", json_num(stats.physical_soft_alarms)),
        ("physical_hard_alarms", json_num(stats.physical_hard_alarms)),
        ("reset_attempts", json_num(stats.reset_attempts)),
        ("reset_ok", json_num(stats.reset_ok)),
        ("reset_busy", json_num(stats.reset_busy)),
        ("truncate_attempts", json_num(stats.truncate_attempts)),
        ("truncate_ok", json_num(stats.truncate_ok)),
        ("truncate_busy", json_num(stats.truncate_busy)),
        (
            "physical_pressure_passes",
            json_num(stats.physical_pressure_passes),
        ),
        ("error_passes", json_num(stats.error_passes)),
        ("max_duration_ns", json_num(stats.max_duration_ns)),
        ("max_wal_bytes", json_num(stats.max_wal_bytes)),
        ("max_db_bytes", json_num(stats.max_db_bytes)),
        ("max_total_bytes", json_num(stats.max_total_bytes)),
        ("min_free_bytes", json_num(stats.min_free_bytes)),
        ("max_backlog_bytes", json_num(stats.max_backlog_bytes)),
        ("frames_checkpointed", json_num(stats.frames_checkpointed)),
    ])
}

fn checkpoint_json(stats: &CheckpointStats) -> String {
    checkpoint_stats_json(stats)
}

fn resource_json(resource: Option<&sqlite_journal::journal::ResourceState>) -> String {
    match resource {
        Some(resource) => json_obj(vec![
            (
                "retained_envelope_bytes",
                json_num(resource.retained_envelope_bytes),
            ),
            (
                "retained_envelope_records",
                json_num(resource.retained_envelope_records),
            ),
            (
                "unsettled_charge_bytes",
                json_num(resource.unsettled_charge_bytes),
            ),
            ("unsettled_records", json_num(resource.unsettled_records)),
        ]),
        None => "null".into(),
    }
}

fn diagnostic_json(
    diagnostic: Option<&(sqlite_journal::journal::IntegrityReport, u128)>,
) -> String {
    match diagnostic {
        Some((report, elapsed_ns)) => json_obj(vec![
            ("elapsed_ns", json_num(*elapsed_ns)),
            (
                "meta_next_admission_seq",
                json_num(report.meta_next_admission_seq),
            ),
            ("identity_rows", json_num(report.identity_rows)),
            ("pending_rows", json_num(report.pending_rows)),
            ("incomplete_rows", json_num(report.incomplete_rows)),
            ("quarantined_rows", json_num(report.quarantined_rows)),
            ("published_rows", json_num(report.published_rows)),
            (
                "published_beyond_watermark",
                json_num(report.published_beyond_watermark),
            ),
            ("stream_rows", json_num(report.stream_rows)),
            (
                "stream_counter_mismatches",
                json_num(report.stream_counter_mismatches),
            ),
            (
                "meta_retained_envelope_bytes",
                json_num(report.meta_retained_envelope_bytes),
            ),
            (
                "meta_retained_envelope_records",
                json_num(report.meta_retained_envelope_records),
            ),
            (
                "meta_unsettled_charge_bytes",
                json_num(report.meta_unsettled_charge_bytes),
            ),
            (
                "meta_unsettled_records",
                json_num(report.meta_unsettled_records),
            ),
            (
                "retained_envelope_bytes",
                json_num(report.retained_envelope_bytes),
            ),
            (
                "retained_envelope_records",
                json_num(report.retained_envelope_records),
            ),
            (
                "unsettled_charge_bytes",
                json_num(report.unsettled_charge_bytes),
            ),
            ("unsettled_records", json_num(report.unsettled_records)),
        ]),
        None => "null".into(),
    }
}

fn not_claimed_json() -> String {
    json_array(
        [
            "cold OS page cache: process reopen is not OS cold cache; no cache drop or host isolation",
            "concurrent readers or writers: single writer connection, sequential evidence reads only",
            "mixed/sustained workload, completion or checkpoint interference during probes",
            "synthetic EXPLAIN probes are access-path evidence only, not core-plan or cost evidence",
            "power-loss or stable-storage durability",
            "100k+/1M scale is not implied by this run; only an explicitly scheduled large run can support it",
            "M-09/M-13/M-17 acceptance or any owner M-gate pass",
            "production authority, mirror, publication proof, or import completeness",
        ]
        .iter()
        .map(|claim| json_str(claim))
        .collect(),
    )
}

fn publication_cost_json(acc: &PrepareAcc) -> String {
    let rows = acc.publication_rows.max(1) as f64;
    json_obj(vec![
        ("batches", json_num(acc.publication_batches)),
        ("rows", json_num(acc.publication_rows)),
        ("persist_ns", json_num(acc.persist_ns)),
        ("publish_ns", json_num(acc.publish_ns)),
        ("settle_ns", json_num(acc.settle_ns)),
        ("reclaim_ns", json_num(acc.reclaim_ns)),
        (
            "persist_per_row_ns",
            json_num_f64(acc.persist_ns as f64 / rows),
        ),
        (
            "publish_per_row_ns",
            json_num_f64(acc.publish_ns as f64 / rows),
        ),
        ("batch_persist_ns", acc.persist_hist.to_json()),
        ("batch_publish_ns", acc.publish_hist.to_json()),
        ("batch_reclaim_ns", acc.reclaim_hist.to_json()),
    ])
}

fn prepare_rss_json(
    start: &RssSample,
    after_open: &RssSample,
    after_prepare: &RssSample,
    last: &RssSample,
) -> String {
    json_obj(vec![
        ("start_kb", json_num(start.rss_kb)),
        ("after_open_kb", json_num(after_open.rss_kb)),
        ("after_prepare_kb", json_num(after_prepare.rss_kb)),
        ("final_kb", json_num(last.rss_kb)),
        ("peak_kb", json_num(last.hwm_kb)),
        (
            "growth_kb",
            json_num(last.rss_kb as i64 - start.rss_kb as i64),
        ),
        ("start", (*start).to_json()),
        ("after_open", (*after_open).to_json()),
        ("after_prepare", (*after_prepare).to_json()),
        ("final", (*last).to_json()),
    ])
}

fn bounded_memory_json(pending_bindings_max: usize) -> String {
    json_obj(vec![
        ("identity_index_in_ram", json_bool(false)),
        ("materialized_identity_table", json_bool(false)),
        (
            "pending_settlement_bindings_max",
            json_num(pending_bindings_max),
        ),
        ("histograms", json_str("fixed_64_bucket")),
        ("dbstat_aggregation", json_str("per_object_name")),
        ("probe_sets", json_str("streamed_with_digest_only")),
        ("identity_source", json_str("sqlite_point_lookup")),
    ])
}

fn per_identity_json(storage: &StorageSample, pages: &PageStats, identities: u64) -> String {
    let count = identities.max(1) as f64;
    json_obj(vec![
        (
            "db_bytes_per_identity",
            json_num_f64(storage.db_bytes as f64 / count),
        ),
        (
            "total_bytes_per_identity",
            json_num_f64(storage.total_bytes as f64 / count),
        ),
        (
            "used_bytes_per_identity",
            json_num_f64(pages.used_bytes as f64 / count),
        ),
        (
            "freelist_bytes_per_identity",
            json_num_f64(pages.freelist_bytes as f64 / count),
        ),
    ])
}

fn emit(out: Option<&PathBuf>, json: &str) -> Result<(), String> {
    println!("{json}");
    if let Some(path) = out {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|error| format!("create {}: {error}", path.display()))?;
        file.write_all(json.as_bytes())
            .and_then(|_| file.write_all(b"\n"))
            .and_then(|_| file.sync_all())
            .map_err(|error| format!("write {}: {error}", path.display()))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Sidecar
// ---------------------------------------------------------------------------

struct Sidecar {
    seed: u64,
    size_mode: SizeMode,
    count: u64,
    identity_cap: u64,
    fixture_digest: String,
    content_bytes_total: u64,
    cache_kib: i64,
    batch: u64,
    created_at_ms: i64,
}

fn sidecar_meta_path(db: &Path) -> PathBuf {
    let mut path = db.as_os_str().to_os_string();
    path.push(".identity-scale.meta");
    PathBuf::from(path)
}

fn write_sidecar(path: &Path, sidecar: &Sidecar) -> Result<(), String> {
    let text = format!(
        "format={SIDECAR_FORMAT}\n\
         tool={HARNESS_VERSION}\n\
         created_at_ms={}\n\
         seed={}\n\
         size_mode={}\n\
         count={}\n\
         identity_cap={}\n\
         duplicate_per_mille=0\n\
         duplicate_lag=1\n\
         fixture_digest={}\n\
         content_bytes_total={}\n\
         cache_kib={}\n\
         batch={}\n\
         authority_id={}\n\
         dataset_epoch={}\n",
        sidecar.created_at_ms,
        sidecar.seed,
        sidecar.size_mode.as_str(),
        sidecar.count,
        sidecar.identity_cap,
        sidecar.fixture_digest,
        sidecar.content_bytes_total,
        sidecar.cache_kib,
        sidecar.batch,
        hex(&AUTHORITY_ID),
        DATASET_EPOCH,
    );
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| format!("create {}: {error}", path.display()))?;
    file.write_all(text.as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|error| format!("write {}: {error}", path.display()))?;
    Ok(())
}

fn read_sidecar(path: &Path) -> Result<Sidecar, String> {
    let text = fs::read_to_string(path).map_err(|error| {
        format!(
            "read sidecar {}: {error}; prepare with this tool first",
            path.display()
        )
    })?;
    let mut values = BTreeMap::new();
    for line in text.lines() {
        if let Some((key, value)) = line.split_once('=') {
            values.insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    let format = parse_sidecar_u64(&values, "format")?;
    if format != SIDECAR_FORMAT {
        return Err(format!(
            "sidecar format {format} is not supported ({SIDECAR_FORMAT})"
        ));
    }
    let seed = parse_sidecar_u64(&values, "seed")?;
    let size_mode = values
        .get("size_mode")
        .and_then(|value| SizeMode::parse(value))
        .ok_or_else(|| "sidecar size_mode is missing or invalid".to_string())?;
    let count = parse_sidecar_u64(&values, "count")?;
    if !(1..=MAX_COUNT).contains(&count) {
        return Err(format!("sidecar count {count} is out of range"));
    }
    let fixture_digest = values
        .get("fixture_digest")
        .cloned()
        .ok_or_else(|| "sidecar fixture_digest is missing".to_string())?;
    let identity_cap = values
        .get("identity_cap")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or_else(|| DEFAULT_IDENTITY_CAP.max(count));
    if identity_cap < count {
        return Err(format!(
            "sidecar identity_cap {identity_cap} is below count {count}"
        ));
    }
    let content_bytes_total = parse_sidecar_u64(&values, "content_bytes_total")?;
    let cache_kib = parse_sidecar_u64(&values, "cache_kib")? as i64;
    let batch = parse_sidecar_u64(&values, "batch")?;
    let created_at_ms = parse_sidecar_u64(&values, "created_at_ms")? as i64;
    Ok(Sidecar {
        seed,
        size_mode,
        count,
        identity_cap,
        fixture_digest,
        content_bytes_total,
        cache_kib,
        batch,
        created_at_ms,
    })
}

fn parse_sidecar_u64(values: &BTreeMap<String, String>, key: &str) -> Result<u64, String> {
    values
        .get(key)
        .ok_or_else(|| format!("sidecar field '{key}' is missing"))?
        .parse::<u64>()
        .map_err(|error| format!("sidecar field '{key}': {error}"))
}

// ---------------------------------------------------------------------------
// Disposable path guard
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct DisposableBase {
    base: PathBuf,
    mount_point: PathBuf,
    fstype: String,
    filesystem_known: bool,
    free_bytes: u64,
    free_known: bool,
}

fn resolve_disposable_base(
    input: &Path,
    allow_tmpfs: bool,
    allow_unknown_filesystem: bool,
) -> Result<DisposableBase, String> {
    if input.as_os_str().is_empty() {
        return Err("'--disposable-base' must not be empty".into());
    }
    let base = resolve_for_guard(input);
    if is_too_broad_base(&base) {
        return Err(format!(
            "refusing too-broad disposable base {}; use a dedicated subdirectory",
            base.display()
        ));
    }
    if path_has_git_component(&base) {
        return Err(format!(
            "refusing disposable base inside a .git path: {}",
            base.display()
        ));
    }
    for root in protected_roots() {
        let root = resolve_for_guard(&root);
        if base.starts_with(&root) || root.starts_with(&base) {
            return Err(format!(
                "refusing disposable base {} (protected/production root {})",
                base.display(),
                root.display()
            ));
        }
    }
    for root in source_roots() {
        if base.starts_with(&root) || root.starts_with(&base) {
            return Err(format!(
                "refusing disposable base {} overlapping source/git worktree {}",
                base.display(),
                root.display()
            ));
        }
    }
    let (mount_point, fstype, filesystem_known) = filesystem_for(&base);
    if !filesystem_known && !allow_unknown_filesystem {
        return Err(format!(
            "cannot identify the filesystem for {}; pass --allow-unknown-filesystem only for a disposable path",
            base.display()
        ));
    }
    if (fstype == "tmpfs" || fstype == "ramfs") && !allow_tmpfs {
        return Err(format!(
            "refusing RAM-backed filesystem {fstype} at {}; use an approved standalone ext4 disposable base or pass --allow-tmpfs for a tiny smoke only",
            base.display()
        ));
    }
    let existing = nearest_existing(&base);
    let probe = existing.join(".identity-scale-space-probe");
    let (free_bytes, free_known) = match free_disk_bytes(&probe) {
        Ok(bytes) => (bytes, true),
        Err(_) => (0, false),
    };
    Ok(DisposableBase {
        base,
        mount_point,
        fstype,
        filesystem_known,
        free_bytes,
        free_known,
    })
}

fn ensure_disposable_path(path: &Path, base: &DisposableBase) -> Result<(), String> {
    let resolved = resolve_for_guard(path);
    if !resolved.starts_with(&base.base) || resolved == base.base {
        return Err(format!(
            "refusing {} outside the explicit disposable base {}",
            resolved.display(),
            base.base.display()
        ));
    }
    if path_has_git_component(&resolved) {
        return Err(format!(
            "refusing output/database path inside .git: {}",
            resolved.display()
        ));
    }
    for root in protected_roots() {
        let root = resolve_for_guard(&root);
        if resolved.starts_with(&root) {
            return Err(format!(
                "refusing protected/production path {} (protected root {})",
                resolved.display(),
                root.display()
            ));
        }
    }
    for root in source_roots() {
        if resolved.starts_with(&root) {
            return Err(format!(
                "refusing source/git worktree path {} (root {})",
                resolved.display(),
                root.display()
            ));
        }
    }
    Ok(())
}

fn required_prepare_free_bytes(count: u64, disk_reserve_mb: u64, min_free_gb: u64) -> u64 {
    let min_free = min_free_gb.saturating_mul(1024 * 1024 * 1024);
    let estimate = count
        .saturating_mul(ESTIMATED_BYTES_PER_IDENTITY)
        .saturating_add(disk_reserve_mb.saturating_mul(1024 * 1024))
        .saturating_add(PREPARE_HEADROOM_BYTES);
    min_free.max(estimate)
}

fn required_measure_free_bytes(disk_reserve_mb: u64, min_free_gb: u64, new_admit: bool) -> u64 {
    let min_free = min_free_gb.saturating_mul(1024 * 1024 * 1024);
    let base = disk_reserve_mb
        .saturating_mul(1024 * 1024)
        .saturating_add(512 * 1024 * 1024);
    let admit = if new_admit {
        ESTIMATED_BYTES_PER_IDENTITY
    } else {
        0
    };
    min_free.max(base.saturating_add(admit))
}

fn check_base_capacity(base: &DisposableBase, required: u64) -> Result<(), String> {
    if !base.free_known {
        return Err(format!(
            "cannot determine free space for disposable base {}",
            base.base.display()
        ));
    }
    if base.free_bytes < required {
        return Err(format!(
            "insufficient free space on {} ({}): {} bytes free, {} required; mounted {} as {}",
            base.base.display(),
            base.mount_point.display(),
            base.free_bytes,
            required,
            base.mount_point.display(),
            base.fstype
        ));
    }
    Ok(())
}

fn base_json(
    base: &DisposableBase,
    required_free_bytes: u64,
    min_free_gb: u64,
    allow_tmpfs: bool,
) -> String {
    json_obj(vec![
        ("path", json_str(base.base.to_string_lossy().as_ref())),
        (
            "mount_point",
            json_str(base.mount_point.to_string_lossy().as_ref()),
        ),
        ("fstype", json_str(&base.fstype)),
        ("filesystem_known", json_bool(base.filesystem_known)),
        ("free_bytes", json_num(base.free_bytes)),
        ("free_known", json_bool(base.free_known)),
        ("required_free_bytes", json_num(required_free_bytes)),
        ("min_free_gb", json_num(min_free_gb)),
        ("allow_tmpfs", json_bool(allow_tmpfs)),
    ])
}

fn source_roots() -> Vec<PathBuf> {
    let mut roots = BTreeSet::new();
    roots.insert(resolve_for_guard(&repo_root()));
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let cwd_text = cwd.display().to_string();
    let top = command_stdout(
        "git",
        &["-C", cwd_text.as_str(), "rev-parse", "--show-toplevel"],
    );
    if !top.is_empty() {
        roots.insert(resolve_for_guard(Path::new(top.as_str())));
    }
    let repo = repo_root();
    let repo_text = repo.display().to_string();
    if let Ok(output) = Command::new("git")
        .args(["-C", repo_text.as_str(), "worktree", "list", "--porcelain"])
        .output()
    {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            if let Some(path) = line.strip_prefix("worktree ") {
                roots.insert(resolve_for_guard(Path::new(path)));
            }
        }
    }
    roots.into_iter().collect()
}

fn filesystem_for(path: &Path) -> (PathBuf, String, bool) {
    let mounts = fs::read_to_string("/proc/self/mounts")
        .or_else(|_| fs::read_to_string("/proc/mounts"))
        .unwrap_or_default();
    let mut best: Option<(PathBuf, String)> = None;
    for line in mounts.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 3 {
            continue;
        }
        let mount = PathBuf::from(unescape_mount(fields[1]));
        if !path.starts_with(&mount) {
            continue;
        }
        let better = best
            .as_ref()
            .map(|(existing, _)| mount.components().count() > existing.components().count())
            .unwrap_or(true);
        if better {
            best = Some((mount, fields[2].to_string()));
        }
    }
    match best {
        Some((mount, fstype)) => (mount, fstype, true),
        None => (PathBuf::from("/"), String::new(), false),
    }
}

fn unescape_mount(value: &str) -> String {
    value
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\134", "\\")
}

fn nearest_existing(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    while !current.exists() {
        let Some(parent) = current.parent() else {
            break;
        };
        current = parent.to_path_buf();
    }
    current
}

fn path_has_git_component(path: &Path) -> bool {
    path.components()
        .any(|component| component.as_os_str() == std::ffi::OsStr::new(".git"))
}

fn is_too_broad_base(base: &Path) -> bool {
    let forbidden = [
        PathBuf::from("/"),
        PathBuf::from("/tmp"),
        PathBuf::from("/var"),
        PathBuf::from("/var/tmp"),
        PathBuf::from("/home"),
        PathBuf::from("/usr"),
        PathBuf::from("/etc"),
        PathBuf::from("/boot"),
    ];
    if forbidden
        .iter()
        .any(|candidate| base == candidate.as_path())
    {
        return true;
    }
    if let Some(home) = std::env::var_os("HOME") {
        if base == resolve_for_guard(&PathBuf::from(home)).as_path() {
            return true;
        }
    }
    if let Ok(cwd) = std::env::current_dir()
        && base == resolve_for_guard(&cwd).as_path()
    {
        return true;
    }
    false
}

fn protected_roots() -> Vec<PathBuf> {
    [
        "/home/levi/per_oxo",
        "/home/levi/per_oxo-reliability",
        "/home/levi/per_oxo-security",
        "/home/levi/per_oxo-wal",
        "/home/levi/per_oxo-message-editing",
        "/home/levi/per_oxo-sqlite",
        "/home/levi/.local/share/opencode/worktree",
        "/home/levi/.ssh",
        "/home/levi/.config",
        "/etc",
        "/usr",
        "/var/lib",
        "/var/log",
        "/var/cache",
        "/var/www",
        "/var/spool",
        "/boot",
    ]
    .iter()
    .map(PathBuf::from)
    .collect()
}

fn resolve_for_guard(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let normalized = normalize_lexically(&absolute);
    let mut existing = normalized.clone();
    let mut suffix = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name().map(|name| name.to_os_string()) else {
            break;
        };
        suffix.push(name);
        let Some(parent) = existing.parent() else {
            break;
        };
        existing = parent.to_path_buf();
    }
    let mut out = fs::canonicalize(&existing).unwrap_or(existing);
    for name in suffix.iter().rev() {
        out.push(name);
    }
    out
}

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(Path::new("/")),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => out.push(name),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Provenance
// ---------------------------------------------------------------------------

struct Provenance {
    source_commit: String,
    source_tree: String,
    git_known: bool,
    clean: bool,
    dirty_paths: Vec<String>,
    manifest_sha256: String,
    source_files: BTreeMap<String, String>,
    binary_path: String,
    binary_sha256: String,
    build_profile: String,
    toolchain: String,
    sqlite_version: String,
    sqlite_version_number: i32,
    sqlite_source_id: String,
    dbstat_compiled: bool,
    hostname: String,
    kernel: String,
    cpus: usize,
    mem_total_kb: u64,
    target: String,
    cli: String,
    process_started_at_ms: i64,
}

impl Provenance {
    fn collect() -> Self {
        let repo = repo_root();
        let source_files = source_hashes(&repo);
        let manifest_sha256 = source_manifest_digest(&source_files);
        let (source_commit, source_tree, dirty_paths, git_known) = git_state(&repo);
        let compile_options = sqlite_compile_options();
        let dbstat_compiled = compile_options
            .iter()
            .any(|option| option.contains("DBSTAT"));
        let binary_path = fs::canonicalize("/proc/self/exe")
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_default();
        Self {
            source_commit,
            source_tree,
            git_known,
            clean: git_known && dirty_paths.is_empty(),
            dirty_paths,
            manifest_sha256,
            source_files,
            binary_path,
            binary_sha256: sha256_file(Path::new("/proc/self/exe")),
            build_profile: if cfg!(debug_assertions) {
                "debug".to_string()
            } else {
                "release".to_string()
            },
            toolchain: command_stdout("rustc", &["-vV"]),
            sqlite_version: rusqlite::version().to_string(),
            sqlite_version_number: rusqlite::version_number(),
            sqlite_source_id: sqlite_source_id(),
            dbstat_compiled,
            hostname: read_trim("/proc/sys/kernel/hostname"),
            kernel: read_trim("/proc/sys/kernel/osrelease"),
            cpus: std::thread::available_parallelism()
                .map(|value| value.get())
                .unwrap_or(0),
            mem_total_kb: mem_total_kb(),
            target: format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS),
            cli: std::env::args().collect::<Vec<_>>().join(" "),
            process_started_at_ms: now_ms(),
        }
    }

    fn evidence_class(&self) -> String {
        if !self.git_known {
            "provenance_unknown".to_string()
        } else if self.build_profile == "debug" {
            "exploratory_debug".to_string()
        } else if !self.clean {
            "exploratory_dirty".to_string()
        } else {
            "scale_candidate".to_string()
        }
    }

    fn scale_evidence_eligible(&self) -> bool {
        self.git_known && self.clean && self.build_profile == "release"
    }

    fn to_json(&self) -> String {
        let files = self
            .source_files
            .iter()
            .map(|(path, digest)| (path.as_str(), json_str(digest)))
            .collect();
        json_obj(vec![
            ("source_commit", json_str(&self.source_commit)),
            ("source_tree", json_str(&self.source_tree)),
            ("git_known", json_bool(self.git_known)),
            ("source_worktree_clean", json_bool(self.clean)),
            (
                "dirty_paths",
                json_array(self.dirty_paths.iter().map(|path| json_str(path)).collect()),
            ),
            ("source_manifest_sha256", json_str(&self.manifest_sha256)),
            ("source_files", json_obj(files)),
            ("binary", json_str("identity_scale")),
            ("binary_path", json_str(&self.binary_path)),
            ("binary_sha256", json_str(&self.binary_sha256)),
            ("build_profile", json_str(&self.build_profile)),
            ("toolchain", json_str(&self.toolchain)),
            ("evidence_class", json_str(&self.evidence_class())),
            (
                "scale_evidence_eligible",
                json_bool(self.scale_evidence_eligible()),
            ),
            (
                "archive",
                json_obj(vec![
                    ("binary_path", json_str(&self.binary_path)),
                    ("binary_sha256", json_str(&self.binary_sha256)),
                    ("source_manifest_sha256", json_str(&self.manifest_sha256)),
                    ("toolchain", json_str(&self.toolchain)),
                    ("cli", json_str(&self.cli)),
                    ("build_profile", json_str(&self.build_profile)),
                ]),
            ),
            (
                "instructions",
                json_array(vec![
                    json_str(
                        "run prepare and measure as separate processes against a fresh explicit disposable base",
                    ),
                    json_str(
                        "do not use a source/git worktree path; tmpfs requires --allow-tmpfs and is for tiny smoke only",
                    ),
                    json_str(
                        "archive the JSON with binary_sha256, toolchain, source_manifest_sha256 and source_files",
                    ),
                    json_str(
                        "process reopen is not OS cold cache; cold-cache claims require a controlled separate experiment",
                    ),
                ]),
            ),
            ("sqlite_version", json_str(&self.sqlite_version)),
            (
                "sqlite_version_number",
                json_num(self.sqlite_version_number),
            ),
            ("sqlite_source_id", json_str(&self.sqlite_source_id)),
            ("dbstat_compiled", json_bool(self.dbstat_compiled)),
            ("hostname", json_str(&self.hostname)),
            ("kernel", json_str(&self.kernel)),
            ("cpus", json_num(self.cpus)),
            ("mem_total_kb", json_num(self.mem_total_kb)),
            ("target", json_str(&self.target)),
            ("cli", json_str(&self.cli)),
            (
                "process_started_at_ms",
                json_num(self.process_started_at_ms),
            ),
        ])
    }
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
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
        "docs/sqlite/ARCHITECTURE.md",
        "docs/sqlite/CHECKPOINT_POLICY.md",
        "docs/sqlite/EVALUATION_GATES.json",
        "docs/sqlite/IDENTITY_AND_RETENTION.md",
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

fn walk_hashes(root: &Path, base: &Path, out: &mut BTreeMap<String, String>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            walk_hashes(&path, base, out);
        } else if file_type.is_file()
            && let Ok(relative) = path.strip_prefix(base)
        {
            out.insert(
                relative.to_string_lossy().replace('\\', "/"),
                sha256_file(&path),
            );
        }
    }
}

fn source_manifest_digest(hashes: &BTreeMap<String, String>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"peroxo.identity-scale.source-manifest.v1\0");
    for (path, digest) in hashes {
        hasher.update(path.as_bytes());
        hasher.update(b"\0");
        hasher.update(digest.as_bytes());
        hasher.update(b"\0");
    }
    hex(&hasher.finalize())
}

fn git_state(repo: &Path) -> (String, String, Vec<String>, bool) {
    let repo_text = repo.display().to_string();
    let commit = command_stdout("git", &["-C", repo_text.as_str(), "rev-parse", "HEAD"]);
    let tree = command_stdout(
        "git",
        &["-C", repo_text.as_str(), "rev-parse", "HEAD^{tree}"],
    );
    let status_output = Command::new("git")
        .args([
            "-C",
            repo_text.as_str(),
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--",
            "sqlite-journal",
            "docs/sqlite",
        ])
        .output();
    let (status, status_known) = match status_output {
        Ok(output) if output.status.success() => {
            (String::from_utf8_lossy(&output.stdout).to_string(), true)
        }
        _ => (String::new(), false),
    };
    let dirty_paths = status
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToString::to_string)
        .collect();
    let git_known = !commit.is_empty() && !tree.is_empty() && status_known;
    (commit, tree, dirty_paths, git_known)
}

fn command_stdout(program: &str, args: &[&str]) -> String {
    Command::new(program)
        .args(args)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_default()
}

fn sqlite_source_id() -> String {
    Connection::open_in_memory()
        .and_then(|connection| {
            connection.query_row("SELECT sqlite_source_id()", [], |row| {
                row.get::<_, String>(0)
            })
        })
        .unwrap_or_default()
}

fn sqlite_compile_options() -> Vec<String> {
    let Ok(connection) = Connection::open_in_memory() else {
        return Vec::new();
    };
    let Ok(mut statement) = connection.prepare("PRAGMA compile_options") else {
        return Vec::new();
    };
    let Ok(rows) = statement.query_map([], |row| row.get::<_, String>(0)) else {
        return Vec::new();
    };
    rows.flatten().collect()
}

fn mem_total_kb() -> u64 {
    fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("MemTotal:"))
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|value| value.parse().ok())
        })
        .unwrap_or(0)
}

fn read_trim(path: &str) -> String {
    fs::read_to_string(path)
        .map(|value| value.trim().to_string())
        .unwrap_or_default()
}

fn sha256_file(path: &Path) -> String {
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => hasher.update(&buffer[..read]),
            Err(_) => return String::new(),
        }
    }
    hex(&hasher.finalize())
}

fn hash_request(hasher: &mut Sha256, index: u64, request: &AdmissionRequest) {
    hasher.update(index.to_le_bytes());
    hasher.update((request.content.len() as u64).to_le_bytes());
    hasher.update(request.client_message_id);
    if let Some(fingerprint) = request.payload_fingerprint {
        hasher.update(fingerprint);
    }
    hasher.update((request.sender_id.len() as u64).to_le_bytes());
    hasher.update(request.sender_id.as_bytes());
    hasher.update((request.destination_id.len() as u64).to_le_bytes());
    hasher.update(request.destination_id.as_bytes());
    hasher.update([request.kind]);
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Bounded histogram
// ---------------------------------------------------------------------------

struct LogHist {
    bounds: [u64; 64],
    buckets: [u64; 64],
    count: u64,
    max: u64,
    min: u64,
    sum: u128,
}

impl Default for LogHist {
    fn default() -> Self {
        Self::new()
    }
}

impl LogHist {
    fn new() -> Self {
        let max_ns = 60_000_000_000f64;
        let ln_max = max_ns.ln();
        let mut bounds = [0u64; 64];
        for (index, bound) in bounds.iter_mut().enumerate() {
            let value = (ln_max * index as f64 / 63.0).exp();
            *bound = value.ceil() as u64;
        }
        Self {
            bounds,
            buckets: [0u64; 64],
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
            let ln_max = (self.bounds[63] as f64).ln();
            let scaled = (value as f64).ln() / ln_max * 63.0;
            (scaled.ceil() as usize).min(63)
        };
        self.buckets[index] += 1;
    }

    fn percentile(&self, fraction: f64) -> u64 {
        if self.count == 0 {
            return 0;
        }
        if fraction <= 0.0 {
            return self.min_value();
        }
        let target = (self.count as f64 * fraction).ceil() as u64;
        let mut cumulative = 0u64;
        for (index, count) in self.buckets.iter().enumerate() {
            cumulative += count;
            if cumulative >= target {
                return self.bounds[index].min(self.max);
            }
        }
        self.max
    }

    fn min_value(&self) -> u64 {
        if self.count == 0 { 0 } else { self.min }
    }

    fn mean(&self) -> u64 {
        if self.count == 0 {
            0
        } else {
            (self.sum / self.count as u128) as u64
        }
    }

    fn to_json(&self) -> String {
        json_obj(vec![
            ("count", json_num(self.count)),
            ("min_ns", json_num(self.min_value())),
            ("p50_ns", json_num(self.percentile(0.50))),
            ("p95_ns", json_num(self.percentile(0.95))),
            ("p99_ns", json_num(self.percentile(0.99))),
            ("max_ns", json_num(self.max)),
            ("mean_ns", json_num(self.mean())),
        ])
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_walk_is_deterministic_and_covers_distinct_indices() {
        let (start, stride, probes) = random_walk(10_000, 42, RANDOM_START_SALT, 1_000);
        assert_eq!(start, random_walk(10_000, 42, RANDOM_START_SALT, 1_000).0);
        assert_eq!(stride, random_walk(10_000, 42, RANDOM_START_SALT, 1_000).1);
        assert_eq!(probes, 1_000);
        assert_eq!(gcd(stride, 10_000), 1);
        let mut seen = BTreeSet::new();
        for offset in 0..probes {
            seen.insert(walk_index(start, stride, 10_000, offset));
        }
        assert_eq!(seen.len() as u64, probes);
    }

    #[test]
    fn random_walk_clamps_and_handles_one_identity() {
        assert_eq!(random_walk(1, 7, 1, 999), (0, 1, 1));
        assert_eq!(random_walk(0, 7, 1, 999), (0, 1, 0));
        let (_, _, probes) = random_walk(5, 7, 1, 999);
        assert_eq!(probes, 5);
    }

    #[test]
    fn histogram_percentiles_are_bounded_and_monotonic() {
        let mut hist = LogHist::new();
        for value in [10u64, 20, 30, 1_000, 1_000_000] {
            hist.add(value);
        }
        assert_eq!(hist.percentile(0.0), hist.min_value());
        assert!(hist.percentile(0.50) <= hist.percentile(0.95));
        assert!(hist.percentile(0.95) <= hist.percentile(0.99));
        assert!(hist.percentile(0.99) <= hist.max);
        assert_eq!(hist.count, 5);
    }

    #[test]
    fn json_escaping_is_valid_for_paths_and_errors() {
        assert_eq!(json_str("a\"b\\c\n"), "\"a\\\"b\\\\c\\n\"");
        assert_eq!(json_opt_str(None), "null");
        assert_eq!(json_opt_str(Some("x")), "\"x\"");
    }

    #[test]
    fn disposable_guard_rejects_protected_paths() {
        assert!(
            resolve_disposable_base(Path::new("/home/levi/per_oxo/journal.db"), true, true)
                .is_err()
        );
        assert!(
            resolve_disposable_base(Path::new("/home/levi/.ssh/identity.db"), true, true).is_err()
        );
        assert!(resolve_disposable_base(&repo_root(), true, true).is_err());
        assert!(path_has_git_component(Path::new(
            "/tmp/example/.git/objects"
        )));
    }

    #[test]
    fn plan_detection_distinguishes_searches_from_index_scans() {
        assert!(plan_line_is_full_scan("SCAN identities"));
        assert!(plan_line_is_full_scan("SCAN p"));
        assert!(!plan_line_is_full_scan(
            "SCAN p USING INDEX pending_published_eligible (admission_seq=?)"
        ));
        assert!(plan_line_is_index_scan(
            "SCAN p USING INDEX pending_published_eligible (admission_seq=?)"
        ));
        assert!(!plan_line_is_index_scan(
            "SEARCH identities USING PRIMARY KEY (project_id=? AND sender_id=? AND kind=? AND destination_id=? AND client_message_id=?)"
        ));
        let core = PlanEvidence::new(
            "reclaim",
            "core",
            "reclaim with LIMIT",
            vec!["SCAN p USING INDEX pending_published_eligible".into()],
            true,
        );
        assert!(core.bounded_intentional_scan);
        assert!(!core.unbounded_index_scan);
        let synthetic = PlanEvidence::new(
            "unbounded",
            "synthetic_explain",
            "SELECT * FROM pending",
            vec!["SCAN pending USING INDEX pending_by_state".into()],
            false,
        );
        assert!(synthetic.unbounded_index_scan);
    }
}
