//! Bounded background checkpoint policy.
//!
//! The admission writer never asks SQLite for an automatic checkpoint
//! (`wal_autocheckpoint = 0`). A separate connection and thread perform
//! PASSIVE checkpoints on a bounded cadence. Decisions use **logical backlog**
//! (`log_frames - checkpointed_frames`), never the physical WAL file size:
//! SQLite reuses the file after a reset, so a large WAL can hold zero
//! uncheckpointed frames.
//!
//! Physical WAL size is a capacity/high-water signal, not logical backlog:
//! * crossing the physical soft threshold triggers a controlled RESTART only
//!   after a complete PASSIVE (`busy=0`, `done>=log`), so writes reuse frames;
//! * a starved RESTART may escalate once to TRUNCATE at the physical hard
//!   threshold after the configured starvation interval;
//! * a still-busy emergency sets an admission pressure latch.
//!
//! Stronger modes are otherwise controlled only:
//! * FULL: starvation escape after sustained `done < log`;
//! * RESTART: explicit request, only after a complete PASSIVE, rate limited;
//! * TRUNCATE: explicit request or graceful shutdown, only after a complete
//!   PASSIVE. Never issued on the normal soft path.
//!
//! Policy authority: `docs/sqlite/CHECKPOINT_POLICY.md` for campaign
//! `ACC-2026-12-08-001`.

use std::collections::VecDeque;
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags};

use crate::config::{CheckpointPolicy, JournalConfig, RuntimeInfo, apply_pragmas_with, pragma_i64};
use crate::storage::{sidecar_path, try_file_size};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointMode {
    Noop,
    Passive,
    Full,
    Restart,
    Truncate,
}

impl CheckpointMode {
    fn rank(self) -> u8 {
        match self {
            CheckpointMode::Noop => 0,
            CheckpointMode::Passive => 1,
            CheckpointMode::Full => 2,
            CheckpointMode::Restart => 3,
            CheckpointMode::Truncate => 4,
        }
    }
}

impl fmt::Display for CheckpointMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CheckpointMode::Noop => write!(f, "noop"),
            CheckpointMode::Passive => write!(f, "passive"),
            CheckpointMode::Full => write!(f, "full"),
            CheckpointMode::Restart => write!(f, "restart"),
            CheckpointMode::Truncate => write!(f, "truncate"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CheckpointEvent {
    pub started: Instant,
    pub duration: Duration,
    pub mode: CheckpointMode,
    /// Number of checkpoint attempts in this wake (PASSIVE plus any bounded
    /// escalation).
    pub attempts: u32,
    /// SQLite's first `wal_checkpoint` column, OR'd across attempts.
    pub busy: i64,
    /// Frames in the WAL at the end of this wake.
    pub log_frames: i64,
    /// Cumulative backfilled frames for this WAL generation at the end of this
    /// wake. This is **not** a per-attempt increment and is never summed.
    pub checkpointed_frames: i64,
    /// `max(0, log_frames - checkpointed_frames)`.
    pub backlog_frames: i64,
    pub backlog_bytes: u64,
    pub stalled: bool,
    pub escalated: bool,
    pub soft_triggered: bool,
    pub hard_triggered: bool,
    pub physical_soft_alarm: bool,
    pub physical_hard_alarm: bool,
    pub reset_attempts: u32,
    pub reset_ok: bool,
    pub reset_busy: bool,
    pub truncate_attempts: u32,
    pub truncate_ok: bool,
    pub truncate_busy: bool,
    pub physical_pressure: bool,
    pub idle: bool,
    pub unknown: bool,
    pub free_known: bool,
    pub pre_log_frames: i64,
    pub pre_done_frames: i64,
    pub pre_backlog_frames: i64,
    pub pre_backlog_bytes: u64,
    pub pre_wal_bytes: u64,
    pub pre_db_bytes: u64,
    pub pre_total_bytes: u64,
    pub pre_free_bytes: u64,
    pub wal_bytes_after: u64,
    pub db_bytes_after: u64,
    pub total_bytes_after: u64,
    pub free_bytes_after: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct CheckpointStats {
    pub passes: u64,
    pub work_passes: u64,
    pub passive: u64,
    pub full: u64,
    pub restart: u64,
    pub truncate: u64,
    pub resets: u64,
    pub busy: u64,
    /// Passes where `done < log` (the real starvation signal).
    pub stalled: u64,
    /// Compatibility alias for `stalled`.
    pub starved: u64,
    pub escalations: u64,
    pub physical_soft_alarms: u64,
    pub physical_hard_alarms: u64,
    pub reset_attempts: u64,
    pub reset_ok: u64,
    pub reset_busy: u64,
    pub truncate_attempts: u64,
    pub truncate_ok: u64,
    pub truncate_busy: u64,
    pub physical_pressure_passes: u64,
    pub error_passes: u64,
    pub unknown_passes: u64,
    pub free_unknown_passes: u64,
    pub max_duration_ns: u128,
    pub max_wal_bytes: u64,
    pub max_db_bytes: u64,
    pub max_total_bytes: u64,
    pub min_free_bytes: u64,
    pub last_log_frames: i64,
    pub last_done_frames: i64,
    pub last_backlog_frames: i64,
    pub last_backlog_bytes: u64,
    pub max_backlog_frames: i64,
    pub max_backlog_bytes: u64,
    /// Newly backfilled frames, derived from monotonic `done` deltas so a
    /// repeated cumulative value is never double counted.
    pub frames_checkpointed: u64,
    pub event_ring_dropped: u64,
    pub last_stop_wait_ns: u128,
    pub last_error: Option<String>,
}

#[derive(Default)]
struct Shared {
    events: VecDeque<CheckpointEvent>,
    stats: CheckpointStats,
    runtime: Option<RuntimeInfo>,
    seen_free: bool,
}

pub struct CheckpointWorker {
    stop: Arc<AtomicBool>,
    restart_requested: Arc<AtomicBool>,
    truncate_requested: Arc<AtomicBool>,
    physical_pressure: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    shared: Arc<Mutex<Shared>>,
    handle: Option<JoinHandle<()>>,
}

impl CheckpointWorker {
    pub fn start(config: &JournalConfig) -> Result<Self, String> {
        let path = config.path.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let restart_requested = Arc::new(AtomicBool::new(false));
        let truncate_requested = Arc::new(AtomicBool::new(false));
        let physical_pressure = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Mutex::new(Shared::default()));
        let worker_stop = stop.clone();
        let worker_restart = restart_requested.clone();
        let worker_truncate = truncate_requested.clone();
        let worker_pressure = physical_pressure.clone();
        let worker_alive = alive.clone();
        let worker_shared = shared.clone();
        let policy = config.checkpoint.clone();
        let worker_config = config.clone();
        let (ready_tx, ready_rx) = mpsc::channel();

        let handle = std::thread::Builder::new()
            .name("sqlite-checkpoint".into())
            .spawn(move || {
                let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX
                    | OpenFlags::SQLITE_OPEN_NOFOLLOW;
                let connection = match Connection::open_with_flags(&path, flags) {
                    Ok(connection) => connection,
                    Err(error) => {
                        let _ = ready_tx.send(Err(format!("open: {error}")));
                        return;
                    }
                };
                let runtime = match apply_pragmas_with(
                    &connection,
                    &worker_config,
                    false,
                    worker_config.checkpoint_busy_timeout_ms,
                    false,
                ) {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready_tx.send(Err(format!("pragmas: {error}")));
                        return;
                    }
                };
                let page_size = match pragma_i64(&connection, "page_size") {
                    Ok(page_size) if page_size > 0 => page_size as u64,
                    Ok(page_size) => {
                        let _ = ready_tx.send(Err(format!("page_size: {page_size}")));
                        return;
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(format!("page_size: {error}")));
                        return;
                    }
                };
                {
                    let mut guard = worker_shared
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.runtime = Some(runtime);
                }
                worker_alive.store(true, Ordering::SeqCst);
                let _ = ready_tx.send(Ok(()));
                run_loop(
                    &connection,
                    &policy,
                    page_size,
                    &path,
                    &worker_stop,
                    &worker_restart,
                    &worker_truncate,
                    &worker_pressure,
                    &worker_shared,
                );
                worker_alive.store(false, Ordering::SeqCst);
            })
            .map_err(|error| error.to_string())?;

        match ready_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(())) => Ok(Self {
                stop,
                restart_requested,
                truncate_requested,
                physical_pressure,
                alive,
                shared,
                handle: Some(handle),
            }),
            Ok(Err(error)) => {
                stop.store(true, Ordering::SeqCst);
                let _ = handle.join();
                Err(error)
            }
            Err(RecvTimeoutError::Timeout) => {
                stop.store(true, Ordering::SeqCst);
                let _ = handle.join();
                Err("checkpoint worker did not complete its init handshake".into())
            }
            Err(RecvTimeoutError::Disconnected) => {
                stop.store(true, Ordering::SeqCst);
                let _ = handle.join();
                Err("checkpoint worker exited during init".into())
            }
        }
    }

    pub fn events(&self) -> Vec<CheckpointEvent> {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .events
            .iter()
            .cloned()
            .collect()
    }

    /// Drain the bounded ring. Prefer this over repeated `events()` clones in
    /// long runs.
    pub fn drain_events(&self) -> Vec<CheckpointEvent> {
        let mut guard = self
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.events.drain(..).collect()
    }

    pub fn stats(&self) -> CheckpointStats {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .stats
            .clone()
    }

    pub fn physical_pressure(&self) -> bool {
        self.physical_pressure.load(Ordering::SeqCst)
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub fn runtime(&self) -> Option<RuntimeInfo> {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .runtime
            .clone()
    }

    /// Operator/idle request. The worker still requires a complete PASSIVE and
    /// the configured minimum interval.
    pub fn request_restart(&self) {
        self.restart_requested.store(true, Ordering::SeqCst);
    }

    /// Operator/shutdown request. Never issued automatically on the load path.
    pub fn request_truncate(&self) {
        self.truncate_requested.store(true, Ordering::SeqCst);
    }

    pub fn stop(mut self) -> CheckpointStats {
        let started = Instant::now();
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let mut guard = self
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.stats.last_stop_wait_ns = started.elapsed().as_nanos();
        guard.stats.clone()
    }
}

impl Drop for CheckpointWorker {
    fn drop(&mut self) {
        let started = Instant::now();
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .stats
            .last_stop_wait_ns = started.elapsed().as_nanos();
    }
}

#[allow(clippy::too_many_arguments)]
fn run_loop(
    connection: &Connection,
    policy: &CheckpointPolicy,
    page_size: u64,
    db_path: &Path,
    stop: &AtomicBool,
    restart_requested: &AtomicBool,
    truncate_requested: &AtomicBool,
    physical_pressure: &AtomicBool,
    shared: &Arc<Mutex<Shared>>,
) {
    let wal_path = sidecar_path(db_path, "-wal");
    let mut hard_since: Option<Instant> = None;
    let mut reset_starved_since: Option<Instant> = None;
    let mut last_reset_generation: Option<(u32, u32)> = None;
    let mut last_full = Instant::now() - policy.full_min_interval;
    let mut last_restart = Instant::now() - policy.restart_min_interval;

    while !stop.load(Ordering::SeqCst) {
        let mut event = match run_once(
            connection,
            policy,
            page_size,
            db_path,
            &wal_path,
            shared,
            &mut hard_since,
            &mut reset_starved_since,
            &mut last_reset_generation,
            &mut last_full,
            &mut last_restart,
            restart_requested,
            truncate_requested,
            physical_pressure,
            stop,
        ) {
            Some(event) => event,
            None => continue,
        };
        let sleep_for = if event.backlog_frames > 0
            || event.stalled
            || event.unknown
            || event.reset_busy
            || event.physical_pressure
        {
            policy.backlog_interval
        } else {
            policy.idle_interval
        };
        event.duration = event.started.elapsed();
        record_event(shared, event, policy.event_capacity);
        sleep_unless_stopped(stop, sleep_for);
    }

    // Graceful shutdown: one final PASSIVE, then a controlled TRUNCATE only if
    // the checkpoint completed. Short busy timeout; no second writer.
    let started = Instant::now();
    let mut event = CheckpointEvent {
        started,
        duration: Duration::ZERO,
        mode: CheckpointMode::Passive,
        attempts: 0,
        busy: 0,
        log_frames: -1,
        checkpointed_frames: -1,
        backlog_frames: 0,
        backlog_bytes: 0,
        stalled: false,
        escalated: false,
        soft_triggered: false,
        hard_triggered: false,
        physical_soft_alarm: false,
        physical_hard_alarm: false,
        reset_attempts: 0,
        reset_ok: false,
        reset_busy: false,
        truncate_attempts: 0,
        truncate_ok: false,
        truncate_busy: false,
        physical_pressure: false,
        idle: true,
        unknown: false,
        free_known: true,
        pre_log_frames: -1,
        pre_done_frames: -1,
        pre_backlog_frames: 0,
        pre_backlog_bytes: 0,
        pre_wal_bytes: try_file_size(&wal_path).unwrap_or(0),
        pre_db_bytes: try_file_size(db_path).unwrap_or(0),
        pre_total_bytes: 0,
        pre_free_bytes: 0,
        wal_bytes_after: 0,
        db_bytes_after: 0,
        total_bytes_after: 0,
        free_bytes_after: 0,
        error: None,
    };
    let _ = apply_attempt(
        &mut event,
        run_checkpoint(connection, CheckpointMode::Passive),
    );
    if event.log_frames >= 0 && event.checkpointed_frames >= event.log_frames {
        let _ = apply_attempt(
            &mut event,
            run_checkpoint(connection, CheckpointMode::Truncate),
        );
        event.mode = CheckpointMode::Truncate;
    }
    event.wal_bytes_after = try_file_size(&wal_path).unwrap_or(0);
    event.db_bytes_after = try_file_size(db_path).unwrap_or(0);
    match crate::storage::free_disk_bytes(db_path) {
        Ok(bytes) => {
            event.free_bytes_after = bytes;
            event.free_known = true;
        }
        Err(_) => {
            event.free_known = false;
        }
    }
    event.duration = started.elapsed();
    record_event(shared, event, policy.event_capacity);
}

#[allow(clippy::too_many_arguments)]
fn run_once(
    connection: &Connection,
    policy: &CheckpointPolicy,
    page_size: u64,
    db_path: &Path,
    wal_path: &Path,
    shared: &Arc<Mutex<Shared>>,
    hard_since: &mut Option<Instant>,
    reset_starved_since: &mut Option<Instant>,
    last_reset_generation: &mut Option<(u32, u32)>,
    last_full: &mut Instant,
    last_restart: &mut Instant,
    restart_requested: &AtomicBool,
    truncate_requested: &AtomicBool,
    physical_pressure: &AtomicBool,
    stop: &AtomicBool,
) -> Option<CheckpointEvent> {
    let started = Instant::now();
    let pre_wal = match try_file_size(wal_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            record_error(shared, format!("stat wal: {error}"));
            sleep_unless_stopped(stop, policy.idle_interval);
            return None;
        }
    };
    let pre_db = try_file_size(db_path).unwrap_or(0);
    let pre_shm = try_file_size(&sidecar_path(db_path, "-shm")).unwrap_or(0);
    let pre_total = pre_db.saturating_add(pre_wal).saturating_add(pre_shm);
    let (pre_free, pre_free_known) = match crate::storage::free_disk_bytes(db_path) {
        Ok(bytes) => (bytes, true),
        Err(error) => {
            record_error(shared, format!("statvfs: {error}"));
            (0, false)
        }
    };

    let mut event = CheckpointEvent {
        started,
        duration: Duration::ZERO,
        mode: CheckpointMode::Passive,
        attempts: 0,
        busy: 0,
        log_frames: -1,
        checkpointed_frames: -1,
        backlog_frames: 0,
        backlog_bytes: 0,
        stalled: false,
        escalated: false,
        soft_triggered: false,
        hard_triggered: false,
        physical_soft_alarm: pre_wal >= policy.physical_soft_bytes,
        physical_hard_alarm: pre_wal >= policy.physical_hard_bytes,
        reset_attempts: 0,
        reset_ok: false,
        reset_busy: false,
        truncate_attempts: 0,
        truncate_ok: false,
        truncate_busy: false,
        physical_pressure: false,
        idle: pre_wal == 0,
        unknown: false,
        free_known: pre_free_known,
        pre_log_frames: -1,
        pre_done_frames: -1,
        pre_backlog_frames: 0,
        pre_backlog_bytes: 0,
        pre_wal_bytes: pre_wal,
        pre_db_bytes: pre_db,
        pre_total_bytes: pre_total,
        pre_free_bytes: pre_free,
        wal_bytes_after: pre_wal,
        db_bytes_after: pre_db,
        total_bytes_after: pre_total,
        free_bytes_after: pre_free,
        error: None,
    };

    if pre_wal > 0 {
        // Measure the backlog before doing work so a completing PASSIVE does
        // not hide the threshold that triggered it.
        if let Ok((_busy, log, done)) = run_checkpoint(connection, CheckpointMode::Noop) {
            event.pre_log_frames = log;
            event.pre_done_frames = done;
            event.pre_backlog_frames = (log - done).max(0);
            event.pre_backlog_bytes = event.pre_backlog_frames as u64 * page_size;
        }
        event.attempts = event.attempts.saturating_add(1);
        if let Err(error) = apply_attempt(
            &mut event,
            run_checkpoint(connection, CheckpointMode::Passive),
        ) {
            event.error = Some(error);
        }
        let mut backlog_now = backlog_bytes(&event, page_size);
        if backlog_now >= policy.soft_backlog_bytes && event.checkpointed_frames < event.log_frames
        {
            event.soft_triggered = true;
            event.attempts = event.attempts.saturating_add(1);
            let _ = apply_attempt(
                &mut event,
                run_checkpoint(connection, CheckpointMode::Passive),
            );
            backlog_now = backlog_bytes(&event, page_size);
        }

        let passive_complete =
            event.log_frames >= 0 && event.checkpointed_frames >= event.log_frames;
        let logical_wal_bytes = event.log_frames.max(0) as u64 * page_size;
        let current_generation = wal_generation(wal_path);
        let already_reset_this_cycle =
            current_generation.is_some() && current_generation == *last_reset_generation;
        if passive_complete
            && event.log_frames > 0
            && logical_wal_bytes >= policy.physical_soft_bytes
            && !already_reset_this_cycle
        {
            event.reset_attempts = event.reset_attempts.saturating_add(1);
            event.attempts = event.attempts.saturating_add(1);
            match run_checkpoint(connection, CheckpointMode::Restart) {
                Ok((0, _, _)) => {
                    event.reset_ok = true;
                    *reset_starved_since = None;
                    *last_reset_generation = current_generation;
                    physical_pressure.store(false, Ordering::SeqCst);
                    event.mode = stronger(event.mode, CheckpointMode::Restart);
                }
                Ok(_) => {
                    event.reset_busy = true;
                    reset_starved_since.get_or_insert_with(Instant::now);
                    event.mode = stronger(event.mode, CheckpointMode::Restart);
                }
                Err(error) => {
                    event.reset_busy = true;
                    reset_starved_since.get_or_insert_with(Instant::now);
                    event.error = Some(format!("wal_checkpoint(RESTART): {error}"));
                    event.mode = stronger(event.mode, CheckpointMode::Restart);
                }
            }
        }

        if logical_wal_bytes >= policy.physical_hard_bytes
            && reset_starved_since
                .map(|started| started.elapsed() >= policy.full_escalation_starvation)
                .unwrap_or(false)
        {
            event.truncate_attempts = event.truncate_attempts.saturating_add(1);
            event.attempts = event.attempts.saturating_add(1);
            event.mode = stronger(event.mode, CheckpointMode::Truncate);
            match run_checkpoint(connection, CheckpointMode::Truncate) {
                Ok((0, _, _)) => {
                    event.truncate_ok = true;
                    *reset_starved_since = None;
                    *last_reset_generation = current_generation;
                    physical_pressure.store(false, Ordering::SeqCst);
                }
                Ok(_) => {
                    event.truncate_busy = true;
                    physical_pressure.store(true, Ordering::SeqCst);
                }
                Err(error) => {
                    event.truncate_busy = true;
                    physical_pressure.store(true, Ordering::SeqCst);
                    event.error = Some(format!("wal_checkpoint(TRUNCATE): {error}"));
                }
            }
        }

        let hard = backlog_now >= policy.hard_backlog_bytes;
        if hard {
            event.hard_triggered = true;
            hard_since.get_or_insert_with(Instant::now);
            let sustained = hard_since
                .map(|started| started.elapsed() >= policy.full_escalation_starvation)
                .unwrap_or(false);
            if sustained && last_full.elapsed() >= policy.full_min_interval {
                event.attempts = event.attempts.saturating_add(1);
                let _ = apply_attempt(&mut event, run_checkpoint(connection, CheckpointMode::Full));
                event.mode = stronger(event.mode, CheckpointMode::Full);
                event.escalated = true;
                *last_full = Instant::now();
            }
        }

        let complete = event.log_frames >= 0 && event.checkpointed_frames >= event.log_frames;
        if restart_requested.load(Ordering::SeqCst)
            && complete
            && last_restart.elapsed() >= policy.restart_min_interval
        {
            restart_requested.store(false, Ordering::SeqCst);
            event.attempts = event.attempts.saturating_add(1);
            let _ = apply_attempt(
                &mut event,
                run_checkpoint(connection, CheckpointMode::Restart),
            );
            event.mode = stronger(event.mode, CheckpointMode::Restart);
            *last_restart = Instant::now();
        }
        if truncate_requested.load(Ordering::SeqCst) && complete {
            truncate_requested.store(false, Ordering::SeqCst);
            event.attempts = event.attempts.saturating_add(1);
            let _ = apply_attempt(
                &mut event,
                run_checkpoint(connection, CheckpointMode::Truncate),
            );
            event.mode = stronger(event.mode, CheckpointMode::Truncate);
        }

        let final_complete = event.log_frames >= 0 && event.checkpointed_frames >= event.log_frames;
        event.stalled = !final_complete && event.log_frames > 0;
        if backlog_bytes(&event, page_size) < policy.hard_backlog_bytes {
            *hard_since = None;
        }
        event.hard_triggered =
            event.hard_triggered || backlog_bytes(&event, page_size) >= policy.hard_backlog_bytes;
    }

    event.backlog_frames = (event.log_frames - event.checkpointed_frames).max(0);
    event.backlog_bytes = event.backlog_frames as u64 * page_size;
    event.wal_bytes_after = try_file_size(wal_path).unwrap_or(0);
    event.db_bytes_after = try_file_size(db_path).unwrap_or(0);
    let shm_after = try_file_size(&sidecar_path(db_path, "-shm")).unwrap_or(0);
    event.total_bytes_after = event
        .db_bytes_after
        .saturating_add(event.wal_bytes_after)
        .saturating_add(shm_after);
    event.free_bytes_after = match crate::storage::free_disk_bytes(db_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            record_error(shared, format!("statvfs: {error}"));
            event.free_known = false;
            0
        }
    };
    let logical_after_pass = event.log_frames.max(0) as u64 * page_size;
    if event.reset_ok
        || event.truncate_ok
        || (event.log_frames >= 0 && logical_after_pass < policy.physical_hard_bytes)
    {
        *reset_starved_since = None;
        physical_pressure.store(false, Ordering::SeqCst);
    }
    event.physical_pressure = physical_pressure.load(Ordering::SeqCst);
    if event.reset_ok || event.truncate_ok {
        *hard_since = None;
    }
    Some(event)
}

fn apply_attempt(
    event: &mut CheckpointEvent,
    result: rusqlite::Result<(i64, i64, i64)>,
) -> Result<(), String> {
    match result {
        Ok((busy, log, done)) => {
            event.busy = event.busy.max(busy);
            event.log_frames = event.log_frames.max(log);
            event.checkpointed_frames = event.checkpointed_frames.max(done);
            Ok(())
        }
        Err(error) => Err(error.to_string()),
    }
}

fn backlog_bytes(event: &CheckpointEvent, page_size: u64) -> u64 {
    if event.log_frames < 0 || event.checkpointed_frames < 0 {
        return 0;
    }
    (event.log_frames - event.checkpointed_frames).max(0) as u64 * page_size
}

fn stronger(current: CheckpointMode, next: CheckpointMode) -> CheckpointMode {
    if next.rank() > current.rank() {
        next
    } else {
        current
    }
}

/// WAL header generation (salt-1, salt-2). A successful RESTART is not
/// reflected in the header until the next writer starts a fresh cycle; while
/// the generation is unchanged, the same cycle must not be reset again just
/// because the file high-water and total frame count remain high.
fn wal_generation(path: &Path) -> Option<(u32, u32)> {
    let mut header = [0u8; 24];
    let mut file = File::open(path).ok()?;
    file.read_exact(&mut header).ok()?;
    Some((
        u32::from_be_bytes([header[16], header[17], header[18], header[19]]),
        u32::from_be_bytes([header[20], header[21], header[22], header[23]]),
    ))
}

fn run_checkpoint(
    connection: &Connection,
    mode: CheckpointMode,
) -> rusqlite::Result<(i64, i64, i64)> {
    let pragma = match mode {
        CheckpointMode::Noop => "PRAGMA wal_checkpoint(NOOP)",
        CheckpointMode::Passive => "PRAGMA wal_checkpoint(PASSIVE)",
        CheckpointMode::Full => "PRAGMA wal_checkpoint(FULL)",
        CheckpointMode::Restart => "PRAGMA wal_checkpoint(RESTART)",
        CheckpointMode::Truncate => "PRAGMA wal_checkpoint(TRUNCATE)",
    };
    connection.query_row(pragma, [], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })
}

fn sleep_unless_stopped(stop: &AtomicBool, duration: Duration) {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline && !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn record_error(shared: &Arc<Mutex<Shared>>, message: String) {
    let mut guard = shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.stats.error_passes += 1;
    guard.stats.last_error = Some(message);
}

fn record_event(shared: &Arc<Mutex<Shared>>, event: CheckpointEvent, capacity: usize) {
    let mut guard = shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let seen_free = guard.seen_free;
    let ring_full = guard.events.len() >= capacity.max(1);
    let stats = &mut guard.stats;
    stats.passes += 1;
    if !event.idle {
        stats.work_passes += 1;
        match event.mode {
            CheckpointMode::Noop | CheckpointMode::Passive => stats.passive += 1,
            CheckpointMode::Full => stats.full += 1,
            CheckpointMode::Restart => stats.restart += 1,
            CheckpointMode::Truncate => stats.truncate += 1,
        }
    }
    if event.busy != 0 {
        stats.busy += 1;
    }
    if event.stalled {
        stats.stalled += 1;
        stats.starved += 1;
    }
    if event.unknown {
        stats.unknown_passes += 1;
    }
    stats.reset_attempts = stats
        .reset_attempts
        .saturating_add(event.reset_attempts as u64);
    if event.reset_ok {
        stats.reset_ok += 1;
    }
    if event.reset_busy {
        stats.reset_busy += 1;
    }
    stats.truncate_attempts = stats
        .truncate_attempts
        .saturating_add(event.truncate_attempts as u64);
    if event.truncate_ok {
        stats.truncate_ok += 1;
    }
    if event.truncate_busy {
        stats.truncate_busy += 1;
    }
    if event.physical_pressure {
        stats.physical_pressure_passes += 1;
    }
    if !event.free_known {
        stats.free_unknown_passes += 1;
    }
    if event.escalated {
        stats.escalations += 1;
    }
    if event.physical_soft_alarm {
        stats.physical_soft_alarms += 1;
    }
    if event.physical_hard_alarm {
        stats.physical_hard_alarms += 1;
    }

    // Newly backfilled frames: `done` is cumulative for the WAL generation, so
    // use a monotonic delta and never sum the reported value. If the counters
    // move backwards, a WAL generation reset was not observed directly; skip
    // that delta instead of risking a double count. Backlog and physical bytes
    // are the authoritative gate metrics.
    let prev_log = stats.last_log_frames;
    let prev_done = stats.last_done_frames;
    if event.log_frames >= 0 {
        let delta = if event.log_frames < prev_log || event.checkpointed_frames < prev_done {
            0
        } else {
            (event.checkpointed_frames - prev_done).max(0) as u64
        };
        stats.frames_checkpointed = stats.frames_checkpointed.saturating_add(delta);
        stats.last_log_frames = event.log_frames;
        stats.last_done_frames = event.checkpointed_frames;
        stats.last_backlog_frames = event.backlog_frames;
        stats.last_backlog_bytes = event.backlog_bytes;
        stats.max_backlog_frames = stats
            .max_backlog_frames
            .max(event.backlog_frames)
            .max(event.pre_backlog_frames);
        stats.max_backlog_bytes = stats
            .max_backlog_bytes
            .max(event.backlog_bytes)
            .max(event.pre_backlog_bytes);
    }
    if event.mode == CheckpointMode::Truncate && event.wal_bytes_after == 0 {
        stats.resets += 1;
    }
    stats.max_duration_ns = stats.max_duration_ns.max(event.duration.as_nanos());
    stats.max_wal_bytes = stats
        .max_wal_bytes
        .max(event.pre_wal_bytes)
        .max(event.wal_bytes_after);
    stats.max_db_bytes = stats
        .max_db_bytes
        .max(event.pre_db_bytes)
        .max(event.db_bytes_after);
    stats.max_total_bytes = stats
        .max_total_bytes
        .max(event.pre_total_bytes)
        .max(event.total_bytes_after);
    if event.free_known {
        let free_after = event.free_bytes_after.min(event.pre_free_bytes);
        if !seen_free {
            stats.min_free_bytes = free_after;
        } else {
            stats.min_free_bytes = stats.min_free_bytes.min(free_after);
        }
    }
    if let Some(error) = &event.error {
        stats.error_passes += 1;
        stats.last_error = Some(error.clone());
    }
    if ring_full {
        stats.event_ring_dropped += 1;
    }
    if !seen_free {
        guard.seen_free = true;
    }
    if ring_full {
        guard.events.pop_front();
    }
    guard.events.push_back(event);
}

/// Filesystem paths used by the samples. Kept here so the policy and the
/// journal agree on what "total storage" means.
pub fn checkpoint_paths(db_path: &Path) -> [PathBuf; 3] {
    [
        db_path.to_path_buf(),
        sidecar_path(db_path, "-wal"),
        sidecar_path(db_path, "-shm"),
    ]
}
