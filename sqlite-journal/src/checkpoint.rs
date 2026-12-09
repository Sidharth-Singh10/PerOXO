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
//! Reset progress: a starved RESTART is retried after the local writer offers
//! a gap between transactions ([`ResetHandoff`]). The writer parks only
//! between transactions, both sides wait on a condition variable bounded by
//! `writer_busy_timeout_ms`, and an external reader or writer still yields an
//! honest Busy. This bounds how long the local write stream can starve a
//! reset; it is not a universal hard bound, because external locks, in-flight
//! SQLite work and the observation cadence still apply.
//!
//! Stronger modes are otherwise controlled only:
//! * FULL: starvation escape after sustained `done < log`;
//! * RESTART: explicit request, only after a complete PASSIVE, rate limited;
//! * TRUNCATE: explicit request or graceful shutdown, only after a complete
//!   PASSIVE. Never issued on the normal soft path.
//!
//! Policy authority: `docs/sqlite/CHECKPOINT_POLICY.md` for campaign
//! `ACC-2026-12-08-001`.

use std::any::Any;
use std::collections::VecDeque;
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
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
    /// Freshest active-cycle frame count used by the emergency and pressure
    /// decisions. Taken from the last reset attempt of the pass, because a
    /// starved RESTART can consume the whole busy budget and leave the
    /// pre-reset PASSIVE sample stale. PASSIVE accounting stays on
    /// `log_frames`/`checkpointed_frames`.
    pub active_log_frames: i64,
    /// `max(0, active_log_frames - active_done_frames)`.
    pub active_backlog_frames: i64,
    /// WAL header generation observed with `active_log_frames`.
    pub wal_generation: Option<(u32, u32)>,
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
    /// Frames the live WAL gained, counted across WAL generations.
    ///
    /// Observational only, and a **lower bound**: it is sampled at pass
    /// boundaries, so a cycle that both starts and ends between two
    /// observations is missed. `done` deltas lose a whole cycle at every reset
    /// (backfill returns to zero), so the reset cadence is checked against this
    /// instead of `frames_checkpointed`. It is not an acceptance measurement
    /// and does not certify the M-18 logical-bytes expression.
    pub frames_appended: u64,
    pub event_ring_dropped: u64,
    pub last_stop_wait_ns: u128,
    /// Set when the worker thread joined by unwinding. A clean join leaves this
    /// `None`; the payload string is kept so a panic is not mistaken for a
    /// normal shutdown. Only populated by `stop_with_report`.
    pub last_join_panic: Option<String>,
    pub last_error: Option<String>,
}

/// Observed shutdown components from the checkpoint worker.
///
/// Nesting and overlap:
/// * `join_ns` runs from the stop request until the worker thread has joined.
///   It includes any in-flight pass the worker was already executing.
/// * `final_checkpoint_ns` is nested inside `join_ns`: the worker's final
///   PASSIVE plus its optional TRUNCATE pragma calls, measured together. It
///   excludes the file-size and free-space sampling that follows in the same
///   shutdown block, so it is a checkpoint-call timing, not the whole block.
/// * `stats.last_stop_wait_ns` is the same stop-request-to-join interval as
///   `join_ns`, retained for existing consumers.
/// * `stats.last_join_panic` is `Some` when the join unwound, so a panicked
///   worker is not reported as a clean stop.
///
/// SQLite does not expose the time its own busy handler spends inside
/// `wal_checkpoint`; the core therefore reports no busy-wait component (see
/// [`crate::journal::CloseReport::checkpoint_busy_wait_ns`], which stays
/// `None`). M-15's "checkpoint busy wait" is not measured by this type.
#[derive(Debug, Clone, Default)]
pub struct CheckpointStopReport {
    pub stats: CheckpointStats,
    pub join_ns: u128,
    /// `None` when no final checkpoint was recorded, for example a worker that
    /// failed before entering its loop. Never substituted with zero.
    pub final_checkpoint_ns: Option<u128>,
    /// Outcome of the shutdown checkpoint work. `None` when no final
    /// checkpoint was recorded. Timing alone is not success: read `busy`,
    /// `passive_complete`, `stalled`, `truncate_*` and `error` here.
    pub final_checkpoint: Option<FinalCheckpointReport>,
}

/// Outcome of the worker's shutdown PASSIVE/optional TRUNCATE.
///
/// This is deliberately separate from `final_checkpoint_ns`: an elapsed
/// interval says nothing about whether SQLite reported busy, backfilled every
/// frame, or failed the pragma.
#[derive(Debug, Clone)]
pub struct FinalCheckpointReport {
    /// Strongest checkpoint mode attempted during shutdown.
    pub mode: CheckpointMode,
    /// The PASSIVE attempt alone returned `log >= 0` and `done >= log`. This is
    /// not the final completion result when a TRUNCATE was attempted.
    pub passive_complete: bool,
    /// The **last** shutdown checkpoint attempt produced a clean, complete
    /// sample: no error, `busy == 0`, and `done >= log >= 0`. When TRUNCATE was
    /// attempted, this reflects the TRUNCATE sample only; it is never inferred
    /// from historical `max` frame counters.
    pub complete: bool,
    /// Busy flag reported by the last successful sample. `false` when the last
    /// attempt failed; `error` distinguishes that case.
    pub busy: bool,
    /// `None` when the last attempt failed or produced no row. Otherwise this is
    /// `log > 0 && done < log` from that last real sample.
    pub stalled: Option<bool>,
    /// `None` when the last attempt failed; otherwise `max(0, log - done)` from
    /// that last real sample, never synthesized from independent max counters.
    pub backlog_frames: Option<i64>,
    /// `backlog_frames` expressed in bytes, or `None` when the last attempt
    /// failed.
    pub backlog_bytes: Option<u64>,
    pub truncate_attempted: bool,
    /// SQLite returned `busy == 0` for the TRUNCATE attempt. `complete` still
    /// requires `done >= log`, so this alone does not imply a complete WAL.
    pub truncate_ok: bool,
    pub truncate_busy: bool,
    /// First shutdown pragma error, if any.
    pub error: Option<String>,
}

/// Raw row returned by the **last** shutdown checkpoint attempt. `None` means
/// that attempt failed or produced no usable frame pair.
#[derive(Debug, Clone, Copy)]
struct LastAttemptSample {
    log_frames: i64,
    checkpointed_frames: i64,
    busy: i64,
}

/// Bounded in-process rendezvous between the periodic RESTART and the local
/// writer.
///
/// A RESTART only has a real chance when no local write transaction is in
/// flight: otherwise SQLite's write lock and the writer's own read mark can
/// starve the reset for the whole checkpoint busy budget, and the WAL keeps
/// growing while the resetter waits. The checkpoint worker asks for a gap
/// before attempting a controlled RESTART; the writer parks *between*
/// transactions, never while holding a transaction or a SQLite lock; the
/// worker then attempts the reset with the busy handler disabled, because the
/// local contention is known to be gone. Anything still holding the WAL is
/// external and is reported as an honest Busy.
///
/// Both directions wait on the same condition variable (no polling, no fixed
/// sleep) and both are bounded by the writer's existing lock tolerance
/// (`writer_busy_timeout_ms`). Closing the handoff wakes both sides, so it can
/// never delay shutdown or strand a writer.
pub(crate) struct ResetHandoff {
    state: Mutex<HandoffState>,
    wake: Condvar,
    gap_timeout: Duration,
}

#[derive(Default)]
struct HandoffState {
    requested: bool,
    parked: bool,
    closed: bool,
}

impl ResetHandoff {
    fn new(gap_timeout: Duration) -> Self {
        Self {
            state: Mutex::new(HandoffState::default()),
            wake: Condvar::new(),
            gap_timeout,
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, HandoffState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Writer side. Called between write transactions, never while holding a
    /// transaction or lock. Returns once the request is withdrawn, and is
    /// bounded so a dead peer can never strand the writer.
    pub(crate) fn writer_gap(&self) {
        let deadline = Instant::now() + self.gap_timeout;
        let mut state = self.lock_state();
        if !state.requested || state.closed {
            return;
        }
        state.parked = true;
        self.wake.notify_all();
        while state.requested && !state.closed {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // The peer never came back. Withdraw its request instead of
                // stalling every later admission.
                state.requested = false;
                break;
            }
            let (next, _) = self
                .wake
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next;
        }
        state.parked = false;
    }

    /// Worker side. Asks the writer for a gap and waits, bounded, for a local
    /// writer to park. Returns true when one did; the caller must then always
    /// call [`Self::release`].
    pub(crate) fn await_gap(&self) -> bool {
        let deadline = Instant::now() + self.gap_timeout;
        let mut state = self.lock_state();
        if state.closed {
            return false;
        }
        state.requested = true;
        self.wake.notify_all();
        while !state.parked && !state.closed {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (next, _) = self
                .wake
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next;
        }
        state.parked
    }

    /// Worker side. Withdraws the request and wakes a parked writer.
    pub(crate) fn release(&self) {
        let mut state = self.lock_state();
        state.requested = false;
        state.parked = false;
        self.wake.notify_all();
    }

    /// Wakes both sides for shutdown.
    pub(crate) fn close(&self) {
        let mut state = self.lock_state();
        state.closed = true;
        state.requested = false;
        self.wake.notify_all();
    }
}

/// Reset bookkeeping for the live WAL cycle.
///
/// `log_frames` is the frame count the successful reset actually covered, and
/// `generation` is sampled so that it refers to the same cycle. A mark whose
/// generation is unknown, or older than the live one, never suppresses.
#[derive(Debug, Clone, Copy)]
struct ResetMark {
    generation: Option<(u32, u32)>,
    log_frames: i64,
}

/// A reset is suppressed only when the WAL header generation is unchanged
/// **and** the live cycle gained no frames.
///
/// A successful RESTART clears the way for the writer's own reset but does not
/// itself change the header salt, so appends that happen in the same
/// generation must rearm the attempt instead of being treated as a duplicate
/// reset. Unknown generations never suppress.
fn reset_is_suppressed(
    mark: Option<ResetMark>,
    generation: Option<(u32, u32)>,
    log_frames: i64,
) -> bool {
    match (mark, generation) {
        (Some(mark), Some(generation)) => {
            mark.generation == Some(generation) && log_frames <= mark.log_frames
        }
        _ => false,
    }
}

#[derive(Default)]
struct Shared {
    events: VecDeque<CheckpointEvent>,
    stats: CheckpointStats,
    runtime: Option<RuntimeInfo>,
    seen_free: bool,
    /// Previous active-cycle observation, used only to count `frames_appended`.
    last_generation: Option<(u32, u32)>,
    last_active_log_frames: i64,
    /// Final PASSIVE/TRUNCATE pragma time recorded by the worker's shutdown
    /// block. Read once after the join; `None` until that block runs.
    final_checkpoint_ns: Option<u128>,
    /// Final shutdown outcome recorded alongside the timing.
    final_checkpoint: Option<FinalCheckpointReport>,
}

pub struct CheckpointWorker {
    stop: Arc<AtomicBool>,
    restart_requested: Arc<AtomicBool>,
    truncate_requested: Arc<AtomicBool>,
    physical_pressure: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    shared: Arc<Mutex<Shared>>,
    handoff: Arc<ResetHandoff>,
    handle: Option<JoinHandle<()>>,
}

/// Clears liveness and wakes the reset handoff even if the worker thread
/// unwinds. Without this, a panic would leave `alive = true` (so admission
/// could keep treating a dead worker as its resetter) and could leave a writer
/// parked in [`ResetHandoff::writer_gap`].
struct WorkerFinish {
    alive: Arc<AtomicBool>,
    handoff: Arc<ResetHandoff>,
}

impl Drop for WorkerFinish {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        self.handoff.close();
    }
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
        // Bounded by the writer's own lock tolerance: the same budget a local
        // write transaction may spend waiting for a SQLite lock.
        let handoff = Arc::new(ResetHandoff::new(Duration::from_millis(
            config.writer_busy_timeout_ms,
        )));
        let worker_handoff = handoff.clone();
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
                // Covers normal exit and unwinding: liveness is cleared and
                // the handoff is closed before the thread finishes.
                let _finish = WorkerFinish {
                    alive: worker_alive.clone(),
                    handoff: worker_handoff.clone(),
                };
                let _ = ready_tx.send(Ok(()));
                run_loop(
                    &connection,
                    &policy,
                    page_size,
                    &path,
                    &worker_handoff,
                    &worker_stop,
                    &worker_restart,
                    &worker_truncate,
                    &worker_pressure,
                    &worker_shared,
                );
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
                handoff,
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

    /// Shared with the journal writer so a starved RESTART can get a real gap
    /// between local write transactions.
    pub(crate) fn reset_handoff(&self) -> Arc<ResetHandoff> {
        self.handoff.clone()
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

    /// Stop and join the worker, returning only the cumulative stats.
    /// [`Self::stop_with_report`] additionally exposes the joined interval and
    /// the nested final-checkpoint timing.
    pub fn stop(self) -> CheckpointStats {
        self.stop_with_report().stats
    }

    /// Stop and join the worker, reporting the observed shutdown components.
    ///
    /// `join_ns` and `stats.last_stop_wait_ns` are the same interval. The
    /// final checkpoint is nested inside that interval. No busy-wait time is
    /// inferred: see [`CheckpointStopReport`].
    pub fn stop_with_report(mut self) -> CheckpointStopReport {
        let started = Instant::now();
        self.stop.store(true, Ordering::SeqCst);
        self.handoff.close();
        let join_panic = match self.handle.take() {
            Some(handle) => match handle.join() {
                Ok(()) => None,
                Err(payload) => Some(join_panic_message(payload)),
            },
            None => None,
        };
        let join_ns = started.elapsed().as_nanos();
        let mut guard = self
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.stats.last_stop_wait_ns = join_ns;
        guard.stats.last_join_panic = join_panic;
        CheckpointStopReport {
            stats: guard.stats.clone(),
            join_ns,
            final_checkpoint_ns: guard.final_checkpoint_ns,
            final_checkpoint: guard.final_checkpoint.clone(),
        }
    }
}

impl Drop for CheckpointWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.handoff.close();
        let Some(handle) = self.handle.take() else {
            // A prior `stop_with_report` already joined and recorded the wait;
            // do not overwrite it with a near-zero Drop observation.
            return;
        };
        let started = Instant::now();
        let _ = handle.join();
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .stats
            .last_stop_wait_ns = started.elapsed().as_nanos();
    }
}

fn join_panic_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

#[allow(clippy::too_many_arguments)]
fn run_loop(
    connection: &Connection,
    policy: &CheckpointPolicy,
    page_size: u64,
    db_path: &Path,
    handoff: &ResetHandoff,
    stop: &AtomicBool,
    restart_requested: &AtomicBool,
    truncate_requested: &AtomicBool,
    physical_pressure: &AtomicBool,
    shared: &Arc<Mutex<Shared>>,
) {
    let wal_path = sidecar_path(db_path, "-wal");
    let mut hard_since: Option<Instant> = None;
    let mut reset_starved_since: Option<Instant> = None;
    let mut last_reset: Option<ResetMark> = None;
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
            handoff,
            &mut hard_since,
            &mut reset_starved_since,
            &mut last_reset,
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
    //
    // Sample real pre-state exactly like a normal pass. A shutdown event still
    // feeds the aggregate storage stats, so unavailable free space must be
    // marked unknown rather than injected as zero, and message totals must be
    // actual observations rather than placeholders.
    let pre_wal = try_file_size(&wal_path).unwrap_or(0);
    let pre_db = try_file_size(db_path).unwrap_or(0);
    let pre_shm = try_file_size(&sidecar_path(db_path, "-shm")).unwrap_or(0);
    let pre_total = pre_db.saturating_add(pre_wal).saturating_add(pre_shm);
    let (pre_free, mut free_known) = match crate::storage::free_disk_bytes(db_path) {
        Ok(bytes) => (bytes, true),
        Err(error) => {
            record_error(shared, format!("statvfs: {error}"));
            (0, false)
        }
    };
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
        free_known,
        pre_log_frames: -1,
        pre_done_frames: -1,
        pre_backlog_frames: 0,
        pre_backlog_bytes: 0,
        active_log_frames: -1,
        active_backlog_frames: 0,
        wal_generation: None,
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
    // Time only the shutdown checkpoint pragmas. The file-size and free-space
    // sampling below is excluded so the reported value stays a checkpoint-call
    // measurement and remains nested cleanly inside the worker join.
    let final_checkpoint_started = Instant::now();
    event.attempts = event.attempts.saturating_add(1);
    // Keep the raw row from the last attempt. The event's log/done fields stay
    // historical maxima for aggregate counters, but they must never be paired
    // to decide whether the *last* attempt completed.
    let mut last_sample = match run_checkpoint(connection, CheckpointMode::Passive) {
        Ok((busy, log, done)) => {
            event.busy = event.busy.max(busy);
            event.log_frames = event.log_frames.max(log);
            event.checkpointed_frames = event.checkpointed_frames.max(done);
            Some(LastAttemptSample {
                log_frames: log,
                checkpointed_frames: done,
                busy,
            })
        }
        Err(error) => {
            event.error = Some(error.to_string());
            None
        }
    };
    let passive_complete = last_sample
        .map(|sample| sample.log_frames >= 0 && sample.checkpointed_frames >= sample.log_frames)
        .unwrap_or(false);
    if passive_complete {
        event.truncate_attempts = event.truncate_attempts.saturating_add(1);
        event.attempts = event.attempts.saturating_add(1);
        event.mode = stronger(event.mode, CheckpointMode::Truncate);
        last_sample = match run_checkpoint(connection, CheckpointMode::Truncate) {
            Ok((busy, log, done)) => {
                event.busy = event.busy.max(busy);
                event.log_frames = event.log_frames.max(log);
                event.checkpointed_frames = event.checkpointed_frames.max(done);
                if busy == 0 {
                    event.truncate_ok = true;
                } else {
                    event.truncate_busy = true;
                }
                Some(LastAttemptSample {
                    log_frames: log,
                    checkpointed_frames: done,
                    busy,
                })
            }
            Err(error) => {
                event.truncate_busy = true;
                event.error = Some(format!("wal_checkpoint(TRUNCATE): {error}"));
                None
            }
        };
    }
    let final_checkpoint_ns = final_checkpoint_started.elapsed().as_nanos();
    let (last_stalled, last_backlog_frames) = match last_sample {
        Some(sample) => {
            let complete = sample.busy == 0
                && sample.log_frames >= 0
                && sample.checkpointed_frames >= sample.log_frames;
            (
                !complete && sample.log_frames > 0,
                (sample.log_frames - sample.checkpointed_frames).max(0),
            )
        }
        None => (false, 0),
    };
    event.stalled = last_stalled;
    event.backlog_frames = last_backlog_frames;
    event.backlog_bytes = last_backlog_frames as u64 * page_size;
    event.unknown = last_sample.is_none();
    event.wal_bytes_after = try_file_size(&wal_path).unwrap_or(0);
    event.db_bytes_after = try_file_size(db_path).unwrap_or(0);
    let shm_after = try_file_size(&sidecar_path(db_path, "-shm")).unwrap_or(0);
    event.total_bytes_after = event
        .db_bytes_after
        .saturating_add(event.wal_bytes_after)
        .saturating_add(shm_after);
    match crate::storage::free_disk_bytes(db_path) {
        Ok(bytes) => {
            event.free_bytes_after = bytes;
        }
        Err(error) => {
            record_error(shared, format!("statvfs: {error}"));
            free_known = false;
        }
    }
    event.free_known = free_known;
    let final_report = final_checkpoint_report(&event, passive_complete, last_sample, page_size);
    event.duration = started.elapsed();
    record_event(shared, event, policy.event_capacity);
    // Published after the final event so a reader cannot pair the timing with
    // an incomplete shutdown record. The join in `stop_with_report` provides
    // the happens-before edge; no polling is used.
    let mut guard = shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.final_checkpoint_ns = Some(final_checkpoint_ns);
    guard.final_checkpoint = Some(final_report);
}

fn final_checkpoint_report(
    event: &CheckpointEvent,
    passive_complete: bool,
    last_sample: Option<LastAttemptSample>,
    page_size: u64,
) -> FinalCheckpointReport {
    let (complete, stalled, backlog_frames, backlog_bytes) = match last_sample {
        Some(sample) => {
            let complete = event.error.is_none()
                && sample.busy == 0
                && sample.log_frames >= 0
                && sample.checkpointed_frames >= sample.log_frames;
            let backlog = (sample.log_frames - sample.checkpointed_frames).max(0);
            (
                complete,
                Some(!complete && sample.log_frames > 0),
                Some(backlog),
                Some(backlog as u64 * page_size),
            )
        }
        None => (false, None, None, None),
    };
    FinalCheckpointReport {
        mode: event.mode,
        passive_complete,
        complete,
        busy: last_sample.map(|sample| sample.busy != 0).unwrap_or(false),
        stalled,
        backlog_frames,
        backlog_bytes,
        truncate_attempted: event.truncate_attempts > 0,
        truncate_ok: event.truncate_ok,
        truncate_busy: event.truncate_busy,
        error: event.error.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_once(
    connection: &Connection,
    policy: &CheckpointPolicy,
    page_size: u64,
    db_path: &Path,
    wal_path: &Path,
    shared: &Arc<Mutex<Shared>>,
    handoff: &ResetHandoff,
    hard_since: &mut Option<Instant>,
    reset_starved_since: &mut Option<Instant>,
    last_reset: &mut Option<ResetMark>,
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
        active_log_frames: -1,
        active_backlog_frames: 0,
        wal_generation: None,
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

    // Freshest active-cycle observation. Filled from the PASSIVE sample, then
    // replaced by the last reset attempt when one ran. Emergency and pressure
    // decisions use it; PASSIVE accounting keeps using the event fields.
    let mut active_log: i64 = -1;
    let mut active_done: i64 = -1;
    let mut current_generation: Option<(u32, u32)> = None;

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
        current_generation = wal_generation(wal_path);
        let already_reset_this_cycle =
            reset_is_suppressed(*last_reset, current_generation, event.log_frames);
        active_log = event.log_frames;
        active_done = event.checkpointed_frames;
        if passive_complete
            && event.log_frames > 0
            && logical_wal_bytes >= policy.physical_soft_bytes
            && !already_reset_this_cycle
        {
            event.reset_attempts = event.reset_attempts.saturating_add(1);
            event.attempts = event.attempts.saturating_add(1);
            // Ask the local writer for one gap between transactions. PASSIVE
            // above stays independent of this handoff.
            let parked = handoff.await_gap();
            // With the writer parked the live generation cannot move, so this
            // sample pairs with the frames the attempt actually covers. Without
            // a park the writer may reset between the sample and the attempt;
            // an older generation only rearms the next attempt, it never
            // suppresses live work.
            let reset_generation = if parked {
                wal_generation(wal_path)
            } else {
                current_generation
            };
            let result = if parked {
                // The local writer is parked, so the write lock and its read
                // mark are out of the way. Any remaining contention is
                // external: report it as Busy instead of waiting on it.
                run_checkpoint_without_wait(connection, CheckpointMode::Restart)
            } else {
                run_checkpoint(connection, CheckpointMode::Restart)
            };
            handoff.release();
            match result {
                Ok((0, log, done)) => {
                    active_log = log;
                    active_done = done;
                    event.reset_ok = true;
                    *reset_starved_since = None;
                    // Record what the successful reset covered, not the earlier
                    // PASSIVE sample: frames written between the sample and the
                    // park are included in the returned count.
                    *last_reset = Some(ResetMark {
                        generation: reset_generation,
                        log_frames: log,
                    });
                    physical_pressure.store(false, Ordering::SeqCst);
                    event.mode = stronger(event.mode, CheckpointMode::Restart);
                }
                Ok((_, log, done)) => {
                    active_log = log;
                    active_done = done;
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

        // Use the freshest observation: a starved RESTART may have spent the
        // whole busy budget, so the pre-reset PASSIVE sample can be a full
        // window stale and would let the emergency path miss.
        let active_logical_bytes = active_log.max(0) as u64 * page_size;
        if active_logical_bytes >= policy.physical_hard_bytes
            && reset_starved_since
                .map(|started| started.elapsed() >= policy.full_escalation_starvation)
                .unwrap_or(false)
        {
            event.truncate_attempts = event.truncate_attempts.saturating_add(1);
            event.attempts = event.attempts.saturating_add(1);
            event.mode = stronger(event.mode, CheckpointMode::Truncate);
            match run_checkpoint(connection, CheckpointMode::Truncate) {
                Ok((0, log, done)) => {
                    active_log = log;
                    active_done = done;
                    event.truncate_ok = true;
                    *reset_starved_since = None;
                    // TRUNCATE empties the WAL: clear the watermark instead of
                    // suppressing the next cycle with the old frame count.
                    *last_reset = None;
                    physical_pressure.store(false, Ordering::SeqCst);
                }
                Ok((_, log, done)) => {
                    active_log = log;
                    active_done = done;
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
    event.active_log_frames = active_log;
    event.active_backlog_frames = (active_log - active_done).max(0);
    event.wal_generation = current_generation;
    // Latch and clear on the freshest active-cycle size, never on the retained
    // file high-water and never on the stale pre-reset PASSIVE sample.
    let logical_after_pass = active_log.max(0) as u64 * page_size;
    if event.reset_ok
        || event.truncate_ok
        || (active_log >= 0 && logical_after_pass < policy.physical_hard_bytes)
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

/// One checkpoint attempt with the busy handler disabled.
///
/// Used only for the cooperative retry: the local writer is parked, so
/// anything still holding the WAL is external and must be reported as Busy
/// rather than waited on. The previous timeout is restored even on failure.
fn run_checkpoint_without_wait(
    connection: &Connection,
    mode: CheckpointMode,
) -> rusqlite::Result<(i64, i64, i64)> {
    let restore_ms = pragma_i64(connection, "busy_timeout").unwrap_or(0).max(0);
    connection.busy_timeout(Duration::ZERO)?;
    let result = run_checkpoint(connection, mode);
    let _ = connection.busy_timeout(Duration::from_millis(restore_ms as u64));
    result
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
    // Frames the live WAL gained since the previous observation. A generation
    // change restarts the frame count, so everything then present is new.
    let appended = if event.active_log_frames >= 0 {
        match (event.wal_generation, guard.last_generation) {
            (Some(generation), Some(previous)) if generation == previous => {
                (event.active_log_frames - guard.last_active_log_frames).max(0) as u64
            }
            _ => event.active_log_frames.max(0) as u64,
        }
    } else {
        0
    };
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
    stats.frames_appended = stats.frames_appended.saturating_add(appended);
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
    if event.active_log_frames >= 0 {
        guard.last_generation = event.wal_generation;
        guard.last_active_log_frames = event.active_log_frames;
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{
        CheckpointEvent, CheckpointMode, CheckpointWorker, LastAttemptSample, ResetHandoff,
        ResetMark, Shared, WorkerFinish, final_checkpoint_report, reset_is_suppressed,
    };

    fn event() -> CheckpointEvent {
        CheckpointEvent {
            started: Instant::now(),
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
            active_log_frames: -1,
            active_backlog_frames: 0,
            wal_generation: None,
            pre_wal_bytes: 0,
            pre_db_bytes: 0,
            pre_total_bytes: 0,
            pre_free_bytes: 0,
            wal_bytes_after: 0,
            db_bytes_after: 0,
            total_bytes_after: 0,
            free_bytes_after: 0,
            error: None,
        }
    }

    fn worker(
        shared: Arc<Mutex<Shared>>,
        handle: Option<thread::JoinHandle<()>>,
    ) -> CheckpointWorker {
        CheckpointWorker {
            stop: Arc::new(AtomicBool::new(false)),
            restart_requested: Arc::new(AtomicBool::new(false)),
            truncate_requested: Arc::new(AtomicBool::new(false)),
            physical_pressure: Arc::new(AtomicBool::new(false)),
            alive: Arc::new(AtomicBool::new(true)),
            shared,
            handoff: Arc::new(ResetHandoff::new(Duration::from_millis(10))),
            handle,
        }
    }

    #[test]
    fn worker_finish_clears_liveness_and_closes_handoff_on_panic() {
        let alive = Arc::new(AtomicBool::new(true));
        let handoff = Arc::new(ResetHandoff::new(Duration::from_secs(30)));
        let worker_alive = alive.clone();
        let worker_handoff = handoff.clone();

        let joined = thread::spawn(move || {
            let _finish = WorkerFinish {
                alive: worker_alive,
                handoff: worker_handoff,
            };
            panic!("worker panic");
        })
        .join();

        assert!(joined.is_err());
        assert!(!alive.load(Ordering::SeqCst));
        assert!(handoff.lock_state().closed);
    }

    #[test]
    fn stop_report_records_join_panic_distinctly() {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let worker = worker(shared, Some(thread::spawn(|| panic!("join boom"))));

        let report = worker.stop_with_report();

        let panic = report
            .stats
            .last_join_panic
            .expect("join panic is reported");
        assert!(panic.contains("join boom"));
        assert!(report.final_checkpoint.is_none());
    }

    #[test]
    fn drop_does_not_overwrite_stop_wait_when_handle_was_consumed() {
        let shared = Arc::new(Mutex::new(Shared::default()));
        shared.lock().unwrap().stats.last_stop_wait_ns = 4242;

        drop(worker(shared.clone(), None));

        assert_eq!(shared.lock().unwrap().stats.last_stop_wait_ns, 4242);
    }

    #[test]
    fn final_report_distinguishes_busy_incomplete_and_failed_outcomes() {
        let page_size = 4096;
        let mut event = event();
        event.busy = 1;
        event.log_frames = 100;
        event.checkpointed_frames = 40;

        let busy = final_checkpoint_report(
            &event,
            false,
            Some(LastAttemptSample {
                log_frames: 100,
                checkpointed_frames: 40,
                busy: 1,
            }),
            page_size,
        );
        assert!(busy.busy);
        assert!(!busy.passive_complete);
        assert!(!busy.complete);
        assert_eq!(busy.stalled, Some(true));
        assert_eq!(busy.backlog_frames, Some(60));
        assert_eq!(busy.backlog_bytes, Some(60 * page_size));
        assert!(!busy.truncate_attempted);

        event.error = Some("wal_checkpoint(PASSIVE): disk I/O error".to_string());
        let failed = final_checkpoint_report(&event, false, None, page_size);
        assert_eq!(
            failed.error.as_deref(),
            Some("wal_checkpoint(PASSIVE): disk I/O error")
        );
        assert!(!failed.passive_complete);
        assert!(!failed.complete);
        assert_eq!(failed.stalled, None);
        assert_eq!(failed.backlog_frames, None);
        assert_eq!(failed.backlog_bytes, None);

        event.error = None;
        event.busy = 0;
        event.log_frames = 100;
        event.checkpointed_frames = 100;
        event.mode = CheckpointMode::Truncate;
        event.truncate_attempts = 1;
        event.truncate_ok = true;

        let complete = final_checkpoint_report(
            &event,
            true,
            Some(LastAttemptSample {
                log_frames: 100,
                checkpointed_frames: 100,
                busy: 0,
            }),
            page_size,
        );
        assert!(complete.passive_complete);
        assert!(complete.complete);
        assert!(!complete.busy);
        assert_eq!(complete.stalled, Some(false));
        assert_eq!(complete.backlog_frames, Some(0));
        assert_eq!(complete.backlog_bytes, Some(0));
        assert!(complete.truncate_attempted);
        assert!(complete.truncate_ok);
        assert!(complete.error.is_none());
    }

    #[test]
    fn final_report_uses_last_truncate_sample_not_historical_max_counters() {
        let page_size = 4096;
        let mut event = event();
        // Historical maxima from a complete PASSIVE. A naive report that pairs
        // these max counters would call every TRUNCATE outcome complete.
        event.log_frames = 100;
        event.checkpointed_frames = 100;
        event.mode = CheckpointMode::Truncate;
        event.truncate_attempts = 1;

        // TRUNCATE reported busy and only 40/100 frames: not complete.
        event.busy = 1;
        event.truncate_busy = true;
        let busy = final_checkpoint_report(
            &event,
            true,
            Some(LastAttemptSample {
                log_frames: 100,
                checkpointed_frames: 40,
                busy: 1,
            }),
            page_size,
        );
        assert!(busy.passive_complete);
        assert!(
            !busy.complete,
            "busy TRUNCATE must not inherit PASSIVE completion"
        );
        assert!(busy.busy);
        assert_eq!(busy.stalled, Some(true));
        assert_eq!(busy.backlog_frames, Some(60));
        assert_eq!(busy.backlog_bytes, Some(60 * page_size));

        // TRUNCATE returned no busy but still only 40/100 frames: incomplete.
        event.busy = 0;
        event.truncate_busy = false;
        event.truncate_ok = true;
        let incomplete = final_checkpoint_report(
            &event,
            true,
            Some(LastAttemptSample {
                log_frames: 100,
                checkpointed_frames: 40,
                busy: 0,
            }),
            page_size,
        );
        assert!(incomplete.passive_complete);
        assert!(!incomplete.complete);
        assert!(!incomplete.busy);
        assert_eq!(incomplete.stalled, Some(true));
        assert_eq!(incomplete.backlog_frames, Some(60));
        assert_eq!(incomplete.backlog_bytes, Some(60 * page_size));

        // TRUNCATE failed: no usable final sample, so backlog/stalled are
        // unknown rather than inherited from the complete PASSIVE.
        event.error = Some("wal_checkpoint(TRUNCATE): disk I/O error".to_string());
        event.truncate_ok = false;
        event.truncate_busy = true;
        let failed = final_checkpoint_report(&event, true, None, page_size);
        assert!(failed.passive_complete);
        assert!(!failed.complete);
        assert_eq!(failed.stalled, None);
        assert_eq!(failed.backlog_frames, None);
        assert_eq!(failed.backlog_bytes, None);
        assert_eq!(
            failed.error.as_deref(),
            Some("wal_checkpoint(TRUNCATE): disk I/O error")
        );
    }

    #[test]
    fn reset_suppression_requires_unchanged_generation_and_no_frame_growth() {
        let generation = Some((7, 11));
        let mark = Some(ResetMark {
            generation,
            log_frames: 900,
        });
        // Same generation, no new frames: the previous reset already covered it.
        assert!(reset_is_suppressed(mark, generation, 900));
        assert!(reset_is_suppressed(mark, generation, 0));
        // Same generation, but the live cycle gained frames: rearm.
        assert!(!reset_is_suppressed(mark, generation, 901));
        // A new generation, an unknown generation, or no prior reset: rearm.
        assert!(!reset_is_suppressed(mark, Some((7, 12)), 900));
        assert!(!reset_is_suppressed(mark, None, 900));
        assert!(!reset_is_suppressed(None, generation, 900));
        let unknown_mark = Some(ResetMark {
            generation: None,
            log_frames: 900,
        });
        assert!(!reset_is_suppressed(unknown_mark, generation, 900));
    }
}
