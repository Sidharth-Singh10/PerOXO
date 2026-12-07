//! Bounded admission for gateway persistence work.
//!
//! The scheduler does not queue work. It reserves a per-class *work* permit
//! without blocking; if no permit is free the caller is rejected immediately.
//! A task that is admitted holds that permit for its whole lifecycle, so the
//! number of live tasks is bounded by construction. A separate per-class *RPC*
//! permit is held only while a storage call is actually in flight and is
//! released before exponential backoff, so sleeping retries do not occupy a
//! storage slot.
//!
//! Two classes keep the write path isolated from read/query work:
//!
//! | class  | work permits | RPC permits | used by |
//! |--------|--------------|-------------|---------|
//! | live   | 256          | 192         | DM/room writes, read-cursor commit |
//! | query  | 64           | 40          | history, sync, receipt validation |
//!
//! The pools are independent, so a history/query burst cannot consume the
//! permits reserved for writes and read-cursor commits. Work permits bound the
//! number of admitted tasks; RPC permits bound external calls. Every job also
//! carries a deadline, so a stalled backend cannot pin a task indefinitely.
//! Progress is bounded by that budget, not assumed.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::{Instant, timeout};

use super::error::{AdmissionError, JobError};
use crate::metrics::{Metrics, PersistenceInflightGuard, PersistenceKind, PersistenceOutcome};

/// Per-class permit budgets. The defaults preserve the previous total
/// concurrency ceiling (256) while partitioning it so live traffic always has
/// a floor.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SchedulerConfig {
    pub live_work: usize,
    pub live_rpc: usize,
    pub query_work: usize,
    pub query_rpc: usize,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            live_work: 256,
            live_rpc: 192,
            query_work: 64,
            query_rpc: 40,
        }
    }
}

const SHUTDOWN_CANCEL_GRACE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkClass {
    Live,
    Query,
}

impl WorkClass {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Query => "query",
        }
    }
}

#[derive(Debug)]
struct ClassLimits {
    work: Arc<Semaphore>,
    rpc: Arc<Semaphore>,
}

impl ClassLimits {
    fn new(work: usize, rpc: usize) -> Self {
        debug_assert!(work >= rpc, "work permits must cover RPC permits");
        Self {
            work: Arc::new(Semaphore::new(work)),
            rpc: Arc::new(Semaphore::new(rpc)),
        }
    }
}

#[derive(Debug, Default)]
struct AdmissionState {
    closed: bool,
}

pub(crate) struct PersistenceScheduler {
    live: ClassLimits,
    query: ClassLimits,
    admission: Mutex<AdmissionState>,
    active: AtomicUsize,
    idle: Notify,
    /// Second-phase shutdown signal. After the normal grace period, admitted
    /// jobs observe this and drop their in-flight RPC instead of running until
    /// the process exits.
    cancel_tx: watch::Sender<bool>,
    meters: Arc<KindMeters>,
}

impl PersistenceScheduler {
    pub(crate) fn new(config: SchedulerConfig) -> Self {
        Self {
            live: ClassLimits::new(config.live_work, config.live_rpc),
            query: ClassLimits::new(config.query_work, config.query_rpc),
            admission: Mutex::new(AdmissionState::default()),
            active: AtomicUsize::new(0),
            idle: Notify::new(),
            cancel_tx: watch::channel(false).0,
            meters: Arc::new(KindMeters::default()),
        }
    }

    fn limits(&self, class: WorkClass) -> &ClassLimits {
        match class {
            WorkClass::Live => &self.live,
            WorkClass::Query => &self.query,
        }
    }

    /// Reserves one work permit for `class` without waiting.
    ///
    /// This is intentionally synchronous: it is called from the router and
    /// room actor loops, which must never block on persistence. A rejected
    /// caller receives an immediate terminal error instead of a queued task.
    pub(crate) fn try_start(
        self: &Arc<Self>,
        class: WorkClass,
    ) -> Result<WorkPermit, AdmissionError> {
        let limits = self.limits(class);
        let admission = self
            .admission
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if admission.closed {
            return Err(AdmissionError::ShuttingDown);
        }

        let permit = limits
            .work
            .clone()
            .try_acquire_owned()
            .map_err(|_| AdmissionError::Overloaded)?;

        self.active.fetch_add(1, Ordering::AcqRel);
        Ok(WorkPermit {
            _permit: permit,
            scheduler: Arc::clone(self),
        })
    }

    /// Acquires an RPC permit, bounded by the job deadline. The caller must
    /// drop the permit before sleeping for a retry.
    pub(crate) async fn acquire_rpc(
        &self,
        class: WorkClass,
        deadline: Instant,
    ) -> Result<OwnedSemaphorePermit, JobError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(JobError::Retryable(
                "persistence deadline elapsed".to_string(),
            ));
        }

        let semaphore = self.limits(class).rpc.clone();
        match timeout(remaining, semaphore.acquire_owned()).await {
            Ok(Ok(permit)) => Ok(permit),
            Ok(Err(_)) => Err(JobError::ShuttingDown),
            Err(_) => Err(JobError::Retryable(format!(
                "{} persistence queue timed out",
                class.as_str()
            ))),
        }
    }

    /// Stops admitting work, waits up to `grace` for admitted jobs to finish,
    /// then signals cancellation and waits up to `SHUTDOWN_CANCEL_GRACE` for
    /// them to observe it. A task stuck in a non-cancellable synchronous
    /// section can only be stopped by runtime teardown, but every storage wait
    /// and backoff sleep is cancellation-aware. Concurrent callers all wait on
    /// the same in-flight set.
    pub(crate) async fn shutdown(&self, grace: Duration) {
        {
            let mut admission = self
                .admission
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Idempotent: every caller that observed shutdown still waits for
            // the same in-flight set rather than returning early.
            admission.closed = true;
        }

        if self.wait_for_active(Instant::now() + grace).await {
            return;
        }

        tracing::warn!(
            active = self.active.load(Ordering::Acquire),
            "persistence shutdown grace elapsed; cancelling in-flight jobs"
        );

        // Explicit second phase: admitted tasks select on this signal around
        // the whole retry loop, so an outstanding RPC or backoff sleep is
        // dropped instead of continuing until the runtime exits.
        let _ = self.cancel_tx.send(true);

        if !self
            .wait_for_active(Instant::now() + SHUTDOWN_CANCEL_GRACE)
            .await
        {
            tracing::error!(
                active = self.active.load(Ordering::Acquire),
                "persistence jobs did not observe shutdown cancellation"
            );
        }
    }

    async fn wait_for_active(&self, deadline: Instant) -> bool {
        loop {
            if self.active.load(Ordering::Acquire) == 0 {
                return true;
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }

            let notified = self.idle.notified();
            if self.active.load(Ordering::Acquire) == 0 {
                return true;
            }

            if timeout(remaining, notified).await.is_err() {
                return false;
            }
        }
    }

    pub(crate) fn cancel_receiver(&self) -> watch::Receiver<bool> {
        self.cancel_tx.subscribe()
    }

    pub(crate) fn meters(&self) -> Arc<KindMeters> {
        Arc::clone(&self.meters)
    }

    #[cfg(test)]
    pub(crate) fn active_jobs(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn available_rpc(&self, class: WorkClass) -> usize {
        self.limits(class).rpc.available_permits()
    }
}

/// A reserved work slot. Dropping it releases the slot and wakes a shutdown
/// waiter when the last job finishes.
pub(crate) struct WorkPermit {
    _permit: OwnedSemaphorePermit,
    scheduler: Arc<PersistenceScheduler>,
}

impl Drop for WorkPermit {
    fn drop(&mut self) {
        let previous = self.scheduler.active.fetch_sub(1, Ordering::AcqRel);
        if previous == 1 {
            // Wake every shutdown caller that is already registered, and store
            // one permit for a caller that is between its active check and its
            // first poll. `notify_one` alone would strand all but one waiter.
            self.scheduler.idle.notify_waiters();
            self.scheduler.idle.notify_one();
        }
    }
}

// ---------------------------------------------------------------------------
// Per-kind telemetry
// ---------------------------------------------------------------------------

#[derive(Default)]
pub(crate) struct KindMeter {
    pending: AtomicUsize,
    inflight: AtomicUsize,
}

impl KindMeter {
    fn pending_add(&self, kind: PersistenceKind) {
        let pending = self.pending.fetch_add(1, Ordering::AcqRel) + 1;
        Metrics::persistence_pending(kind, pending);
    }

    fn pending_sub(&self, kind: PersistenceKind) {
        let previous = self.pending.fetch_sub(1, Ordering::AcqRel);
        Metrics::persistence_pending(kind, previous.saturating_sub(1));
    }

    fn inflight_inc(&self) {
        self.inflight.fetch_add(1, Ordering::AcqRel);
    }

    fn inflight_dec(&self) {
        self.inflight.fetch_sub(1, Ordering::AcqRel);
    }

    #[cfg(test)]
    fn pending(&self) -> usize {
        self.pending.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn inflight(&self) -> usize {
        self.inflight.load(Ordering::Acquire)
    }
}

#[derive(Default)]
pub(crate) struct KindMeters {
    direct_message: KindMeter,
    room_message: KindMeter,
    read_receipt: KindMeter,
}

impl KindMeters {
    fn meter(&self, kind: PersistenceKind) -> &KindMeter {
        match kind {
            PersistenceKind::DirectMessage => &self.direct_message,
            PersistenceKind::RoomMessage => &self.room_message,
            PersistenceKind::ReadReceipt => &self.read_receipt,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GuardPhase {
    Idle,
    Pending,
    Inflight,
    Done,
}

/// Tracks one job's pending/in-flight state for the bounded metrics API and
/// guarantees the gauge is decremented exactly once, even if the task is
/// cancelled.
pub(crate) struct KindGuard {
    meters: Arc<KindMeters>,
    kind: PersistenceKind,
    phase: GuardPhase,
    /// RAII gauge for the current attempt. Dropping it, including through task
    /// cancellation or panic, always decrements the metric.
    inflight_guard: Option<PersistenceInflightGuard>,
}

impl KindGuard {
    pub(crate) fn new(meters: Arc<KindMeters>, kind: PersistenceKind) -> Self {
        Self {
            meters,
            kind,
            phase: GuardPhase::Idle,
            inflight_guard: None,
        }
    }

    pub(crate) fn submitted(&mut self) {
        if self.phase == GuardPhase::Done {
            return;
        }
        self.meter().pending_add(self.kind);
        self.phase = GuardPhase::Pending;
    }

    pub(crate) fn begin_attempt(&mut self) {
        match self.phase {
            GuardPhase::Pending => self.meter().pending_sub(self.kind),
            GuardPhase::Inflight => {
                self.inflight_guard.take();
                self.meter().inflight_dec();
            }
            GuardPhase::Idle | GuardPhase::Done => {}
        }

        self.meter().inflight_inc();
        self.inflight_guard = Some(Metrics::persistence_inflight(self.kind));
        self.phase = GuardPhase::Inflight;
        Metrics::persistence_attempt(self.kind);
    }

    pub(crate) fn end_attempt(&mut self) {
        if self.phase == GuardPhase::Inflight {
            self.inflight_guard.take();
            self.meter().inflight_dec();
        }
        self.phase = GuardPhase::Idle;
    }

    pub(crate) fn retry(&mut self) {
        if self.phase == GuardPhase::Done {
            return;
        }
        self.meter().pending_add(self.kind);
        self.phase = GuardPhase::Pending;
        Metrics::persistence_retry(self.kind);
    }

    pub(crate) fn finish(&mut self, outcome: PersistenceOutcome) {
        match self.phase {
            GuardPhase::Pending => self.meter().pending_sub(self.kind),
            GuardPhase::Inflight => {
                self.inflight_guard.take();
                self.meter().inflight_dec();
            }
            GuardPhase::Idle | GuardPhase::Done => {}
        }

        self.phase = GuardPhase::Done;
        Metrics::persistence_outcome(self.kind, outcome);
    }

    fn meter(&self) -> &KindMeter {
        self.meters.meter(self.kind)
    }

    #[cfg(test)]
    pub(crate) fn pending(&self) -> usize {
        self.meter().pending()
    }

    #[cfg(test)]
    pub(crate) fn inflight(&self) -> usize {
        self.meter().inflight()
    }
}

impl Drop for KindGuard {
    fn drop(&mut self) {
        if self.phase == GuardPhase::Done {
            return;
        }

        match self.phase {
            GuardPhase::Pending => self.meter().pending_sub(self.kind),
            GuardPhase::Inflight => {
                self.inflight_guard.take();
                self.meter().inflight_dec();
            }
            GuardPhase::Idle | GuardPhase::Done => {}
        }
        self.phase = GuardPhase::Done;
        Metrics::persistence_exhausted(self.kind);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> SchedulerConfig {
        SchedulerConfig {
            live_work: 2,
            live_rpc: 1,
            query_work: 2,
            query_rpc: 1,
        }
    }

    #[test]
    fn work_permits_bound_admission_without_queueing() {
        let scheduler = Arc::new(PersistenceScheduler::new(test_config()));

        let first = scheduler.try_start(WorkClass::Live).expect("first");
        let second = scheduler.try_start(WorkClass::Live).expect("second");
        assert!(matches!(
            scheduler.try_start(WorkClass::Live),
            Err(AdmissionError::Overloaded)
        ));

        drop(first);
        assert!(scheduler.try_start(WorkClass::Live).is_ok());
        drop(second);
    }

    #[tokio::test]
    async fn shutdown_rejects_new_work() {
        let scheduler = Arc::new(PersistenceScheduler::new(test_config()));
        scheduler.shutdown(Duration::from_millis(5)).await;

        assert!(matches!(
            scheduler.try_start(WorkClass::Live),
            Err(AdmissionError::ShuttingDown)
        ));
    }

    #[tokio::test]
    async fn shutdown_waits_for_admitted_work() {
        let scheduler = Arc::new(PersistenceScheduler::new(test_config()));
        let permit = scheduler.try_start(WorkClass::Live).expect("permit");

        let holder = {
            let scheduler = Arc::clone(&scheduler);
            tokio::spawn(async move {
                let _scheduler = scheduler;
                tokio::time::sleep(Duration::from_millis(20)).await;
                drop(permit);
            })
        };

        let started = Instant::now();
        scheduler.shutdown(Duration::from_secs(1)).await;
        assert!(started.elapsed() >= Duration::from_millis(15));
        assert_eq!(scheduler.active_jobs(), 0);

        holder.await.expect("holder");
    }

    #[tokio::test]
    async fn shutdown_grace_bounds_a_stuck_job() {
        let scheduler = Arc::new(PersistenceScheduler::new(test_config()));
        let permit = scheduler.try_start(WorkClass::Live).expect("permit");

        let started = Instant::now();
        scheduler.shutdown(Duration::from_millis(10)).await;
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(scheduler.active_jobs(), 1);

        drop(permit);
        assert_eq!(scheduler.active_jobs(), 0);
    }

    #[test]
    fn kind_guard_tracks_pending_and_inflight_and_clears_on_drop() {
        let scheduler = Arc::new(PersistenceScheduler::new(test_config()));
        let mut guard = KindGuard::new(scheduler.meters(), PersistenceKind::DirectMessage);

        guard.submitted();
        assert_eq!(guard.pending(), 1);
        assert_eq!(guard.inflight(), 0);

        guard.begin_attempt();
        assert_eq!(guard.pending(), 0);
        assert_eq!(guard.inflight(), 1);

        guard.end_attempt();
        assert_eq!(guard.inflight(), 0);

        guard.retry();
        assert_eq!(guard.pending(), 1);

        guard.begin_attempt();
        assert_eq!(guard.inflight(), 1);
        drop(guard);
        assert_eq!(
            scheduler
                .meters()
                .meter(PersistenceKind::DirectMessage)
                .pending(),
            0
        );
        assert_eq!(
            scheduler
                .meters()
                .meter(PersistenceKind::DirectMessage)
                .inflight(),
            0
        );
    }
    #[tokio::test]
    async fn concurrent_shutdown_callers_both_wake_when_the_last_job_finishes() {
        let scheduler = Arc::new(PersistenceScheduler::new(test_config()));
        let permit = scheduler.try_start(WorkClass::Live).expect("permit");

        let first = {
            let scheduler = Arc::clone(&scheduler);
            tokio::spawn(async move {
                scheduler.shutdown(Duration::from_secs(2)).await;
            })
        };
        let second = {
            let scheduler = Arc::clone(&scheduler);
            tokio::spawn(async move {
                scheduler.shutdown(Duration::from_secs(2)).await;
            })
        };

        tokio::time::sleep(Duration::from_millis(10)).await;
        let started = Instant::now();
        drop(permit);

        tokio::time::timeout(Duration::from_millis(500), async {
            first.await.expect("first shutdown");
            second.await.expect("second shutdown");
        })
        .await
        .expect("both shutdown callers must wake when the last job finishes");

        assert!(started.elapsed() < Duration::from_millis(500));
    }
}
