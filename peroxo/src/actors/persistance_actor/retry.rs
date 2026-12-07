//! Retry policy and bounded task spawning for persistence work.
//!
//! This module is the reusable worker path: every persistence submission goes
//! through [`spawn_bounded`], which reserves a work permit, runs the same
//! capped/backoff attempt loop, and reports a typed result. There is no journal
//! trait and no storage abstraction; the payload stays concrete and owned by
//! the caller. A future backfill/replay can submit through the same path as an
//! ordinary query job; no disabled infrastructure is reserved today.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::{Instant, sleep};
use uuid::Uuid;

use super::error::{AttemptError, JobError};
use super::scheduler::{KindGuard, PersistenceScheduler, WorkClass};
use crate::metrics::{Metrics, PersistenceKind, PersistenceOutcome};

/// One concrete execution policy. The values are deliberately small and
/// explicit so tests can construct one without environment-dependent
/// configuration.
#[derive(Clone, Copy, Debug)]
pub(crate) struct JobPolicy {
    pub class: WorkClass,
    /// Metrics lane, when this job is a message/read-receipt operation.
    /// History and sync have no matching lane and pass `None`.
    pub kind: Option<PersistenceKind>,
    pub op_name: &'static str,
    /// Whole-job budget, starting at submission time. Includes queue wait,
    /// every attempt, and backoff.
    pub budget: Duration,
    /// Timeout for one storage attempt.
    pub attempt_timeout: Duration,
    /// Total attempts, including the first.
    pub max_attempts: u8,
    pub backoff_base: Duration,
    pub backoff_cap: Duration,
    /// Test hook for deterministic jitter. Production policies use `None` and
    /// derive a seed from UUID v4 randomness.
    pub jitter_seed: Option<u64>,
}

impl JobPolicy {
    pub(crate) const DM: Self = Self {
        class: WorkClass::Live,
        kind: Some(PersistenceKind::DirectMessage),
        op_name: "write_dm",
        budget: Duration::from_secs(10),
        attempt_timeout: Duration::from_secs(3),
        max_attempts: 3,
        backoff_base: Duration::from_millis(100),
        backoff_cap: Duration::from_millis(500),
        jitter_seed: None,
    };

    pub(crate) const ROOM: Self = Self {
        class: WorkClass::Live,
        kind: Some(PersistenceKind::RoomMessage),
        op_name: "write_room_message",
        budget: Duration::from_secs(10),
        attempt_timeout: Duration::from_secs(3),
        max_attempts: 3,
        backoff_base: Duration::from_millis(100),
        backoff_cap: Duration::from_millis(500),
        jitter_seed: None,
    };

    #[cfg(all(feature = "persistence", not(feature = "mongo_db")))]
    pub(crate) const RECEIPT_VALIDATE: Self = Self {
        class: WorkClass::Query,
        kind: Some(PersistenceKind::ReadReceipt),
        op_name: "validate_read_receipt",
        budget: Duration::from_secs(6),
        attempt_timeout: Duration::from_secs(2),
        max_attempts: 2,
        backoff_base: Duration::from_millis(50),
        backoff_cap: Duration::from_millis(250),
        jitter_seed: None,
    };

    #[cfg(all(feature = "persistence", not(feature = "mongo_db")))]
    pub(crate) const RECEIPT_COMMIT: Self = Self {
        class: WorkClass::Live,
        kind: Some(PersistenceKind::ReadReceipt),
        op_name: "mark_conversation_read",
        budget: Duration::from_secs(7),
        attempt_timeout: Duration::from_secs(2),
        max_attempts: 2,
        backoff_base: Duration::from_millis(100),
        backoff_cap: Duration::from_millis(300),
        jitter_seed: None,
    };

    pub(crate) const HISTORY: Self = Self {
        class: WorkClass::Query,
        kind: None,
        op_name: "get_paginated_messages",
        budget: Duration::from_secs(6),
        attempt_timeout: Duration::from_secs(2),
        max_attempts: 2,
        backoff_base: Duration::from_millis(50),
        backoff_cap: Duration::from_millis(250),
        jitter_seed: None,
    };

    pub(crate) const ROOM_HISTORY: Self = Self {
        class: WorkClass::Query,
        kind: None,
        op_name: "get_paginated_room_messages",
        budget: Duration::from_secs(6),
        attempt_timeout: Duration::from_secs(2),
        max_attempts: 2,
        backoff_base: Duration::from_millis(50),
        backoff_cap: Duration::from_millis(250),
        jitter_seed: None,
    };

    pub(crate) const SYNC: Self = Self {
        class: WorkClass::Query,
        kind: None,
        op_name: "sync_messages",
        budget: Duration::from_secs(6),
        attempt_timeout: Duration::from_secs(2),
        max_attempts: 2,
        backoff_base: Duration::from_millis(50),
        backoff_cap: Duration::from_millis(250),
        jitter_seed: None,
    };
}

/// Capped exponential backoff with full jitter. Deterministic for a fixed
/// seed; production seeds from `Uuid::new_v4()` so retries do not synchronise.
pub(crate) fn backoff_delay(attempt: u8, seed: u64, base: Duration, cap: Duration) -> Duration {
    if attempt == 0 {
        return Duration::ZERO;
    }

    let exponent = u32::from(attempt.saturating_sub(1)).min(20);
    let factor = 1u64 << exponent;
    let base_ms = u64::try_from(base.as_millis()).unwrap_or(u64::MAX);
    let cap_ms = u64::try_from(cap.as_millis()).unwrap_or(u64::MAX);
    let window_ms = base_ms.saturating_mul(factor).min(cap_ms);

    if window_ms == 0 {
        return Duration::ZERO;
    }

    // Full jitter in [0, window]. The cap is small in practice, so `+ 1`
    // cannot overflow.
    Duration::from_millis(seed % (window_ms + 1))
}

fn random_seed() -> u64 {
    Uuid::new_v4().as_u128() as u64
}

/// Runs one job's attempts with capped exponential backoff.
///
/// The caller owns the work permit. This function acquires and releases an RPC
/// permit per attempt; the permit is dropped *before* sleeping, so a retry
/// does not occupy a storage slot.
pub(crate) async fn run_with_retry<T, F, Fut>(
    scheduler: &PersistenceScheduler,
    policy: JobPolicy,
    deadline: Instant,
    meter: &mut Option<KindGuard>,
    mut attempt: F,
) -> Result<T, JobError>
where
    F: FnMut(Duration) -> Fut,
    Fut: Future<Output = Result<T, AttemptError>>,
{
    let mut attempts = 0u8;

    loop {
        if Instant::now() >= deadline {
            return Err(JobError::Retryable(format!(
                "{} exceeded its deadline",
                policy.op_name
            )));
        }

        let rpc_permit = scheduler.acquire_rpc(policy.class, deadline).await?;

        attempts += 1;
        if let Some(meter) = meter.as_mut() {
            meter.begin_attempt();
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        let attempt_timeout = policy.attempt_timeout.min(remaining);
        let outcome = tokio::time::timeout(attempt_timeout, attempt(attempt_timeout)).await;

        // Release the storage slot before any backoff sleep.
        drop(rpc_permit);

        if let Some(meter) = meter.as_mut() {
            meter.end_attempt();
        }

        match outcome {
            Ok(Ok(value)) => return Ok(value),
            Ok(Err(error)) => {
                if attempts >= policy.max_attempts || !error.retryable() {
                    return Err(error.into_job_error());
                }

                let delay = backoff_delay(
                    attempts,
                    policy.jitter_seed.unwrap_or_else(random_seed),
                    policy.backoff_base,
                    policy.backoff_cap,
                );

                if Instant::now() + delay >= deadline {
                    return Err(error.into_job_error());
                }

                if let Some(meter) = meter.as_mut() {
                    meter.retry();
                }

                tracing::warn!(
                    op = policy.op_name,
                    attempt = attempts,
                    delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                    error = %error,
                    "persistence attempt failed; retrying"
                );
                sleep(delay).await;
            }
            Err(_) => {
                let error = AttemptError::Timeout;
                if attempts >= policy.max_attempts {
                    return Err(error.into_job_error());
                }

                let delay = backoff_delay(
                    attempts,
                    policy.jitter_seed.unwrap_or_else(random_seed),
                    policy.backoff_base,
                    policy.backoff_cap,
                );

                if Instant::now() + delay >= deadline {
                    return Err(error.into_job_error());
                }

                if let Some(meter) = meter.as_mut() {
                    meter.retry();
                }

                tracing::warn!(
                    op = policy.op_name,
                    attempt = attempts,
                    delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                    "persistence attempt timed out; retrying"
                );
                sleep(delay).await;
            }
        }
    }
}

/// Ensures a completion callback runs exactly once, including when the task is
/// aborted during shutdown. Without this, an aborted job would leave the
/// caller's oneshot receiver hanging until its own timeout.
type Completion<T> = Box<dyn FnOnce(Result<T, JobError>) + Send + 'static>;

struct CompletionGuard<T> {
    complete: Option<Completion<T>>,
}

impl<T> CompletionGuard<T> {
    fn new(complete: impl FnOnce(Result<T, JobError>) + Send + 'static) -> Self {
        Self {
            complete: Some(Box::new(complete)),
        }
    }

    fn finish(&mut self, result: Result<T, JobError>) {
        if let Some(complete) = self.complete.take() {
            complete(result);
        }
    }
}

impl<T> Drop for CompletionGuard<T> {
    fn drop(&mut self) {
        if let Some(complete) = self.complete.take() {
            complete(Err(JobError::Retryable(
                "persistence task cancelled".to_string(),
            )));
        }
    }
}

/// Resolves once the scheduler's second-phase shutdown signal is set, or the
/// sender is dropped. Used inside each task so shutdown never leaves a write
/// running until the runtime is torn down.
async fn wait_for_cancel(cancel: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if *cancel.borrow() {
            return;
        }
        if cancel.changed().await.is_err() {
            return;
        }
    }
}

/// Reserves capacity before spawning. Returns `None` when the class is full or
/// the scheduler is draining; in that case `complete` has already been called
/// with a terminal error and no task was created.
///
/// The returned handle is only used by tests to cancel a job; production
/// callers can ignore it.
pub(crate) fn spawn_bounded<F, Fut, T>(
    scheduler: &Arc<PersistenceScheduler>,
    policy: JobPolicy,
    body: F,
    complete: impl FnOnce(Result<T, JobError>) + Send + 'static,
) -> Option<tokio::task::JoinHandle<()>>
where
    F: FnMut(Duration) -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, AttemptError>> + Send + 'static,
    T: Send + 'static,
{
    let work = match scheduler.try_start(policy.class) {
        Ok(work) => work,
        Err(error) => {
            if let Some(kind) = policy.kind {
                Metrics::persistence_rejected(kind);
            }
            complete(Err(JobError::from(error)));
            return None;
        }
    };

    let deadline = Instant::now() + policy.budget;
    let scheduler = Arc::clone(scheduler);
    let meters = scheduler.meters();
    let mut cancel = scheduler.cancel_receiver();

    // Build the guard before spawning. If the task is aborted before its
    // first poll, the future is dropped with the guard inside it, so the
    // completion still runs with a cancelled result instead of silently
    // dropping the caller's oneshot.
    let mut completion = CompletionGuard::new(complete);

    let handle = tokio::spawn(async move {
        let mut meter = policy
            .kind
            .map(|kind| KindGuard::new(Arc::clone(&meters), kind));

        if let Some(meter) = meter.as_mut() {
            meter.submitted();
        }

        let result = tokio::select! {
            biased;
            _ = wait_for_cancel(&mut cancel) => Err(JobError::Retryable(
                "persistence cancelled by shutdown".to_string(),
            )),
            result = run_with_retry(&scheduler, policy, deadline, &mut meter, body) => result,
        };

        let outcome = match &result {
            Ok(_) => PersistenceOutcome::Success,
            Err(error) => error.outcome(),
        };
        if let Some(meter) = meter.as_mut() {
            meter.finish(outcome);
        }

        completion.finish(result);
        drop(work);
    });

    Some(handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actors::persistance_actor::scheduler::SchedulerConfig;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::oneshot;
    use tonic::Status;

    fn test_scheduler() -> Arc<PersistenceScheduler> {
        Arc::new(PersistenceScheduler::new(SchedulerConfig {
            live_work: 4,
            live_rpc: 2,
            query_work: 2,
            query_rpc: 1,
        }))
    }

    fn test_policy(
        max_attempts: u8,
        attempt_timeout: Duration,
        budget: Duration,
        backoff_base: Duration,
        backoff_cap: Duration,
        jitter_seed: u64,
    ) -> JobPolicy {
        JobPolicy {
            class: WorkClass::Live,
            kind: None,
            op_name: "test",
            budget,
            attempt_timeout,
            max_attempts,
            backoff_base,
            backoff_cap,
            jitter_seed: Some(jitter_seed),
        }
    }

    async fn wait_result<T: Send + 'static>(
        rx: oneshot::Receiver<Result<T, JobError>>,
    ) -> Result<T, JobError> {
        rx.await
            .unwrap_or_else(|_| Err(JobError::Retryable("completion dropped".to_string())))
    }

    #[test]
    fn backoff_is_capped_and_deterministic() {
        assert_eq!(
            backoff_delay(1, 0, Duration::from_millis(100), Duration::from_millis(500)),
            Duration::ZERO
        );
        assert_eq!(
            backoff_delay(
                1,
                100,
                Duration::from_millis(100),
                Duration::from_millis(500)
            ),
            Duration::from_millis(100)
        );
        assert_eq!(
            backoff_delay(
                10,
                500,
                Duration::from_millis(100),
                Duration::from_millis(500)
            ),
            Duration::from_millis(500)
        );
        assert!(
            backoff_delay(
                3,
                12345,
                Duration::from_millis(100),
                Duration::from_millis(500)
            ) <= Duration::from_millis(400)
        );
    }

    #[tokio::test]
    async fn non_retryable_failure_is_not_retried() {
        let scheduler = test_scheduler();
        let policy = test_policy(
            5,
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_millis(1),
            Duration::from_millis(1),
            0,
        );
        let attempts = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = oneshot::channel();

        let attempts_for_body = Arc::clone(&attempts);
        let handle = spawn_bounded(
            &scheduler,
            policy,
            move |_timeout| {
                let attempts = Arc::clone(&attempts_for_body);
                async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    Err::<(), _>(AttemptError::Application {
                        message: "invalid".to_string(),
                        retryable: false,
                    })
                }
            },
            move |result| {
                let _ = tx.send(result);
            },
        )
        .expect("admitted");

        let result = wait_result(rx).await;
        assert!(matches!(result, Err(JobError::Permanent(_))));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        handle.await.expect("task");
    }

    #[tokio::test]
    async fn retryable_failure_retries_then_succeeds() {
        let scheduler = test_scheduler();
        let policy = test_policy(
            3,
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_millis(1),
            Duration::from_millis(1),
            0,
        );
        let attempts = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = oneshot::channel();

        let attempts_for_body = Arc::clone(&attempts);
        let handle = spawn_bounded(
            &scheduler,
            policy,
            move |_timeout| {
                let attempts = Arc::clone(&attempts_for_body);
                async move {
                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        Err(AttemptError::Status(Status::unavailable("later")))
                    } else {
                        Ok(())
                    }
                }
            },
            move |result| {
                let _ = tx.send(result);
            },
        )
        .expect("admitted");

        let result = wait_result(rx).await;
        assert!(result.is_ok(), "second attempt should succeed");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        handle.await.expect("task");
    }

    #[tokio::test]
    async fn retryable_failure_exhausts_attempts() {
        let scheduler = test_scheduler();
        let policy = test_policy(
            2,
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_millis(1),
            Duration::from_millis(1),
            0,
        );
        let attempts = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = oneshot::channel();

        let attempts_for_body = Arc::clone(&attempts);
        let handle = spawn_bounded(
            &scheduler,
            policy,
            move |_timeout| {
                let attempts = Arc::clone(&attempts_for_body);
                async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    Err::<(), _>(AttemptError::Status(Status::unavailable("down")))
                }
            },
            move |result| {
                let _ = tx.send(result);
            },
        )
        .expect("admitted");

        let result = wait_result(rx).await;
        assert!(matches!(result, Err(JobError::Retryable(_))));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        handle.await.expect("task");
    }

    #[tokio::test]
    async fn retry_budget_is_respected() {
        let scheduler = test_scheduler();
        let policy = test_policy(
            100,
            Duration::from_millis(10),
            Duration::from_millis(60),
            Duration::from_millis(1),
            Duration::from_millis(2),
            0,
        );
        let attempts = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = oneshot::channel();

        let attempts_for_body = Arc::clone(&attempts);
        let started = Instant::now();
        let handle = spawn_bounded(
            &scheduler,
            policy,
            move |_timeout| {
                let attempts = Arc::clone(&attempts_for_body);
                async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Ok(())
                }
            },
            move |result| {
                let _ = tx.send(result);
            },
        )
        .expect("admitted");

        let result = wait_result(rx).await;
        assert!(matches!(result, Err(JobError::Retryable(_))));
        assert!(started.elapsed() < Duration::from_millis(500));
        assert!(attempts.load(Ordering::SeqCst) < 100);
        handle.await.expect("task");
    }

    #[tokio::test]
    async fn rpc_permit_is_released_during_backoff() {
        let scheduler = Arc::new(PersistenceScheduler::new(SchedulerConfig {
            live_work: 2,
            live_rpc: 1,
            query_work: 1,
            query_rpc: 1,
        }));
        let policy = test_policy(
            2,
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_millis(100),
            Duration::from_millis(100),
            u64::MAX,
        );
        let attempts = Arc::new(AtomicUsize::new(0));
        let (failed_tx, failed_rx) = oneshot::channel();
        let (tx, rx) = oneshot::channel();

        let attempts_for_body = Arc::clone(&attempts);
        let mut failed_tx = Some(failed_tx);
        let handle = spawn_bounded(
            &scheduler,
            policy,
            move |_timeout| {
                let attempts = Arc::clone(&attempts_for_body);
                let failed_tx = failed_tx.take();
                async move {
                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        if let Some(tx) = failed_tx {
                            let _ = tx.send(());
                        }
                        Err(AttemptError::Status(Status::unavailable("down")))
                    } else {
                        Ok(())
                    }
                }
            },
            move |result| {
                let _ = tx.send(result);
            },
        )
        .expect("admitted");

        failed_rx.await.expect("first attempt ran");
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(
            scheduler.available_rpc(WorkClass::Live),
            1,
            "RPC permit must be released before backoff"
        );

        let result = wait_result(rx).await;
        assert!(result.is_ok());
        handle.await.expect("task");
    }

    #[tokio::test]
    async fn admission_rejection_completes_without_running_the_body() {
        let scheduler = Arc::new(PersistenceScheduler::new(SchedulerConfig {
            live_work: 1,
            live_rpc: 1,
            query_work: 1,
            query_rpc: 1,
        }));
        let permit = scheduler.try_start(WorkClass::Live).expect("fill live");
        let policy = test_policy(
            1,
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_millis(1),
            Duration::from_millis(1),
            0,
        );
        let ran = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = oneshot::channel();

        let ran_for_body = Arc::clone(&ran);
        let handle = spawn_bounded(
            &scheduler,
            policy,
            move |_timeout| {
                let ran = Arc::clone(&ran_for_body);
                async move {
                    ran.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            },
            move |result| {
                let _ = tx.send(result);
            },
        );

        assert!(handle.is_none(), "full class must not spawn");
        assert!(matches!(wait_result(rx).await, Err(JobError::Overloaded)));
        assert_eq!(ran.load(Ordering::SeqCst), 0);

        drop(permit);
    }

    #[tokio::test]
    async fn cancelling_a_task_completes_it_as_retryable() {
        let scheduler = test_scheduler();
        let policy = test_policy(
            1,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_millis(1),
            Duration::from_millis(1),
            0,
        );
        let (tx, rx) = oneshot::channel();

        let handle = spawn_bounded(
            &scheduler,
            policy,
            |_timeout| async {
                std::future::pending::<()>().await;
                Ok::<(), AttemptError>(())
            },
            move |result| {
                let _ = tx.send(result);
            },
        )
        .expect("admitted");

        tokio::time::sleep(Duration::from_millis(10)).await;
        handle.abort();

        let result = wait_result(rx).await;
        assert!(matches!(result, Err(JobError::Retryable(_))));
    }

    #[tokio::test]
    async fn retries_reuse_the_same_payload() {
        let scheduler = test_scheduler();
        let policy = test_policy(
            2,
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_millis(1),
            Duration::from_millis(1),
            0,
        );
        let seen: Arc<Mutex<Vec<(String, i64)>>> = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = oneshot::channel();

        let payload = ("message-id".to_string(), 1_700_000_000_000i64);
        let seen_for_body = Arc::clone(&seen);
        let payload_for_body = payload.clone();
        let attempts = Arc::new(AtomicUsize::new(0));

        let handle = spawn_bounded(
            &scheduler,
            policy,
            move |_timeout| {
                let seen = Arc::clone(&seen_for_body);
                let payload = payload_for_body.clone();
                let attempts = Arc::clone(&attempts);
                async move {
                    seen.lock().unwrap().push(payload);
                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        Err(AttemptError::Status(Status::unavailable("later")))
                    } else {
                        Ok(())
                    }
                }
            },
            move |result| {
                let _ = tx.send(result);
            },
        )
        .expect("admitted");

        assert!(wait_result(rx).await.is_ok());
        handle.await.expect("task");

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen.iter().all(|value| value == &payload));
    }
    #[tokio::test]
    async fn shutdown_cancels_an_inflight_job_after_grace() {
        let scheduler = test_scheduler();
        let policy = test_policy(
            1,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_millis(1),
            Duration::from_millis(1),
            0,
        );
        let (tx, rx) = oneshot::channel();

        let handle = spawn_bounded(
            &scheduler,
            policy,
            |_timeout| async {
                std::future::pending::<()>().await;
                Ok::<(), AttemptError>(())
            },
            move |result| {
                let _ = tx.send(result);
            },
        )
        .expect("admitted");

        tokio::time::sleep(Duration::from_millis(10)).await;
        let started = Instant::now();
        scheduler.shutdown(Duration::from_millis(10)).await;
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "shutdown must cancel, not wait for the job deadline"
        );

        let result = wait_result(rx).await;
        assert!(matches!(result, Err(JobError::Retryable(_))));
        assert_eq!(scheduler.active_jobs(), 0);
        handle.await.expect("task");
    }
    #[tokio::test]
    async fn abort_before_first_poll_still_completes_with_cancellation() {
        let scheduler = test_scheduler();
        let policy = test_policy(
            1,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_millis(1),
            Duration::from_millis(1),
            0,
        );
        let (tx, rx) = oneshot::channel();

        let handle = spawn_bounded(
            &scheduler,
            policy,
            |_timeout| async {
                std::future::pending::<()>().await;
                Ok::<(), AttemptError>(())
            },
            move |result| {
                let _ = tx.send(result);
            },
        )
        .expect("admitted");

        // Abort without yielding first; the guard was constructed before the
        // spawn, so the completion callback must still run.
        handle.abort();

        let result = wait_result(rx).await;
        assert!(matches!(result, Err(JobError::Retryable(_))));
    }
}
