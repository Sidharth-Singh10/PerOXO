//! Bounded gateway adapter for the local SQLite admission journal.
//!
//! One dedicated OS thread owns the single [`Journal`] and is the only place a
//! SQLite call is made. Async callers clone [`LocalJournalHandle`], submit one
//! command through a bounded, non-blocking queue, and await a one-shot reply.
//! No SQLite work runs in a Tokio callback and no per-command `spawn_blocking`
//! is used.
//!
//! The adapter does not decide acceptance: it returns the journal's
//! [`AdmitOutcome`] unchanged. Only a committed `Accepted` or an exact
//! `Duplicate` is an acknowledgement. `JournalError::Busy` and commit
//! ambiguity remain failures, never acceptance.
//!
//! This module deliberately exposes no synthetic publication, reclamation,
//! maintenance or LWT operation. External persistence reports completion
//! through [`LocalJournalHandle::mark_persisted`] with the exact admission
//! binding. Remote publication is confirmed only through
//! [`LocalJournalHandle::confirm_remote_publication`] with a caller-supplied
//! trusted P2 contract.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use tokio::sync::oneshot;
use tokio::time::timeout;

pub use sqlite_journal::config::JournalConfig;
pub use sqlite_journal::journal::{
    AdmissionRequest, AdmitOutcome, CloseReport, JournalError, JournalStats, Lookup,
    PendingEnvelope, PendingPage, PublicationReport, RemotePublicationConfirmation, SettleBinding,
    SettlementReport, StreamPublication,
};

use sqlite_journal::journal::{
    Journal, KIND_DIRECT, KIND_ROOM, MAX_PENDING_PAGE, MAX_SETTLE_BATCH, is_valid_id,
    validate_content,
};

/// Default number of commands that may wait for the writer thread.
pub const DEFAULT_COMMAND_CAPACITY: usize = 256;

/// Upper bound accepted for a caller-supplied command capacity.
pub const MAX_COMMAND_CAPACITY: usize = 4_096;

/// Absolute deadline for one gateway operation, including open. A timed-out
/// command may still complete inside SQLite; a timed-out admission is not a
/// rejection and must be resolved with the same identity.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(5 * 60);

const WORKER_NAME: &str = "peroxo-local-journal";

/// Failure of a gateway operation.
///
/// Queue state is local to the adapter (`Full`, `Unavailable`, `TimedOut`);
/// every journal failure is preserved unchanged in [`LocalJournalError::Journal`]
/// so callers keep the core's conflict, capacity, ambiguity and validation
/// distinctions. [`JournalError::Busy`] is lifted to its own retryable variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalJournalError {
    /// The bounded submission queue has no free slot. Nothing was enqueued.
    Full,
    /// The writer returned `JournalError::Busy`. Nothing was acknowledged.
    Busy,
    /// The worker is shutting down, has exited, or could not be reached.
    Unavailable,
    /// The gateway deadline elapsed. The operation may still commit later.
    TimedOut,
    /// The request was rejected before submission.
    InvalidInput(&'static str),
    /// The core journal's structured error, unchanged.
    Journal(JournalError),
}

impl LocalJournalError {
    /// Whether retrying the same request can succeed without operator action.
    /// `TimedOut` is retryable only with the identical admission identity.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Full | Self::Busy | Self::TimedOut => true,
            Self::Journal(error) => error.is_retryable(),
            Self::Unavailable | Self::InvalidInput(_) => false,
        }
    }

    /// Whether this failure is a local capacity rejection.
    pub fn is_capacity(&self) -> bool {
        match self {
            Self::Full => true,
            Self::Journal(error) => error.is_capacity(),
            Self::Busy | Self::Unavailable | Self::TimedOut | Self::InvalidInput(_) => false,
        }
    }
}

impl std::fmt::Display for LocalJournalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Full => f.write_str("local journal submission queue is full"),
            Self::Busy => f.write_str("local journal writer is busy"),
            Self::Unavailable => f.write_str("local journal worker is unavailable"),
            Self::TimedOut => f.write_str("local journal command deadline elapsed"),
            Self::InvalidInput(message) => write!(f, "invalid local journal request: {message}"),
            Self::Journal(error) => write!(f, "local journal: {error}"),
        }
    }
}

impl std::error::Error for LocalJournalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Journal(error) => Some(error),
            _ => None,
        }
    }
}

impl From<JournalError> for LocalJournalError {
    fn from(value: JournalError) -> Self {
        match value {
            JournalError::Busy => Self::Busy,
            other => Self::Journal(other),
        }
    }
}

type Reply<T> = oneshot::Sender<Result<T, JournalError>>;

enum Command {
    Admit {
        request: AdmissionRequest,
        reply: Reply<AdmitOutcome>,
    },
    PendingPage {
        after_seq: i64,
        limit: usize,
        unsettled: bool,
        reply: Reply<PendingPage>,
    },
    MarkPersisted {
        targets: Vec<SettleBinding>,
        reply: Reply<SettlementReport>,
    },
    ConfirmRemotePublication {
        confirmation: RemotePublicationConfirmation,
        reply: Reply<PublicationReport>,
    },
    LookupAdmission {
        admission_seq: i64,
        reply: Reply<Option<Lookup>>,
    },
    Stats {
        reply: Reply<JournalStats>,
    },
    Shutdown,
}

struct Inner {
    commands: SyncSender<Command>,
    shutdown: Arc<AtomicBool>,
    close_report: Arc<Mutex<Option<Result<CloseReport, JournalError>>>>,
    join: Mutex<Option<JoinHandle<()>>>,
}

/// Cloneable async handle to one writer thread.
///
/// Cloning is cheap. Every clone shares the same bounded queue and the same
/// shutdown state. Submission never blocks: a full queue is an immediate
/// [`LocalJournalError::Full`].
#[derive(Clone)]
pub struct LocalJournalHandle {
    inner: Arc<Inner>,
}

impl LocalJournalHandle {
    /// Open an existing runtime journal and start its dedicated writer thread.
    ///
    /// `Journal::open_existing` is called on the worker thread; this future
    /// only waits for the startup result. It never creates a database. The
    /// supplied `command_capacity` must be in `1..=MAX_COMMAND_CAPACITY`.
    pub async fn open_existing(
        config: JournalConfig,
        command_capacity: usize,
    ) -> Result<Self, LocalJournalError> {
        if command_capacity == 0 || command_capacity > MAX_COMMAND_CAPACITY {
            return Err(LocalJournalError::InvalidInput(
                "command capacity out of range",
            ));
        }

        let (commands, receiver) = mpsc::sync_channel::<Command>(command_capacity);
        let shutdown = Arc::new(AtomicBool::new(false));
        let close_report = Arc::new(Mutex::new(None));
        let (startup_tx, startup_rx) = oneshot::channel::<Result<(), JournalError>>();

        let thread_shutdown = Arc::clone(&shutdown);
        let thread_report = Arc::clone(&close_report);
        let join = std::thread::Builder::new()
            .name(WORKER_NAME.to_string())
            .spawn(move || {
                let mut journal = match Journal::open_existing(config) {
                    Ok(journal) => {
                        let _ = startup_tx.send(Ok(()));
                        journal
                    }
                    Err(error) => {
                        let _ = startup_tx.send(Err(error));
                        return;
                    }
                };

                run_worker(&mut journal, &receiver, &thread_shutdown);
                let report = journal.close_with_report();
                lock(&thread_report).replace(report);
            })
            .map_err(|error| {
                tracing::error!(%error, "failed to start local journal writer thread");
                LocalJournalError::Unavailable
            })?;

        match timeout(COMMAND_TIMEOUT, startup_rx).await {
            Ok(Ok(Ok(()))) => Ok(Self {
                inner: Arc::new(Inner {
                    commands,
                    shutdown,
                    close_report,
                    join: Mutex::new(Some(join)),
                }),
            }),
            Ok(Ok(Err(error))) => {
                drop(join);
                Err(error.into())
            }
            Ok(Err(_)) => {
                drop(join);
                Err(LocalJournalError::Unavailable)
            }
            Err(_) => {
                shutdown.store(true, Ordering::Release);
                let _ = commands.try_send(Command::Shutdown);
                drop(join);
                Err(LocalJournalError::TimedOut)
            }
        }
    }

    /// Return the journal's exact admission outcome.
    ///
    /// `Accepted` and `Duplicate` are passed through unchanged; no synthetic
    /// id or acknowledgement is created here.
    pub async fn admit(
        &self,
        request: AdmissionRequest,
    ) -> Result<AdmitOutcome, LocalJournalError> {
        // Mirror the core's public input gate before the request can occupy a
        // queue slot. This is the same structured error the writer would
        // return; it only avoids queueing an oversized or malformed envelope.
        validate_request(&request)?;
        let reply = self.submit(|reply| Command::Admit { request, reply })?;
        await_reply(reply).await
    }

    /// Bounded keyset page over retained pending rows.
    ///
    /// This is the core's `pending_page`; each row carries its exact `state`
    /// (1 admitted, 2 persisted, 3 published, 4 quarantined). Use
    /// [`Self::pending_unsettled_page`] for the admitted/persisted/quarantined
    /// working set. `limit` must be in `1..=MAX_PENDING_PAGE`.
    pub async fn pending_page(
        &self,
        after_seq: i64,
        limit: usize,
    ) -> Result<PendingPage, LocalJournalError> {
        self.pending_page_inner(after_seq, limit, false).await
    }

    /// Bounded keyset page over un-published rows (states 1, 2 and 4).
    ///
    /// This is the core's `pending_unsettled_page`; `limit` must be in
    /// `1..=MAX_PENDING_PAGE`.
    pub async fn pending_unsettled_page(
        &self,
        after_seq: i64,
        limit: usize,
    ) -> Result<PendingPage, LocalJournalError> {
        self.pending_page_inner(after_seq, limit, true).await
    }

    async fn pending_page_inner(
        &self,
        after_seq: i64,
        limit: usize,
        unsettled: bool,
    ) -> Result<PendingPage, LocalJournalError> {
        if limit == 0 || limit > MAX_PENDING_PAGE {
            return Err(JournalError::InvalidInput("pending page limit out of range").into());
        }
        let reply = self.submit(|reply| Command::PendingPage {
            after_seq,
            limit,
            unsettled,
            reply,
        })?;
        await_reply(reply).await
    }

    /// Report external persistence for exact admission bindings.
    ///
    /// Each tuple is `(admission_seq, server_message_id, payload_fingerprint)`.
    /// The core rejects an unknown sequence or a binding mismatch; the adapter
    /// does not relax that check. At most `MAX_SETTLE_BATCH` bindings are
    /// accepted per call.
    pub async fn mark_persisted(
        &self,
        targets: Vec<SettleBinding>,
    ) -> Result<SettlementReport, LocalJournalError> {
        if targets.is_empty() {
            return Ok(SettlementReport::default());
        }
        if targets.len() > MAX_SETTLE_BATCH {
            return Err(JournalError::BatchTooLarge {
                len: targets.len(),
                max: MAX_SETTLE_BATCH,
            }
            .into());
        }
        let reply = self.submit(|reply| Command::MarkPersisted { targets, reply })?;
        await_reply(reply).await
    }

    /// Confirm remote publication for one exact admission binding.
    ///
    /// Construct [`RemotePublicationConfirmation`] only after a trusted
    /// chat-service P2 RPC has verified the contiguous remote projection head
    /// for the exact typed stream. The adapter submits the confirmation to the
    /// writer thread; it never treats local admission or persistence as remote
    /// proof and exposes no simulation path. The core confirms only the exact
    /// row's stream position; the verified head must cover it but is never used
    /// as the local watermark.
    pub async fn confirm_remote_publication(
        &self,
        confirmation: RemotePublicationConfirmation,
    ) -> Result<PublicationReport, LocalJournalError> {
        let reply = self.submit(|reply| Command::ConfirmRemotePublication {
            confirmation,
            reply,
        })?;
        await_reply(reply).await
    }

    /// Resolve the exact-key result of an earlier admission.
    pub async fn lookup_admission(
        &self,
        admission_seq: i64,
    ) -> Result<Option<Lookup>, LocalJournalError> {
        let reply = self.submit(|reply| Command::LookupAdmission {
            admission_seq,
            reply,
        })?;
        await_reply(reply).await
    }

    /// Snapshot of the writer's counters.
    pub async fn stats(&self) -> Result<JournalStats, LocalJournalError> {
        let reply = self.submit(|reply| Command::Stats { reply })?;
        await_reply(reply).await
    }

    /// Stop accepting new commands and wake the writer without blocking.
    ///
    /// Queued commands that have not started are dropped, so their callers see
    /// [`LocalJournalError::Unavailable`]. An in-flight command is allowed to
    /// finish. This is idempotent and does not join.
    pub fn request_shutdown(&self) {
        self.inner.shutdown.store(true, Ordering::Release);
        match self.inner.commands.try_send(Command::Shutdown) {
            Ok(()) | Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {}
        }
    }

    /// Request shutdown, own the writer join, and return the close report.
    ///
    /// The join runs on Tokio's blocking pool (one shutdown task, never per
    /// command); SQLite still runs only on the dedicated writer thread. If
    /// another clone already consumed the join, this returns
    /// [`LocalJournalError::Unavailable`].
    pub async fn shutdown(self) -> Result<CloseReport, LocalJournalError> {
        self.request_shutdown();

        let join = lock(&self.inner.join).take();
        let Some(join) = join else {
            return Err(LocalJournalError::Unavailable);
        };

        let joined = timeout(
            COMMAND_TIMEOUT,
            tokio::task::spawn_blocking(move || join.join()),
        )
        .await
        .map_err(|_| LocalJournalError::TimedOut)?
        .map_err(|error| {
            tracing::error!(%error, "local journal join task failed");
            LocalJournalError::Unavailable
        })?;

        if joined.is_err() {
            tracing::error!("local journal writer thread panicked");
            return Err(LocalJournalError::Unavailable);
        }

        match lock(&self.inner.close_report).take() {
            Some(Ok(report)) => Ok(report),
            Some(Err(error)) => Err(error.into()),
            None => Err(LocalJournalError::Unavailable),
        }
    }

    /// Whether shutdown has been requested on this shared handle.
    pub fn is_shutdown_requested(&self) -> bool {
        self.inner.shutdown.load(Ordering::Acquire)
    }

    fn submit<T>(
        &self,
        build: impl FnOnce(Reply<T>) -> Command,
    ) -> Result<oneshot::Receiver<Result<T, JournalError>>, LocalJournalError> {
        if self.inner.shutdown.load(Ordering::Acquire) {
            return Err(LocalJournalError::Unavailable);
        }

        let (reply, receiver) = oneshot::channel();
        match self.inner.commands.try_send(build(reply)) {
            Ok(()) => Ok(receiver),
            Err(TrySendError::Full(_)) => Err(LocalJournalError::Full),
            Err(TrySendError::Disconnected(_)) => Err(LocalJournalError::Unavailable),
        }
    }
}

async fn await_reply<T>(
    reply: oneshot::Receiver<Result<T, JournalError>>,
) -> Result<T, LocalJournalError> {
    match timeout(COMMAND_TIMEOUT, reply).await {
        Ok(Ok(Ok(value))) => Ok(value),
        Ok(Ok(Err(error))) => Err(error.into()),
        Ok(Err(_)) => Err(LocalJournalError::Unavailable),
        Err(_) => Err(LocalJournalError::TimedOut),
    }
}

/// The core's `check_input`, expressed only through its public gates. Keeping
/// the same error values means a pre-submission rejection is indistinguishable
/// from the writer's rejection.
fn validate_request(request: &AdmissionRequest) -> Result<(), JournalError> {
    if !is_valid_id(&request.project_id)
        || !is_valid_id(&request.sender_id)
        || !is_valid_id(&request.destination_id)
    {
        return Err(JournalError::InvalidInput("invalid identifier"));
    }
    if request.kind != KIND_DIRECT && request.kind != KIND_ROOM {
        return Err(JournalError::InvalidInput("invalid kind"));
    }
    if request.kind == KIND_DIRECT && request.sender_id == request.destination_id {
        return Err(JournalError::InvalidInput("self conversation"));
    }
    if request.client_message_id.iter().all(|byte| *byte == 0) {
        return Err(JournalError::InvalidInput("nil client message id"));
    }
    validate_content(&request.content)?;
    Ok(())
}

fn run_worker(journal: &mut Journal, receiver: &Receiver<Command>, shutdown: &AtomicBool) {
    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }

        match receiver.recv() {
            Ok(Command::Shutdown) => break,
            Ok(command) => handle(journal, command),
            Err(_) => break,
        }
    }

    // Dropping a queued command drops its one-shot sender, so its caller
    // observes Unavailable rather than a fabricated result.
    while receiver.try_recv().is_ok() {}
}

fn handle(journal: &mut Journal, command: Command) {
    match command {
        Command::Admit { request, reply } => {
            let _ = reply.send(journal.admit(request));
        }
        Command::PendingPage {
            after_seq,
            limit,
            unsettled,
            reply,
        } => {
            let result = if unsettled {
                journal.pending_unsettled_page(after_seq, limit)
            } else {
                journal.pending_page(after_seq, limit)
            };
            let _ = reply.send(result);
        }
        Command::MarkPersisted { targets, reply } => {
            let _ = reply.send(journal.mark_persisted(&targets));
        }
        Command::ConfirmRemotePublication {
            confirmation,
            reply,
        } => {
            let _ = reply.send(journal.confirm_remote_publication(&confirmation));
        }
        Command::LookupAdmission {
            admission_seq,
            reply,
        } => {
            let _ = reply.send(journal.lookup_admission(admission_seq));
        }
        Command::Stats { reply } => {
            let _ = reply.send(Ok(journal.stats().clone()));
        }
        Command::Shutdown => {}
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
