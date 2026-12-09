//! Bounded gateway redrive for the committed local SQLite admission journal.
//!
//! This module is the persistence half of the local authority: one async loop
//! pages un-published journal rows, proves the exact canonical identity through
//! the verify-only `MirrorClaimIdentity` RPC, performs the existing
//! `WriteDM`/`WriteRoomMessage` business write, and only then reports the exact
//! admission binding through [`LocalJournalHandle::mark_persisted`].
//!
//! # Scope and non-goals
//!
//! * This is a redrive worker. It never routes a message live, never emits a
//!   client frame, and never mints or remaps an id or timestamp.
//! * State 1 rows are mirrored, written and marked persisted. Persisted
//!   (`state == 2`) DIRECT and ROOM rows are then published one exact row at a
//!   time to the matching chat-service P2 projection and locally confirmed
//!   through [`LocalJournalHandle::confirm_remote_publication`].
//! * This worker never synthesizes room history or a sync cursor, and never
//!   calls `simulate_publish_*` or `reclaim`.
//! * A publication proof conflict for one stream is logged and left pending;
//!   it does not halt persistence or other streams. Authority-credential
//!   failures still fence.
//! * The worker does not open the journal. The lead owns module declaration,
//!   startup, task spawning and shutdown wiring.
//! * `LocalJournalHandle::pending_unsettled_page` returns states 1, 2 and 4.
//!   This worker processes state 1 and state 2 DIRECT/ROOM in memory. It does not
//!   shrink the page or recompute the cursor, so the adapter's page advancement
//!   is unchanged.
//!
//! # Bounds and invariants
//!
//! * One loop, one page at a time, with a pass deadline, a per-row deadline,
//!   a per-RPC timeout and a journal-call timeout.
//! * No SQLite transaction is held across an `.await`: every journal operation
//!   is a bounded command to the adapter's writer thread and completes (or is
//!   cancelled) before the next step.
//! * An RPC permit is acquired for one attempt and dropped before backoff.
//! * Retry exhaustion leaves the row in state 1 with its envelope intact. The
//!   next sweep retries the same exact identity; nothing is quarantined or
//!   acknowledged by this worker.
//! * A permanent mirror identity conflict, a rejected authority credential, or
//!   a permanent local binding mismatch fences the authority and stops the
//!   loop with a stable diagnostic. It never falls back to a new id.
//!
//! # Mirror trust boundary
//!
//! `MirrorClaimIdentity` is enabled in chat-service only for one explicitly
//! enrolled authority project and requires the dedicated
//! `x-authority-credential` header. The existing signed [`ChatClient`] still
//! adds the generic service `authorization` header. The dedicated secret is
//! held in [`MirrorAuthorityCredential`], which redacts `Debug`, and is never
//! logged.
//!
//! The mirror response is checked against the supplied canonical identity
//! before any business write: the echoed UUID and millisecond timestamp must
//! equal the durable journal binding, and the echoed UUID's embedded v1 time
//! must equal the timestamp. The worker never restamps.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::{Instant, sleep, timeout};
use tonic::Code;
use tracing::{debug, error, info, warn};
use uuid::{Uuid, Variant, Version};

use crate::grpc_auth::ChatClient;
use crate::local_journal::{
    JournalError, LocalJournalError, LocalJournalHandle, PendingEnvelope, PendingPage,
    RemotePublicationConfirmation, SettleBinding, StreamPublication,
};
use crate::metrics::{LocalPersistenceOperation, LocalPersistenceOutcome, Metrics};

/// Stable diagnostic: chat-service proved a different canonical identity.
///
/// This is a hard integrity conflict. The authority stops; the stored id and
/// the journal row are never overwritten or remapped.
pub const DIAGNOSTIC_MIRROR_CONFLICT: &str =
    "local persistence authority fenced: canonical mirror identity conflict";

/// Stable diagnostic: the dedicated mirror authority credential was rejected.
///
/// The generic service credential is not a substitute for the mirror
/// credential, so this fails closed instead of falling back.
pub const DIAGNOSTIC_MIRROR_AUTH: &str =
    "local persistence authority fenced: mirror authority authorization failed";

/// Stable diagnostic: the journal no longer matches the binding this worker
/// read. The local authority fails closed rather than marking a different row.
pub const DIAGNOSTIC_JOURNAL_BINDING: &str =
    "local persistence authority fenced: journal binding does not match the canonical identity";

/// Stable diagnostic: the journal read itself is corrupt or inconsistent.
pub const DIAGNOSTIC_JOURNAL_CORRUPT: &str =
    "local persistence authority fenced: local journal integrity failure";

/// Stable diagnostic: the durable canonical id/timestamp pair is incoherent.
pub const DIAGNOSTIC_IDENTITY_INVALID: &str =
    "local persistence authority fenced: journal canonical identity is not a coherent v1 timeuuid";

/// Stable diagnostic: the journal row's kind is not DIRECT or ROOM.
pub const DIAGNOSTIC_KIND_INVALID: &str =
    "local persistence authority fenced: journal message kind is neither DIRECT nor ROOM";

/// Stable diagnostic: the dedicated direct-sync authority credential was
/// rejected. This is the same trust boundary as the mirror credential and
/// fails closed.
pub const DIAGNOSTIC_PUBLISH_AUTH: &str =
    "local persistence authority fenced: sync authority authorization failed";

/// Journal state values used by the committed adapter/core contract.
const JOURNAL_STATE_ADMITTED: i64 = 1;
const JOURNAL_STATE_PERSISTED: i64 = 2;

/// Message kind values shared by the journal and the chat_service proto.
const JOURNAL_KIND_DIRECT: u8 = 1;
const JOURNAL_KIND_ROOM: u8 = 2;

/// The core's `MAX_PENDING_PAGE`; the adapter rejects a larger page.
const MAX_PENDING_PAGE: usize = 1_024;

/// Defensive upper bound for the in-flight RPC gate. The loop is sequential
/// today; the gate exists so a future bounded fan-out cannot exceed its budget.
const MAX_IN_FLIGHT_RPC: usize = 64;

/// Matches the journal's and chat-service's accepted identifier shape.
const MAX_AUTHORITY_ID_BYTES: usize = 128;

/// Header carrying the mirror's dedicated authority credential.
const AUTHORITY_CREDENTIAL_HEADER: &str = "x-authority-credential";

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Bounds for one redrive loop.
///
/// `project_id` must be exactly the local authority project that the journal
/// admitted and that chat-service has enrolled for `MirrorClaimIdentity`.
/// Rows from any other project are left unresolved and are never mirrored or
/// written.
#[derive(Clone, Debug)]
pub struct LocalPersistenceConfig {
    /// The configured local authority project.
    pub project_id: String,
    /// The activated local authority's dataset epoch. The same value is sent
    /// to the P2 direct publication RPC and checked by the local journal
    /// confirmation.
    pub dataset_epoch: u64,
    /// Rows requested per journal page. Must be `1..=1024`.
    pub page_limit: usize,
    /// Maximum raw rows scanned in one pass, including skipped state 2/4 rows.
    pub max_rows_per_pass: usize,
    /// Maximum state 1 rows that may enter the mirror/write path in one pass.
    pub max_rpc_rows_per_pass: usize,
    /// Whole-pass wall-clock budget.
    pub pass_deadline: Duration,
    /// Whole-row wall-clock budget (mirror + write + local mark).
    pub row_deadline: Duration,
    /// One mirror or business-write RPC deadline.
    pub rpc_timeout: Duration,
    /// One local journal command deadline.
    pub journal_timeout: Duration,
    /// Attempts per mirror call and per write call.
    pub max_attempts: u8,
    /// Capped exponential backoff base.
    pub backoff_base: Duration,
    /// Capped exponential backoff ceiling.
    pub backoff_cap: Duration,
    /// Sleep between passes that found no work.
    pub idle_interval: Duration,
    /// In-flight RPC gate size.
    pub max_in_flight_rpc: usize,
}

impl Default for LocalPersistenceConfig {
    fn default() -> Self {
        Self {
            project_id: String::new(),
            dataset_epoch: 0,
            page_limit: 64,
            max_rows_per_pass: 256,
            max_rpc_rows_per_pass: 64,
            pass_deadline: Duration::from_secs(10),
            row_deadline: Duration::from_secs(8),
            rpc_timeout: Duration::from_secs(3),
            journal_timeout: Duration::from_secs(2),
            max_attempts: 3,
            backoff_base: Duration::from_millis(100),
            backoff_cap: Duration::from_secs(1),
            idle_interval: Duration::from_secs(1),
            max_in_flight_rpc: 1,
        }
    }
}

impl LocalPersistenceConfig {
    /// Reject settings that cannot produce a bounded, useful pass.
    pub fn validate(&self) -> Result<(), LocalPersistenceConfigError> {
        if !valid_authority_id(&self.project_id) {
            return Err(LocalPersistenceConfigError(
                "local persistence project_id is invalid",
            ));
        }
        if self.dataset_epoch > i64::MAX as u64 {
            return Err(LocalPersistenceConfigError(
                "dataset_epoch must fit the signed P2 wire field",
            ));
        }
        if self.page_limit == 0 || self.page_limit > MAX_PENDING_PAGE {
            return Err(LocalPersistenceConfigError(
                "page_limit must be in 1..=1024",
            ));
        }
        if self.max_rows_per_pass == 0 {
            return Err(LocalPersistenceConfigError(
                "max_rows_per_pass must be positive",
            ));
        }
        if self.max_rpc_rows_per_pass == 0 {
            return Err(LocalPersistenceConfigError(
                "max_rpc_rows_per_pass must be positive",
            ));
        }
        if self.pass_deadline.is_zero() {
            return Err(LocalPersistenceConfigError(
                "pass_deadline must be positive",
            ));
        }
        if self.row_deadline.is_zero() || self.row_deadline > self.pass_deadline {
            return Err(LocalPersistenceConfigError(
                "row_deadline must be positive and no greater than pass_deadline",
            ));
        }
        if self.rpc_timeout.is_zero() || self.rpc_timeout > self.row_deadline {
            return Err(LocalPersistenceConfigError(
                "rpc_timeout must be positive and no greater than row_deadline",
            ));
        }
        if self.journal_timeout.is_zero() || self.journal_timeout > self.pass_deadline {
            return Err(LocalPersistenceConfigError(
                "journal_timeout must be positive and no greater than pass_deadline",
            ));
        }
        if self.max_attempts == 0 {
            return Err(LocalPersistenceConfigError("max_attempts must be positive"));
        }
        if self.idle_interval.is_zero() {
            return Err(LocalPersistenceConfigError(
                "idle_interval must be positive",
            ));
        }
        if self.max_in_flight_rpc == 0 || self.max_in_flight_rpc > MAX_IN_FLIGHT_RPC {
            return Err(LocalPersistenceConfigError(
                "max_in_flight_rpc must be in 1..=64",
            ));
        }
        Ok(())
    }
}

/// Stable configuration error. Never contains a secret.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalPersistenceConfigError(&'static str);

impl LocalPersistenceConfigError {
    pub fn message(&self) -> &'static str {
        self.0
    }
}

impl fmt::Display for LocalPersistenceConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for LocalPersistenceConfigError {}

fn valid_authority_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_AUTHORITY_ID_BYTES
        && value.chars().all(|character| character.is_ascii_graphic())
}

// ---------------------------------------------------------------------------
// Mirror authority credential
// ---------------------------------------------------------------------------

/// The dedicated `x-authority-credential` value.
///
/// `Debug` is redacted and there is no `Display`/`AsRef` accessor, so the
/// secret cannot be printed through normal logging. It is parsed as an ASCII
/// metadata value once, at construction.
#[derive(Clone)]
pub struct MirrorAuthorityCredential {
    value: tonic::metadata::MetadataValue<tonic::metadata::Ascii>,
}

impl MirrorAuthorityCredential {
    /// Build the credential from the dedicated mirror secret.
    ///
    /// An empty or non-ASCII value is rejected here rather than producing a
    /// request that the transport would reject later.
    pub fn new(secret: impl Into<String>) -> Result<Self, LocalPersistenceConfigError> {
        let secret = secret.into();
        if secret.is_empty() {
            return Err(LocalPersistenceConfigError(
                "mirror authority credential is empty",
            ));
        }
        let value: tonic::metadata::MetadataValue<tonic::metadata::Ascii> =
            secret.parse().map_err(|_| {
                LocalPersistenceConfigError(
                    "mirror authority credential is not valid ASCII metadata",
                )
            })?;
        Ok(Self { value })
    }

    /// Attach the dedicated authority credential to an existing signed
    /// request. The generic service `authorization` header is added separately
    /// by the [`ChatClient`] interceptor.
    fn attach<T>(&self, request: &mut tonic::Request<T>) {
        request
            .metadata_mut()
            .insert(AUTHORITY_CREDENTIAL_HEADER, self.value.clone());
    }
}

impl fmt::Debug for MirrorAuthorityCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("MirrorAuthorityCredential(<redacted>)")
    }
}

// ---------------------------------------------------------------------------
// Mirror contract
// ---------------------------------------------------------------------------

/// One supplied-canonical mirror request.
///
/// Every field is the journal's durable binding, except `kind`, which is the
/// proto enum value. `content` is the exact journal envelope as UTF-8.
#[derive(Clone, PartialEq, Eq)]
pub struct MirrorIdentityRequest {
    pub project_id: String,
    pub sender_id: String,
    /// `chat_service.MessageKind` value: 1 DIRECT, 2 ROOM.
    pub kind: i32,
    pub destination_id: String,
    pub client_message_id: String,
    pub content: String,
    /// Canonical v1 UUID supplied by the local authority.
    pub message_id: String,
    /// Canonical milliseconds; must equal the v1 UUID's embedded time.
    pub timestamp: i64,
    /// Exact 32-byte production fingerprint.
    pub payload_fingerprint: [u8; 32],
}

impl fmt::Debug for MirrorIdentityRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MirrorIdentityRequest")
            .field("project_id", &self.project_id)
            .field("sender_id", &self.sender_id)
            .field("kind", &self.kind)
            .field("destination_id", &self.destination_id)
            .field("message_id", &self.message_id)
            .field("timestamp", &self.timestamp)
            .field("content_len", &self.content.len())
            .finish_non_exhaustive()
    }
}

/// The mirror's proof that the stored claim equals the supplied identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MirrorIdentityResponse {
    pub message_id: Uuid,
    pub timestamp: i64,
    pub created: bool,
}

/// Mirror failure classification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirrorIdentityError {
    /// The stored identity differs from the supplied id/timestamp/fingerprint.
    /// This is a hard mismatch: fence, never retry with another id.
    Conflict,
    /// `PermissionDenied`/`Unauthenticated`. Fail closed; the generic service
    /// credential cannot substitute for the dedicated mirror credential.
    Authorization,
    /// A deterministic rejection that does not prove an identity conflict.
    /// The row stays unresolved.
    Permanent(String),
    /// Transport/coordinator failure. Retry the exact same scope.
    Retryable(String),
}

impl MirrorIdentityError {
    fn retryable(&self) -> bool {
        matches!(self, Self::Retryable(_))
    }
}

impl fmt::Display for MirrorIdentityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict => formatter.write_str("canonical mirror identity conflict"),
            Self::Authorization => formatter.write_str("mirror authority authorization failed"),
            Self::Permanent(message) | Self::Retryable(message) => {
                formatter.write_str(message.as_str())
            }
        }
    }
}

impl std::error::Error for MirrorIdentityError {}

/// Concrete client for the verify-only `MirrorClaimIdentity` RPC.
///
/// The supplied [`ChatClient`] is already signed with the generic service
/// bearer secret by its interceptor. This client adds only the dedicated
/// authority credential header.
#[derive(Clone)]
pub struct ChatServiceMirror {
    client: ChatClient,
    credential: MirrorAuthorityCredential,
}

impl ChatServiceMirror {
    pub fn new(client: ChatClient, credential: MirrorAuthorityCredential) -> Self {
        Self { client, credential }
    }

    /// Create or verify the supplied canonical identity.
    ///
    /// A successful response is checked against the request before it is
    /// returned. The worker uses that proof as the gate for the business
    /// write, so a restamped or otherwise different echo never reaches
    /// `WriteDM`/`WriteRoomMessage`.
    pub async fn mirror_identity(
        &self,
        request: &MirrorIdentityRequest,
        rpc_timeout: Duration,
    ) -> Result<MirrorIdentityResponse, MirrorIdentityError> {
        let expected = Uuid::parse_str(&request.message_id).map_err(|_| {
            MirrorIdentityError::Permanent("mirror request message_id is not a UUID".to_string())
        })?;

        let mut client = self.client.clone();
        let mut tonic_request = tonic::Request::new(crate::MirrorClaimIdentityRequest {
            project_id: request.project_id.clone(),
            sender_id: request.sender_id.clone(),
            kind: request.kind,
            destination_id: request.destination_id.clone(),
            client_message_id: request.client_message_id.clone(),
            content: request.content.clone(),
            message_id: request.message_id.clone(),
            timestamp: request.timestamp,
            payload_fingerprint: request.payload_fingerprint.to_vec(),
        });
        self.credential.attach(&mut tonic_request);
        tonic_request.set_timeout(rpc_timeout);

        let response = match timeout(rpc_timeout, client.mirror_claim_identity(tonic_request)).await
        {
            Ok(Ok(response)) => response.into_inner(),
            Ok(Err(status)) => return Err(map_mirror_status(status)),
            Err(_) => {
                return Err(MirrorIdentityError::Retryable(
                    "mirror claim identity timed out".to_string(),
                ));
            }
        };

        // Successful echo must be the exact supplied identity. The server
        // never renames or restamps, so any difference is a hard conflict.
        let echoed =
            Uuid::parse_str(&response.message_id).map_err(|_| MirrorIdentityError::Conflict)?;
        if echoed != expected || response.timestamp != request.timestamp {
            return Err(MirrorIdentityError::Conflict);
        }
        let Some(embedded_ms) = canonical_millis(echoed) else {
            return Err(MirrorIdentityError::Conflict);
        };
        if embedded_ms != response.timestamp {
            return Err(MirrorIdentityError::Conflict);
        }

        Ok(MirrorIdentityResponse {
            message_id: echoed,
            timestamp: response.timestamp,
            created: response.created,
        })
    }
}

fn map_mirror_status(status: tonic::Status) -> MirrorIdentityError {
    match status.code() {
        // A stored claim that differs from the supplied id, timestamp or
        // fingerprint is the permanent mismatch the mirror exists to detect.
        // `AlreadyExists` is not emitted by the current server contract, but
        // treating it as a conflict is safer than retrying an identity that
        // already belongs to another payload.
        Code::FailedPrecondition | Code::AlreadyExists => MirrorIdentityError::Conflict,
        Code::PermissionDenied | Code::Unauthenticated => MirrorIdentityError::Authorization,
        code if status_is_retryable(code) => MirrorIdentityError::Retryable(format!(
            "mirror claim identity failed ({}): {}",
            status.code(),
            status.message()
        )),
        _ => MirrorIdentityError::Permanent(format!(
            "mirror claim identity failed ({}): {}",
            status.code(),
            status.message()
        )),
    }
}

/// Recover the milliseconds embedded in a v1 RFC 4122 UUID. `None` for any
/// other version/variant, including the nil UUID.
fn canonical_millis(id: Uuid) -> Option<i64> {
    if id.get_version() != Some(Version::Mac) || id.get_variant() != Variant::RFC4122 {
        return None;
    }
    let (seconds, nanos) = id.get_timestamp()?.to_unix();
    let seconds = i64::try_from(seconds).ok()?;
    seconds
        .checked_mul(1_000)?
        .checked_add(i64::from(nanos / 1_000_000))
}

// ---------------------------------------------------------------------------
// Fatal outcomes and fence
// ---------------------------------------------------------------------------

/// A terminal worker outcome. The lead decides how to surface it; an
/// `AuthorityFenced` result must not be restarted without operator review.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalPersistenceFatal {
    /// A permanent identity/authority proof failed. The local authority stops.
    AuthorityFenced { diagnostic: &'static str },
    /// The journal writer is gone or shutting down unexpectedly.
    JournalUnavailable { message: String },
    /// The journal rejected a request this worker should have produced.
    JournalRejected { message: String },
}

impl fmt::Display for LocalPersistenceFatal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AuthorityFenced { diagnostic } => formatter.write_str(*diagnostic),
            Self::JournalUnavailable { message } | Self::JournalRejected { message } => {
                formatter.write_str(message.as_str())
            }
        }
    }
}

impl std::error::Error for LocalPersistenceFatal {}

/// One-way, first-writer-wins fence with a stable diagnostic.
struct AuthorityFence {
    fenced: AtomicBool,
    diagnostic: OnceLock<&'static str>,
}

impl Default for AuthorityFence {
    fn default() -> Self {
        Self {
            fenced: AtomicBool::new(false),
            diagnostic: OnceLock::new(),
        }
    }
}

impl AuthorityFence {
    fn fence(&self, diagnostic: &'static str) -> &'static str {
        // A single loop means contention is not expected, but keeping the
        // first diagnostic makes the terminal reason stable even if a clone is
        // inspected concurrently.
        let _ = self.diagnostic.set(diagnostic);
        self.fenced.store(true, Ordering::Release);
        self.diagnostic.get().copied().unwrap_or(diagnostic)
    }

    fn is_fenced(&self) -> bool {
        self.fenced.load(Ordering::Acquire)
    }

    fn diagnostic(&self) -> Option<&'static str> {
        self.diagnostic.get().copied()
    }
}

// ---------------------------------------------------------------------------
// Observability
// ---------------------------------------------------------------------------

#[derive(Default)]
struct WorkerCounters {
    passes: AtomicU64,
    pages: AtomicU64,
    rows_scanned: AtomicU64,
    rows_skipped_not_admitted: AtomicU64,
    rows_skipped_room_publication: AtomicU64,
    rows_foreign_project: AtomicU64,
    rows_invalid: AtomicU64,
    rows_missing_envelope: AtomicU64,
    rows_persisted: AtomicU64,
    rows_published: AtomicU64,
    rows_unresolved: AtomicU64,
    rows_publication_retained: AtomicU64,
    mirror_attempts: AtomicU64,
    write_attempts: AtomicU64,
    mark_attempts: AtomicU64,
    publish_attempts: AtomicU64,
    publication_confirm_attempts: AtomicU64,
    publication_head_below_target: AtomicU64,
    journal_page_failures: AtomicU64,
}

impl WorkerCounters {
    fn snapshot(&self) -> LocalPersistenceStats {
        LocalPersistenceStats {
            passes: self.passes.load(Ordering::Relaxed),
            pages: self.pages.load(Ordering::Relaxed),
            rows_scanned: self.rows_scanned.load(Ordering::Relaxed),
            rows_skipped_not_admitted: self.rows_skipped_not_admitted.load(Ordering::Relaxed),
            rows_skipped_room_publication: self
                .rows_skipped_room_publication
                .load(Ordering::Relaxed),
            rows_foreign_project: self.rows_foreign_project.load(Ordering::Relaxed),
            rows_invalid: self.rows_invalid.load(Ordering::Relaxed),
            rows_missing_envelope: self.rows_missing_envelope.load(Ordering::Relaxed),
            rows_persisted: self.rows_persisted.load(Ordering::Relaxed),
            rows_published: self.rows_published.load(Ordering::Relaxed),
            rows_unresolved: self.rows_unresolved.load(Ordering::Relaxed),
            rows_publication_retained: self.rows_publication_retained.load(Ordering::Relaxed),
            mirror_attempts: self.mirror_attempts.load(Ordering::Relaxed),
            write_attempts: self.write_attempts.load(Ordering::Relaxed),
            mark_attempts: self.mark_attempts.load(Ordering::Relaxed),
            publish_attempts: self.publish_attempts.load(Ordering::Relaxed),
            publication_confirm_attempts: self
                .publication_confirm_attempts
                .load(Ordering::Relaxed),
            publication_head_below_target: self
                .publication_head_below_target
                .load(Ordering::Relaxed),
            journal_page_failures: self.journal_page_failures.load(Ordering::Relaxed),
        }
    }

    /// Increments one row counter and its Prometheus series in the same place.
    /// The exported metric is therefore the live counter, not a copied
    /// snapshot, and each event is counted exactly once.
    fn record_row(&self, outcome: LocalPersistenceOutcome) {
        let counter = match outcome {
            LocalPersistenceOutcome::Scanned => &self.rows_scanned,
            LocalPersistenceOutcome::Persisted => &self.rows_persisted,
            LocalPersistenceOutcome::Published => &self.rows_published,
            LocalPersistenceOutcome::Unresolved => &self.rows_unresolved,
            LocalPersistenceOutcome::PublicationRetained => &self.rows_publication_retained,
            LocalPersistenceOutcome::SkippedNotAdmitted => &self.rows_skipped_not_admitted,
            LocalPersistenceOutcome::SkippedRoomPublication => &self.rows_skipped_room_publication,
            LocalPersistenceOutcome::ForeignProject => &self.rows_foreign_project,
            LocalPersistenceOutcome::Invalid => &self.rows_invalid,
            LocalPersistenceOutcome::MissingEnvelope => &self.rows_missing_envelope,
        };
        counter.fetch_add(1, Ordering::Relaxed);
        Metrics::local_persistence_row(outcome);
    }

    fn record_rpc(&self, operation: LocalPersistenceOperation) {
        let counter = match operation {
            LocalPersistenceOperation::Mirror => &self.mirror_attempts,
            LocalPersistenceOperation::Write => &self.write_attempts,
            LocalPersistenceOperation::Mark => &self.mark_attempts,
            LocalPersistenceOperation::Publish | LocalPersistenceOperation::PublishRoom => {
                &self.publish_attempts
            }
            LocalPersistenceOperation::PublicationConfirm => &self.publication_confirm_attempts,
        };
        counter.fetch_add(1, Ordering::Relaxed);
        Metrics::local_persistence_rpc_attempt(operation);
    }

    fn record_pass(&self) {
        self.passes.fetch_add(1, Ordering::Relaxed);
        Metrics::local_persistence_pass();
    }

    fn record_page(&self) {
        self.pages.fetch_add(1, Ordering::Relaxed);
        Metrics::local_persistence_page();
    }

    fn record_page_failure(&self) {
        self.journal_page_failures
            .fetch_add(1, Ordering::Relaxed);
        Metrics::local_persistence_journal_page_failure();
    }

    fn record_head_below_target(&self) {
        self.publication_head_below_target
            .fetch_add(1, Ordering::Relaxed);
        Metrics::local_persistence_publication_head_below_target();
    }
}

/// Process-local snapshot. The lead can map these to the Prometheus registry
/// later; this module does not edit shared metrics code.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocalPersistenceStats {
    pub passes: u64,
    pub pages: u64,
    pub rows_scanned: u64,
    pub rows_skipped_not_admitted: u64,
    /// Historical counter kept for snapshot compatibility. Persisted ROOM rows
    /// are now published by this worker, so new runs leave this at zero.
    pub rows_skipped_room_publication: u64,
    pub rows_foreign_project: u64,
    pub rows_invalid: u64,
    pub rows_missing_envelope: u64,
    pub rows_persisted: u64,
    /// Persisted DIRECT and ROOM rows confirmed through the P2 publication path.
    pub rows_published: u64,
    pub rows_unresolved: u64,
    /// DIRECT and ROOM publication rows left in state 2 after a retry/proof failure.
    pub rows_publication_retained: u64,
    pub mirror_attempts: u64,
    pub write_attempts: u64,
    pub mark_attempts: u64,
    pub publish_attempts: u64,
    pub publication_confirm_attempts: u64,
    pub publication_head_below_target: u64,
    pub journal_page_failures: u64,
}

// ---------------------------------------------------------------------------
// Worker
// ---------------------------------------------------------------------------

/// One bounded redrive loop over the committed local journal.
///
/// Construction validates the bounds but does not spawn anything. The lead
/// spawns [`Self::run`] and supplies a shutdown watch that becomes `true` when
/// the process stops owing redrive work.
#[derive(Clone)]
pub struct LocalPersistenceWorker {
    inner: Arc<WorkerInner>,
}

impl LocalPersistenceWorker {
    pub fn new(
        config: LocalPersistenceConfig,
        journal: LocalJournalHandle,
        chat: ChatClient,
        mirror_credential: MirrorAuthorityCredential,
    ) -> Result<Self, LocalPersistenceConfigError> {
        config.validate()?;
        if journal.is_shutdown_requested() {
            return Err(LocalPersistenceConfigError(
                "local journal is already shutting down",
            ));
        }

        let rpc_gate = Arc::new(Semaphore::new(config.max_in_flight_rpc));
        let publish_credential = mirror_credential.clone();
        let mirror = ChatServiceMirror::new(chat.clone(), mirror_credential);
        Ok(Self {
            inner: Arc::new(WorkerInner {
                config,
                journal,
                chat,
                mirror,
                publish_credential,
                rpc_gate,
                fence: AuthorityFence::default(),
                counters: WorkerCounters::default(),
                cursor: AtomicI64::new(0),
            }),
        })
    }

    /// Run until shutdown or a terminal authority failure.
    ///
    /// Dropping this future (for example on shutdown) cancels the current RPC
    /// or backoff. A `mark_persisted` command may still commit on the writer
    /// thread; that transition is idempotent and the next sweep skips state 2.
    ///
    /// `run` consumes its handle. Clone the worker before spawning if the lead
    /// also needs [`Self::fence_diagnostic`] or [`Self::stats`].
    pub async fn run(self, shutdown: watch::Receiver<bool>) -> Result<(), LocalPersistenceFatal> {
        let inner = Arc::clone(&self.inner);
        inner.run(shutdown).await
    }

    /// The stable fence diagnostic, if the authority has stopped.
    pub fn fence_diagnostic(&self) -> Option<&'static str> {
        self.inner.fence.diagnostic()
    }

    pub fn stats(&self) -> LocalPersistenceStats {
        self.inner.counters.snapshot()
    }

    pub fn project_id(&self) -> &str {
        &self.inner.config.project_id
    }
}

struct WorkerInner {
    config: LocalPersistenceConfig,
    journal: LocalJournalHandle,
    /// Signed client for the existing business write RPCs and P2 publication.
    chat: ChatClient,
    mirror: ChatServiceMirror,
    /// Dedicated authority credential for the private direct-sync RPC.
    publish_credential: MirrorAuthorityCredential,
    rpc_gate: Arc<Semaphore>,
    fence: AuthorityFence,
    counters: WorkerCounters,
    /// Keyset cursor carried across passes. `0` starts a new sweep.
    cursor: AtomicI64,
}

enum PassOutcome {
    Worked,
    Idle,
    Shutdown,
}

enum PageError {
    Retryable(String),
    Shutdown,
    Fatal(LocalPersistenceFatal),
}

enum MirrorCallResult {
    Succeeded,
    Conflict,
    Authorization,
    Unresolved { retryable: bool, reason: String },
}

enum WriteCallResult {
    Succeeded,
    Unresolved { retryable: bool, reason: String },
}

enum MarkCallResult {
    Persisted,
    Unresolved { retryable: bool, reason: String },
    Fenced { diagnostic: &'static str },
    Fatal(LocalPersistenceFatal),
    Shutdown,
}

enum RowOutcome {
    Persisted,
    Published,
    Unresolved { retryable: bool, reason: String },
    /// A DIRECT or ROOM publication row remained state 2. This is isolated to
    /// the stream/row; persistence and other streams continue.
    PublicationRetained { retryable: bool, reason: String },
    Fenced { diagnostic: &'static str },
    Fatal(LocalPersistenceFatal),
    Shutdown,
}

impl WorkerInner {
    async fn run(&self, mut shutdown: watch::Receiver<bool>) -> Result<(), LocalPersistenceFatal> {
        info!(
            project_id = %self.config.project_id,
            "local persistence redrive loop started"
        );

        loop {
            if *shutdown.borrow() {
                return Ok(());
            }
            if let Some(diagnostic) = self.fence.diagnostic() {
                return Err(LocalPersistenceFatal::AuthorityFenced { diagnostic });
            }

            let outcome = tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown) => return Ok(()),
                outcome = self.run_pass() => outcome,
            };

            match outcome {
                Ok(PassOutcome::Worked) => tokio::task::yield_now().await,
                Ok(PassOutcome::Idle) => {
                    tokio::select! {
                        biased;
                        _ = wait_for_shutdown(&mut shutdown) => return Ok(()),
                        _ = sleep(self.config.idle_interval) => {}
                    }
                }
                Ok(PassOutcome::Shutdown) => return Ok(()),
                Err(fatal) => {
                    if *shutdown.borrow() {
                        return Ok(());
                    }
                    error!(error = %fatal, "local persistence worker stopped");
                    return Err(fatal);
                }
            }
        }
    }

    /// One bounded pass. The cursor and all scan/attempt budgets advance only
    /// for rows/pages this pass actually consumed.
    async fn run_pass(&self) -> Result<PassOutcome, LocalPersistenceFatal> {
        self.counters.record_pass();
        if let Some(diagnostic) = self.fence.diagnostic() {
            return Err(LocalPersistenceFatal::AuthorityFenced { diagnostic });
        }

        let pass_deadline = Instant::now() + self.config.pass_deadline;
        let mut cursor = self.cursor.load(Ordering::Relaxed);
        let mut scanned = 0usize;
        let mut attempted = 0usize;
        let mut persisted_any = false;
        let mut published_any = false;
        let mut page_failed = false;

        'pass: loop {
            if self.fence.is_fenced() {
                let diagnostic = self
                    .fence
                    .diagnostic()
                    .unwrap_or(DIAGNOSTIC_MIRROR_CONFLICT);
                return Err(LocalPersistenceFatal::AuthorityFenced { diagnostic });
            }
            if scanned >= self.config.max_rows_per_pass
                || attempted >= self.config.max_rpc_rows_per_pass
            {
                break;
            }

            let now = Instant::now();
            if now >= pass_deadline {
                break;
            }
            let remaining = pass_deadline.saturating_duration_since(now);
            let page_limit = self
                .config
                .page_limit
                .min(self.config.max_rows_per_pass - scanned);

            let page = match self.fetch_page(cursor, page_limit, remaining).await {
                Ok(page) => page,
                Err(PageError::Retryable(reason)) => {
                    self.counters.record_page_failure();
                    warn!(error = %reason, "local journal page failed; idling before retry");
                    page_failed = true;
                    break 'pass;
                }
                Err(PageError::Shutdown) => return Ok(PassOutcome::Shutdown),
                Err(PageError::Fatal(fatal)) => return Err(fatal),
            };
            self.counters.record_page();

            let next_after_seq = page.next_after_seq;
            if page.rows.is_empty() {
                cursor = 0;
                self.cursor.store(cursor, Ordering::Relaxed);
                break 'pass;
            }

            let mut last_scanned = None;
            let mut page_exhausted = true;
            for row in page.rows {
                if scanned >= self.config.max_rows_per_pass
                    || attempted >= self.config.max_rpc_rows_per_pass
                    || Instant::now() >= pass_deadline
                {
                    page_exhausted = false;
                    break;
                }

                scanned += 1;
                self.counters
                    .record_row(LocalPersistenceOutcome::Scanned);
                last_scanned = Some(row.admission_seq);

                // State 1 needs external persistence. Persisted DIRECT and
                // ROOM rows are the P2 publication work. Quarantined rows are
                // never completed.
                let redrive = row.state == JOURNAL_STATE_ADMITTED;
                let publish = row.state == JOURNAL_STATE_PERSISTED
                    && (row.kind == JOURNAL_KIND_DIRECT || row.kind == JOURNAL_KIND_ROOM);
                if !redrive && !publish {
                    self.counters
                        .record_row(LocalPersistenceOutcome::SkippedNotAdmitted);
                    continue;
                }

                // A foreign-project row is a configuration/scope failure, not
                // an RPC row. Counting it here would let another project's
                // backlog consume this pass's persistence/publication budget.
                if row.project_id != self.config.project_id {
                    self.counters
                        .record_row(LocalPersistenceOutcome::ForeignProject);
                    debug!(
                        admission_seq = row.admission_seq,
                        kind = row.kind,
                        "pending row is outside the configured local authority project; left unresolved"
                    );
                    continue;
                }

                attempted += 1;
                let row_deadline =
                    std::cmp::min(Instant::now() + self.config.row_deadline, pass_deadline);
                let outcome = if redrive {
                    self.redrive_row(&row, row_deadline).await
                } else if row.kind == JOURNAL_KIND_ROOM {
                    self.publish_room_row(&row, row_deadline).await
                } else {
                    self.publish_row(&row, row_deadline).await
                };

                match outcome {
                    RowOutcome::Persisted => {
                        persisted_any = true;
                        self.counters
                            .record_row(LocalPersistenceOutcome::Persisted);
                        debug!(
                            admission_seq = row.admission_seq,
                            kind = row.kind,
                            "pending message marked persisted"
                        );
                    }
                    RowOutcome::Published => {
                        published_any = true;
                        self.counters
                            .record_row(LocalPersistenceOutcome::Published);
                        debug!(
                            admission_seq = row.admission_seq,
                            stream_seq = row.stream_seq,
                            kind = row.kind,
                            "direct message confirmed published"
                        );
                    }
                    RowOutcome::Unresolved { retryable, reason } => {
                        self.counters
                            .record_row(LocalPersistenceOutcome::Unresolved);
                        warn!(
                            admission_seq = row.admission_seq,
                            kind = row.kind,
                            retryable = retryable,
                            reason = %reason,
                            "pending message left unresolved"
                        );
                    }
                    RowOutcome::PublicationRetained { retryable, reason } => {
                        self.counters
                            .record_row(LocalPersistenceOutcome::PublicationRetained);
                        warn!(
                            admission_seq = row.admission_seq,
                            stream_seq = row.stream_seq,
                            kind = row.kind,
                            retryable = retryable,
                            reason = %reason,
                            "direct publication retained pending; local state 2 unchanged"
                        );
                    }
                    RowOutcome::Fenced { diagnostic } => {
                        let diagnostic = self.fence.fence(diagnostic);
                        error!(
                            diagnostic = diagnostic,
                            admission_seq = row.admission_seq,
                            kind = row.kind,
                            "local persistence authority fenced"
                        );
                        return Err(LocalPersistenceFatal::AuthorityFenced { diagnostic });
                    }
                    RowOutcome::Fatal(fatal) => return Err(fatal),
                    RowOutcome::Shutdown => return Ok(PassOutcome::Shutdown),
                }
            }

            if page_exhausted {
                match next_after_seq {
                    Some(next) if next > cursor => cursor = next,
                    Some(_) => {
                        // Defensive: the core guarantees a full page advances
                        // the cursor. Never spin on a contract violation.
                        warn!("local journal page cursor did not advance; resetting the sweep");
                        cursor = 0;
                        self.cursor.store(cursor, Ordering::Relaxed);
                        break 'pass;
                    }
                    None => {
                        // A short page proves the unsettled scan is complete.
                        cursor = 0;
                        self.cursor.store(cursor, Ordering::Relaxed);
                        break 'pass;
                    }
                }
            } else {
                // The page was not fully consumed. Resume after the last row
                // actually scanned; the rest is fetched next pass.
                if let Some(seq) = last_scanned {
                    cursor = seq;
                }
                self.cursor.store(cursor, Ordering::Relaxed);
                break 'pass;
            }

            self.cursor.store(cursor, Ordering::Relaxed);
        }

        self.cursor.store(cursor, Ordering::Relaxed);

        // Continue immediately only when this pass persisted or published a
        // row. Rows that exhausted retries or hit a proof conflict are behind
        // the cursor and are retried on the next sweep, so a pass made only of
        // retained/unresolved rows idles instead of hammering the RPCs. A page
        // failure also idles.
        if (persisted_any || published_any) && !page_failed {
            Ok(PassOutcome::Worked)
        } else {
            Ok(PassOutcome::Idle)
        }
    }

    /// Read one page. A page failure never advances the cursor: the same page
    /// is retried after the idle interval.
    async fn fetch_page(
        &self,
        after_seq: i64,
        limit: usize,
        remaining: Duration,
    ) -> Result<PendingPage, PageError> {
        let wait = self.config.journal_timeout.min(remaining);
        if wait.is_zero() {
            return Err(PageError::Retryable(
                "pass deadline elapsed before the journal page".to_string(),
            ));
        }

        match timeout(wait, self.journal.pending_unsettled_page(after_seq, limit)).await {
            Ok(Ok(page)) => Ok(page),
            Ok(Err(error)) => {
                if self.journal.is_shutdown_requested() {
                    return Err(PageError::Shutdown);
                }
                if journal_error_fences(&error) {
                    let diagnostic = self.fence.fence(DIAGNOSTIC_JOURNAL_CORRUPT);
                    return Err(PageError::Fatal(LocalPersistenceFatal::AuthorityFenced {
                        diagnostic,
                    }));
                }
                if error.is_retryable() {
                    return Err(PageError::Retryable(error.to_string()));
                }
                match error {
                    LocalJournalError::Unavailable => Err(PageError::Fatal(
                        LocalPersistenceFatal::JournalUnavailable {
                            message: "local journal writer is unavailable".to_string(),
                        },
                    )),
                    other => Err(PageError::Fatal(LocalPersistenceFatal::JournalRejected {
                        message: other.to_string(),
                    })),
                }
            }
            Err(_) => Err(PageError::Retryable(
                "local journal page timed out".to_string(),
            )),
        }
    }

    /// Mirror, write, then mark exactly this row's binding.
    async fn redrive_row(&self, row: &PendingEnvelope, deadline: Instant) -> RowOutcome {
        // A row from another project must never reach the enrolled mirror
        // scope. `run_pass` already filters these and counts them; this is a
        // defensive check for a future caller. Leave the row in place.
        if row.project_id != self.config.project_id {
            return RowOutcome::Unresolved {
                retryable: false,
                reason: "pending row is outside the configured local authority project".to_string(),
            };
        }

        // The journal admits only DIRECT and ROOM. Anything else is local
        // corruption, not a row to guess about.
        if row.kind != JOURNAL_KIND_DIRECT && row.kind != JOURNAL_KIND_ROOM {
            return RowOutcome::Fenced {
                diagnostic: DIAGNOSTIC_KIND_INVALID,
            };
        }

        let Some(envelope) = row.envelope.as_ref() else {
            self.counters
                .record_row(LocalPersistenceOutcome::MissingEnvelope);
            // State 1 without an envelope is local corruption; the journal's
            // open check normally rejects this before the worker starts.
            return RowOutcome::Fenced {
                diagnostic: DIAGNOSTIC_JOURNAL_CORRUPT,
            };
        };
        let content = match std::str::from_utf8(envelope) {
            Ok(content) => content.to_string(),
            Err(_) => {
                self.counters
                    .record_row(LocalPersistenceOutcome::Invalid);
                // Admission validates UTF-8. A failure here is local
                // corruption, not a retryable business outcome.
                return RowOutcome::Fenced {
                    diagnostic: DIAGNOSTIC_JOURNAL_CORRUPT,
                };
            }
        };

        let server_id = match validate_canonical_identity(row) {
            Ok(server_id) => server_id,
            Err(diagnostic) => return RowOutcome::Fenced { diagnostic },
        };
        let client_id = Uuid::from_bytes(row.client_message_id);
        if client_id.is_nil() {
            return RowOutcome::Fenced {
                diagnostic: DIAGNOSTIC_IDENTITY_INVALID,
            };
        }

        let kind = if row.kind == JOURNAL_KIND_DIRECT {
            crate::MessageKind::Direct as i32
        } else {
            crate::MessageKind::Room as i32
        };

        let mirror_request = MirrorIdentityRequest {
            project_id: row.project_id.clone(),
            sender_id: row.sender_id.clone(),
            kind,
            destination_id: row.destination_id.clone(),
            client_message_id: client_id.to_string(),
            content: content.clone(),
            message_id: server_id.to_string(),
            timestamp: row.canonical_timestamp_ms,
            payload_fingerprint: row.payload_fingerprint,
        };

        match self.mirror_with_retry(&mirror_request, deadline).await {
            MirrorCallResult::Succeeded => {}
            MirrorCallResult::Conflict => {
                return RowOutcome::Fenced {
                    diagnostic: DIAGNOSTIC_MIRROR_CONFLICT,
                };
            }
            MirrorCallResult::Authorization => {
                return RowOutcome::Fenced {
                    diagnostic: DIAGNOSTIC_MIRROR_AUTH,
                };
            }
            MirrorCallResult::Unresolved { retryable, reason } => {
                return RowOutcome::Unresolved { retryable, reason };
            }
        }

        let write_request = WriteRequest::build(row, content);
        match self.write_with_retry(&write_request, deadline).await {
            WriteCallResult::Succeeded => {}
            WriteCallResult::Unresolved { retryable, reason } => {
                return RowOutcome::Unresolved { retryable, reason };
            }
        }

        let binding: SettleBinding = (
            row.admission_seq,
            row.server_message_id,
            row.payload_fingerprint,
        );
        match self.mark_with_retry(binding, deadline).await {
            MarkCallResult::Persisted => RowOutcome::Persisted,
            MarkCallResult::Unresolved { retryable, reason } => {
                RowOutcome::Unresolved { retryable, reason }
            }
            MarkCallResult::Fenced { diagnostic } => RowOutcome::Fenced { diagnostic },
            MarkCallResult::Fatal(fatal) => RowOutcome::Fatal(fatal),
            MarkCallResult::Shutdown => RowOutcome::Shutdown,
        }
    }

    /// Publish one persisted DIRECT row and confirm the exact local binding.
    ///
    /// One row per RPC keeps the remote proof and the local confirmation
    /// aligned. The same request object is reused for every retry, so the
    /// canonical id and stream position cannot move.
    async fn publish_row(&self, row: &PendingEnvelope, deadline: Instant) -> RowOutcome {
        if row.kind != JOURNAL_KIND_DIRECT || row.state != JOURNAL_STATE_PERSISTED {
            return RowOutcome::PublicationRetained {
                retryable: false,
                reason: "row is not a persisted direct message".to_string(),
            };
        }
        if row.project_id != self.config.project_id {
            return RowOutcome::PublicationRetained {
                retryable: false,
                reason: "pending row is outside the configured local authority project".to_string(),
            };
        }

        let message_id = match validate_canonical_identity(row) {
            Ok(message_id) => message_id,
            Err(diagnostic) => return RowOutcome::Fenced { diagnostic },
        };
        let dataset_epoch = match i64::try_from(self.config.dataset_epoch) {
            Ok(epoch) => epoch,
            Err(_) => {
                return RowOutcome::Fatal(LocalPersistenceFatal::JournalRejected {
                    message: "local authority dataset epoch exceeds i64".to_string(),
                });
            }
        };
        let request = crate::PublishDirectSyncRequest {
            project_id: row.project_id.clone(),
            dataset_epoch,
            batch: vec![crate::DirectSyncBatchEntry {
                stream_seq: row.stream_seq,
                sender_id: row.sender_id.clone(),
                recipient_id: row.destination_id.clone(),
                message_id: message_id.to_string(),
            }],
        };

        let mut attempts = 0u8;
        loop {
            if Instant::now() >= deadline {
                return RowOutcome::PublicationRetained {
                    retryable: true,
                    reason: "row deadline elapsed before direct publication".to_string(),
                };
            }
            let permit = match self.acquire_rpc(deadline).await {
                Ok(permit) => permit,
                Err(reason) => {
                    return RowOutcome::PublicationRetained {
                        retryable: true,
                        reason,
                    };
                }
            };

            attempts = attempts.saturating_add(1);
            self.counters
                .record_rpc(LocalPersistenceOperation::Publish);
            let remaining = deadline.saturating_duration_since(Instant::now());
            let rpc_timeout = self.config.rpc_timeout.min(remaining);
            let outcome = if rpc_timeout.is_zero() {
                Err(PublishSyncError::Retryable(
                    "row deadline elapsed".to_string(),
                ))
            } else {
                self.publish_direct_sync(&request, rpc_timeout).await
            };
            drop(permit);

            match outcome {
                Ok(response) => {
                    let remote_head = response.published_through_seq;
                    if remote_head < row.stream_seq {
                        self.counters.record_head_below_target();
                        return RowOutcome::PublicationRetained {
                            retryable: true,
                            reason: format!(
                                "remote published head {remote_head} is below target stream_seq {}",
                                row.stream_seq
                            ),
                        };
                    }
                    let confirmation = RemotePublicationConfirmation {
                        binding: (
                            row.admission_seq,
                            row.server_message_id,
                            row.payload_fingerprint,
                        ),
                        dataset_epoch: self.config.dataset_epoch,
                        remote_stream: StreamPublication {
                            project_id: row.project_id.clone(),
                            kind: JOURNAL_KIND_DIRECT,
                            party_a: row.party_a.clone(),
                            party_b: row.party_b.clone(),
                            through_stream_seq: remote_head,
                        },
                    };
                    return self
                        .confirm_publication_with_retry(confirmation, deadline)
                        .await;
                }
                Err(PublishSyncError::Authorization) => {
                    return RowOutcome::Fenced {
                        diagnostic: DIAGNOSTIC_PUBLISH_AUTH,
                    };
                }
                Err(error) => {
                    let retryable = error.retryable();
                    if !retryable || attempts >= self.config.max_attempts {
                        return RowOutcome::PublicationRetained {
                            retryable,
                            reason: error.to_string(),
                        };
                    }
                    let delay =
                        backoff_delay(attempts, self.config.backoff_base, self.config.backoff_cap);
                    if Instant::now() + delay >= deadline {
                        return RowOutcome::PublicationRetained {
                            retryable,
                            reason: error.to_string(),
                        };
                    }
                    warn!(
                        attempt = attempts,
                        stream_seq = row.stream_seq,
                        delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                        error = %error,
                        "direct publication attempt failed; retrying the exact same row"
                    );
                    sleep(delay).await;
                }
            }
        }
    }

    /// Publish one persisted ROOM row and confirm the exact local binding.
    ///
    /// The typed room stream comes only from the journal row: the core stores
    /// `party_a = destination_id` (the room id) and an empty `party_b` for
    /// ROOM. A row that does not match that shape is local corruption, so the
    /// worker fences instead of guessing a room id.
    async fn publish_room_row(&self, row: &PendingEnvelope, deadline: Instant) -> RowOutcome {
        if row.kind != JOURNAL_KIND_ROOM || row.state != JOURNAL_STATE_PERSISTED {
            return RowOutcome::PublicationRetained {
                retryable: false,
                reason: "row is not a persisted room message".to_string(),
            };
        }
        if row.project_id != self.config.project_id {
            return RowOutcome::PublicationRetained {
                retryable: false,
                reason: "pending row is outside the configured local authority project".to_string(),
            };
        }
        if row.party_a.is_empty()
            || !row.party_b.is_empty()
            || row.party_a != row.destination_id
        {
            return RowOutcome::Fenced {
                diagnostic: DIAGNOSTIC_JOURNAL_CORRUPT,
            };
        }

        let message_id = match validate_canonical_identity(row) {
            Ok(message_id) => message_id,
            Err(diagnostic) => return RowOutcome::Fenced { diagnostic },
        };
        let dataset_epoch = match i64::try_from(self.config.dataset_epoch) {
            Ok(epoch) => epoch,
            Err(_) => {
                return RowOutcome::Fatal(LocalPersistenceFatal::JournalRejected {
                    message: "local authority dataset epoch exceeds i64".to_string(),
                });
            }
        };
        let request = crate::PublishRoomSyncRequest {
            project_id: row.project_id.clone(),
            dataset_epoch,
            room_id: row.party_a.clone(),
            batch: vec![crate::RoomSyncBatchEntry {
                stream_seq: row.stream_seq,
                sender_id: row.sender_id.clone(),
                message_id: message_id.to_string(),
            }],
        };

        let mut attempts = 0u8;
        loop {
            if Instant::now() >= deadline {
                return RowOutcome::PublicationRetained {
                    retryable: true,
                    reason: "row deadline elapsed before room publication".to_string(),
                };
            }
            let permit = match self.acquire_rpc(deadline).await {
                Ok(permit) => permit,
                Err(reason) => {
                    return RowOutcome::PublicationRetained {
                        retryable: true,
                        reason,
                    };
                }
            };

            attempts = attempts.saturating_add(1);
            self.counters
                .record_rpc(LocalPersistenceOperation::PublishRoom);
            let remaining = deadline.saturating_duration_since(Instant::now());
            let rpc_timeout = self.config.rpc_timeout.min(remaining);
            let outcome = if rpc_timeout.is_zero() {
                Err(PublishSyncError::Retryable(
                    "row deadline elapsed".to_string(),
                ))
            } else {
                self.publish_room_sync(&request, rpc_timeout).await
            };
            drop(permit);

            match outcome {
                Ok(response) => {
                    let remote_head = response.published_through_seq;
                    if remote_head < row.stream_seq {
                        self.counters.record_head_below_target();
                        return RowOutcome::PublicationRetained {
                            retryable: true,
                            reason: format!(
                                "remote published head {remote_head} is below target stream_seq {}",
                                row.stream_seq
                            ),
                        };
                    }
                    let confirmation = RemotePublicationConfirmation {
                        binding: (
                            row.admission_seq,
                            row.server_message_id,
                            row.payload_fingerprint,
                        ),
                        dataset_epoch: self.config.dataset_epoch,
                        remote_stream: StreamPublication {
                            project_id: row.project_id.clone(),
                            kind: JOURNAL_KIND_ROOM,
                            party_a: row.party_a.clone(),
                            party_b: row.party_b.clone(),
                            through_stream_seq: remote_head,
                        },
                    };
                    return self
                        .confirm_publication_with_retry(confirmation, deadline)
                        .await;
                }
                Err(PublishSyncError::Authorization) => {
                    return RowOutcome::Fenced {
                        diagnostic: DIAGNOSTIC_PUBLISH_AUTH,
                    };
                }
                Err(error) => {
                    let retryable = error.retryable();
                    if !retryable || attempts >= self.config.max_attempts {
                        return RowOutcome::PublicationRetained {
                            retryable,
                            reason: error.to_string(),
                        };
                    }
                    let delay =
                        backoff_delay(attempts, self.config.backoff_base, self.config.backoff_cap);
                    if Instant::now() + delay >= deadline {
                        return RowOutcome::PublicationRetained {
                            retryable,
                            reason: error.to_string(),
                        };
                    }
                    warn!(
                        attempt = attempts,
                        stream_seq = row.stream_seq,
                        delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                        error = %error,
                        "room publication attempt failed; retrying the exact same row"
                    );
                    sleep(delay).await;
                }
            }
        }
    }

    async fn publish_direct_sync(
        &self,
        request: &crate::PublishDirectSyncRequest,
        rpc_timeout: Duration,
    ) -> Result<crate::PublishDirectSyncResponse, PublishSyncError> {
        let mut client = self.chat.clone();
        let mut tonic_request = tonic::Request::new(request.clone());
        self.publish_credential.attach(&mut tonic_request);
        tonic_request.set_timeout(rpc_timeout);
        match timeout(rpc_timeout, client.publish_direct_sync(tonic_request)).await {
            Ok(Ok(response)) => Ok(response.into_inner()),
            Ok(Err(status)) => Err(map_publish_status(status, "direct")),
            Err(_) => Err(PublishSyncError::Retryable(
                "direct sync publication timed out".to_string(),
            )),
        }
    }

    async fn publish_room_sync(
        &self,
        request: &crate::PublishRoomSyncRequest,
        rpc_timeout: Duration,
    ) -> Result<crate::PublishRoomSyncResponse, PublishSyncError> {
        let mut client = self.chat.clone();
        let mut tonic_request = tonic::Request::new(request.clone());
        self.publish_credential.attach(&mut tonic_request);
        tonic_request.set_timeout(rpc_timeout);
        match timeout(rpc_timeout, client.publish_room_sync(tonic_request)).await {
            Ok(Ok(response)) => Ok(response.into_inner()),
            Ok(Err(status)) => Err(map_publish_status(status, "room")),
            Err(_) => Err(PublishSyncError::Retryable(
                "room sync publication timed out".to_string(),
            )),
        }
    }

    /// Confirm the exact verified local row after the P2 RPC returned a head
    /// covering it. The core clamps confirmation to the exact next verified
    /// row; the remote head is evidence, never a local watermark jump.
    async fn confirm_publication_with_retry(
        &self,
        confirmation: RemotePublicationConfirmation,
        deadline: Instant,
    ) -> RowOutcome {
        let mut attempts = 0u8;
        loop {
            if Instant::now() >= deadline {
                return RowOutcome::PublicationRetained {
                    retryable: true,
                    reason: "row deadline elapsed before local publication confirmation".to_string(),
                };
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let wait = self.config.journal_timeout.min(remaining);
            if wait.is_zero() {
                return RowOutcome::PublicationRetained {
                    retryable: true,
                    reason: "row deadline elapsed before local publication confirmation".to_string(),
                };
            }

            self.counters
                .record_rpc(LocalPersistenceOperation::PublicationConfirm);
            let outcome = match timeout(
                wait,
                self.journal
                    .confirm_remote_publication(confirmation.clone()),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => Err(LocalJournalError::TimedOut),
            };

            match outcome {
                Ok(_report) => return RowOutcome::Published,
                Err(error) => {
                    if matches!(&error, &LocalJournalError::Unavailable) {
                        if self.journal.is_shutdown_requested() {
                            return RowOutcome::Shutdown;
                        }
                        return RowOutcome::Fatal(
                            LocalPersistenceFatal::JournalUnavailable {
                                message: "local journal writer is unavailable".to_string(),
                            },
                        );
                    }
                    if publication_confirmation_fences(&error) {
                        return RowOutcome::Fenced {
                            diagnostic: DIAGNOSTIC_JOURNAL_CORRUPT,
                        };
                    }
                    if mark_error_is_fatal(&error) {
                        return RowOutcome::Fatal(
                            LocalPersistenceFatal::JournalRejected {
                                message: error.to_string(),
                            },
                        );
                    }
                    if !error.is_retryable() {
                        // Isolated stream proof conflicts (gap, binding
                        // mismatch, quarantine/transition race) keep the row
                        // in state 2 and do not stop other streams.
                        return RowOutcome::PublicationRetained {
                            retryable: false,
                            reason: error.to_string(),
                        };
                    }

                    attempts = attempts.saturating_add(1);
                    if attempts >= self.config.max_attempts {
                        return RowOutcome::PublicationRetained {
                            retryable: true,
                            reason: error.to_string(),
                        };
                    }
                    let delay =
                        backoff_delay(attempts, self.config.backoff_base, self.config.backoff_cap);
                    if Instant::now() + delay >= deadline {
                        return RowOutcome::PublicationRetained {
                            retryable: true,
                            reason: error.to_string(),
                        };
                    }
                    warn!(
                        attempt = attempts,
                        delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                        error = %error,
                        "local publication confirmation failed; retrying without an RPC permit"
                    );
                    sleep(delay).await;
                }
            }
        }
    }

    /// Retry the mirror with the exact same request. The RPC permit is dropped
    /// before every backoff sleep.
    async fn mirror_with_retry(
        &self,
        request: &MirrorIdentityRequest,
        deadline: Instant,
    ) -> MirrorCallResult {
        let mut attempts = 0u8;

        loop {
            if Instant::now() >= deadline {
                return MirrorCallResult::Unresolved {
                    retryable: true,
                    reason: "row deadline elapsed before mirror".to_string(),
                };
            }

            let permit = match self.acquire_rpc(deadline).await {
                Ok(permit) => permit,
                Err(reason) => {
                    return MirrorCallResult::Unresolved {
                        retryable: true,
                        reason,
                    };
                }
            };

            attempts = attempts.saturating_add(1);
            self.counters.record_rpc(LocalPersistenceOperation::Mirror);
            let remaining = deadline.saturating_duration_since(Instant::now());
            let rpc_timeout = self.config.rpc_timeout.min(remaining);
            let outcome = if rpc_timeout.is_zero() {
                Err(MirrorIdentityError::Retryable(
                    "row deadline elapsed".to_string(),
                ))
            } else {
                self.mirror.mirror_identity(request, rpc_timeout).await
            };
            drop(permit);

            match outcome {
                Ok(_) => return MirrorCallResult::Succeeded,
                Err(MirrorIdentityError::Conflict) => return MirrorCallResult::Conflict,
                Err(MirrorIdentityError::Authorization) => {
                    return MirrorCallResult::Authorization;
                }
                Err(error) => {
                    let retryable = error.retryable();
                    if !retryable || attempts >= self.config.max_attempts {
                        return MirrorCallResult::Unresolved {
                            retryable,
                            reason: error.to_string(),
                        };
                    }

                    let delay =
                        backoff_delay(attempts, self.config.backoff_base, self.config.backoff_cap);
                    if Instant::now() + delay >= deadline {
                        return MirrorCallResult::Unresolved {
                            retryable,
                            reason: error.to_string(),
                        };
                    }

                    warn!(
                        attempt = attempts,
                        delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                        error = %error,
                        "mirror attempt failed; retrying the same canonical identity"
                    );
                    sleep(delay).await;
                }
            }
        }
    }

    /// Retry the existing business write with the exact same request.
    async fn write_with_retry(&self, request: &WriteRequest, deadline: Instant) -> WriteCallResult {
        let mut attempts = 0u8;

        loop {
            if Instant::now() >= deadline {
                return WriteCallResult::Unresolved {
                    retryable: true,
                    reason: "row deadline elapsed before write".to_string(),
                };
            }

            let permit = match self.acquire_rpc(deadline).await {
                Ok(permit) => permit,
                Err(reason) => {
                    return WriteCallResult::Unresolved {
                        retryable: true,
                        reason,
                    };
                }
            };

            attempts = attempts.saturating_add(1);
            self.counters.record_rpc(LocalPersistenceOperation::Write);
            let remaining = deadline.saturating_duration_since(Instant::now());
            let rpc_timeout = self.config.rpc_timeout.min(remaining);
            let outcome = if rpc_timeout.is_zero() {
                Err(WriteFailure::Timeout)
            } else {
                self.send_write(request, rpc_timeout).await
            };
            drop(permit);

            match outcome {
                Ok(()) => return WriteCallResult::Succeeded,
                Err(error) => {
                    let retryable = error.retryable();
                    if !retryable || attempts >= self.config.max_attempts {
                        return WriteCallResult::Unresolved {
                            retryable,
                            reason: error.to_string(),
                        };
                    }

                    let delay =
                        backoff_delay(attempts, self.config.backoff_base, self.config.backoff_cap);
                    if Instant::now() + delay >= deadline {
                        return WriteCallResult::Unresolved {
                            retryable,
                            reason: error.to_string(),
                        };
                    }

                    warn!(
                        attempt = attempts,
                        delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                        error = %error,
                        "write attempt failed; retrying the same canonical identity"
                    );
                    sleep(delay).await;
                }
            }
        }
    }

    async fn send_write(
        &self,
        request: &WriteRequest,
        rpc_timeout: Duration,
    ) -> Result<(), WriteFailure> {
        let mut client = self.chat.clone();

        match request {
            WriteRequest::Direct(request) => {
                let mut request = tonic::Request::new(request.clone());
                request.set_timeout(rpc_timeout);
                match timeout(rpc_timeout, client.write_dm(request)).await {
                    Ok(Ok(response)) => {
                        let response = response.into_inner();
                        if response.success {
                            Ok(())
                        } else {
                            // Legacy application failures cannot be classified
                            // as transient; treat them as permanent.
                            Err(WriteFailure::Rejected(response.error_message))
                        }
                    }
                    Ok(Err(status)) => Err(WriteFailure::Status(status)),
                    Err(_) => Err(WriteFailure::Timeout),
                }
            }
            WriteRequest::Room(request) => {
                let mut request = tonic::Request::new(request.clone());
                request.set_timeout(rpc_timeout);
                match timeout(rpc_timeout, client.write_room_message(request)).await {
                    Ok(Ok(response)) => {
                        let response = response.into_inner();
                        if response.success {
                            Ok(())
                        } else {
                            Err(WriteFailure::Rejected(response.error_message))
                        }
                    }
                    Ok(Err(status)) => Err(WriteFailure::Status(status)),
                    Err(_) => Err(WriteFailure::Timeout),
                }
            }
        }
    }

    /// Report the exact binding after both RPCs succeeded.
    ///
    /// A journal retry runs without an RPC permit. If it exhausts, the row
    /// remains state 1; the next sweep re-mirrors and re-writes the same
    /// identity, which is idempotent.
    async fn mark_with_retry(&self, binding: SettleBinding, deadline: Instant) -> MarkCallResult {
        let mut attempts = 0u8;

        loop {
            if Instant::now() >= deadline {
                return MarkCallResult::Unresolved {
                    retryable: true,
                    reason: "row deadline elapsed before the local persistence mark".to_string(),
                };
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            let wait = self.config.journal_timeout.min(remaining);
            if wait.is_zero() {
                return MarkCallResult::Unresolved {
                    retryable: true,
                    reason: "row deadline elapsed before the local persistence mark".to_string(),
                };
            }

            self.counters.record_rpc(LocalPersistenceOperation::Mark);
            let outcome = match timeout(wait, self.journal.mark_persisted(vec![binding])).await {
                Ok(result) => result,
                Err(_) => Err(LocalJournalError::TimedOut),
            };

            match outcome {
                Ok(report) => {
                    if report.transitioned == 1 || report.already_settled == 1 {
                        return MarkCallResult::Persisted;
                    }
                    return MarkCallResult::Unresolved {
                        retryable: false,
                        reason: "local journal did not transition the binding".to_string(),
                    };
                }
                Err(error) => {
                    if matches!(&error, &LocalJournalError::Unavailable) {
                        if self.journal.is_shutdown_requested() {
                            return MarkCallResult::Shutdown;
                        }
                        return MarkCallResult::Fatal(LocalPersistenceFatal::JournalUnavailable {
                            message: "local journal writer is unavailable".to_string(),
                        });
                    }
                    if journal_error_fences(&error) {
                        return MarkCallResult::Fenced {
                            diagnostic: DIAGNOSTIC_JOURNAL_BINDING,
                        };
                    }
                    if mark_error_is_fatal(&error) {
                        return MarkCallResult::Fatal(LocalPersistenceFatal::JournalRejected {
                            message: error.to_string(),
                        });
                    }
                    if !error.is_retryable() {
                        return MarkCallResult::Unresolved {
                            retryable: false,
                            reason: error.to_string(),
                        };
                    }

                    attempts = attempts.saturating_add(1);
                    if attempts >= self.config.max_attempts {
                        return MarkCallResult::Unresolved {
                            retryable: true,
                            reason: error.to_string(),
                        };
                    }

                    let delay =
                        backoff_delay(attempts, self.config.backoff_base, self.config.backoff_cap);
                    if Instant::now() + delay >= deadline {
                        return MarkCallResult::Unresolved {
                            retryable: true,
                            reason: error.to_string(),
                        };
                    }

                    warn!(
                        attempt = attempts,
                        delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                        error = %error,
                        "local persistence mark failed; retrying without an RPC permit"
                    );
                    sleep(delay).await;
                }
            }
        }
    }

    async fn acquire_rpc(&self, deadline: Instant) -> Result<OwnedSemaphorePermit, String> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("row deadline elapsed before an RPC permit was available".to_string());
        }

        match timeout(remaining, self.rpc_gate.clone().acquire_owned()).await {
            Ok(Ok(permit)) => Ok(permit),
            Ok(Err(_)) => Err("local persistence RPC gate is closed".to_string()),
            Err(_) => Err("row deadline elapsed while waiting for an RPC permit".to_string()),
        }
    }
}

// ---------------------------------------------------------------------------
// Write request construction
// ---------------------------------------------------------------------------

/// The exact existing business-write request for one journal row.
#[derive(Clone)]
enum WriteRequest {
    Direct(crate::WriteDmRequest),
    Room(crate::WriteRoomMessageRequest),
}

impl WriteRequest {
    fn build(row: &PendingEnvelope, content: String) -> Self {
        // `content` is moved into exactly one request; both variants use the
        // same canonical ids and timestamp as the mirror.
        let message_id = Uuid::from_bytes(row.server_message_id).to_string();
        let client_message_id = Uuid::from_bytes(row.client_message_id).to_string();
        let timestamp = row.canonical_timestamp_ms;

        if row.kind == JOURNAL_KIND_DIRECT {
            Self::Direct(crate::WriteDmRequest {
                project_id: row.project_id.clone(),
                sender_id: row.sender_id.clone(),
                receiver_id: row.destination_id.clone(),
                message: content,
                message_id,
                timestamp,
                client_message_id,
            })
        } else {
            Self::Room(crate::WriteRoomMessageRequest {
                project_id: row.project_id.clone(),
                room_id: row.destination_id.clone(),
                sender_id: row.sender_id.clone(),
                content,
                message_id,
                timestamp,
                client_message_id,
            })
        }
    }
}

enum WriteFailure {
    Status(tonic::Status),
    Rejected(String),
    Timeout,
}

impl WriteFailure {
    fn retryable(&self) -> bool {
        match self {
            Self::Status(status) => status_is_retryable(status.code()),
            Self::Rejected(_) => false,
            Self::Timeout => true,
        }
    }
}

impl fmt::Display for WriteFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status(status) => {
                write!(formatter, "gRPC {}: {}", status.code(), status.message())
            }
            Self::Rejected(message) => formatter.write_str(message.as_str()),
            Self::Timeout => formatter.write_str("write attempt timed out"),
        }
    }
}

/// Failure of one direct- or room-sync publication RPC.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PublishSyncError {
    /// Dedicated authority credential/project rejected; fence.
    Authorization,
    /// Transport/coordinator failure; retry the exact same row.
    Retryable(String),
    /// Deterministic proof/validation failure; retain state 2 and continue.
    Permanent(String),
}

impl PublishSyncError {
    fn retryable(&self) -> bool {
        matches!(self, Self::Retryable(_))
    }
}

impl fmt::Display for PublishSyncError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Authorization => {
                formatter.write_str("sync authority authorization failed")
            }
            Self::Retryable(message) | Self::Permanent(message) => {
                formatter.write_str(message.as_str())
            }
        }
    }
}

fn map_publish_status(status: tonic::Status, stream: &str) -> PublishSyncError {
    match status.code() {
        Code::PermissionDenied | Code::Unauthenticated => PublishSyncError::Authorization,
        code if status_is_retryable(code) => PublishSyncError::Retryable(format!(
            "{stream} sync publication failed ({}): {}",
            status.code(),
            status.message()
        )),
        _ => PublishSyncError::Permanent(format!(
            "{stream} sync publication failed ({}): {}",
            status.code(),
            status.message()
        )),
    }
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

/// The journal's canonical pair must be a coherent v1 timeuuid. This never
/// rewrites the bytes; it only refuses to mirror an incoherent binding.
fn validate_canonical_identity(row: &PendingEnvelope) -> Result<Uuid, &'static str> {
    let id = Uuid::from_bytes(row.server_message_id);
    let Some(embedded_ms) = canonical_millis(id) else {
        return Err(DIAGNOSTIC_IDENTITY_INVALID);
    };
    if embedded_ms != row.canonical_timestamp_ms {
        return Err(DIAGNOSTIC_IDENTITY_INVALID);
    }
    Ok(id)
}

/// Matches the existing persistence status classification
/// (`persistance_actor::error::status_is_retryable`), which is private to that
/// module. Only transport-level failures that can plausibly succeed on the same
/// exact identity are retried.
fn status_is_retryable(code: Code) -> bool {
    matches!(
        code,
        Code::Unavailable
            | Code::ResourceExhausted
            | Code::Aborted
            | Code::DeadlineExceeded
            | Code::Unknown
    )
}

/// A journal failure that proves the local binding is no longer the one this
/// worker read. The authority fails closed; nothing is remapped.
fn journal_error_fences(error: &LocalJournalError) -> bool {
    matches!(
        error,
        LocalJournalError::Journal(
            JournalError::BindingMismatch { .. }
                | JournalError::UnknownCompletion { .. }
                | JournalError::Corrupt(_)
        )
    )
}

/// Local publication-confirmation failures that prove journal corruption or
/// a vanished row. Binding/proof conflicts such as `NotPublished` and
/// `BindingMismatch` are deliberately *not* here: they stay isolated to the
/// stream row and are retained for a later sweep.
fn publication_confirmation_fences(error: &LocalJournalError) -> bool {
    matches!(
        error,
        LocalJournalError::Journal(
            JournalError::UnknownCompletion { .. } | JournalError::Corrupt(_)
        )
    )
}

/// A mark failure that says the worker or writer is unhealthy, not that this
/// one row has a business outcome. It stops with a typed fatal instead of
/// spinning over every remaining row.
fn mark_error_is_fatal(error: &LocalJournalError) -> bool {
    matches!(
        error,
        LocalJournalError::InvalidInput(_)
            | LocalJournalError::Journal(
                JournalError::InvalidInput(_)
                    | JournalError::BatchTooLarge { .. }
                    | JournalError::Io(_)
                    | JournalError::Closed
                    | JournalError::NotInitialized(_)
                    | JournalError::SchemaMismatch(_)
                    | JournalError::AuthorityMismatch
                    | JournalError::DatasetMismatch
                    | JournalError::InvalidConfig(_)
                    | JournalError::UnsafePath(_)
                    | JournalError::StorageCap { .. }
                    | JournalError::IdentityCap { .. }
                    | JournalError::ResourceCap { .. }
            )
    )
}

/// Capped exponential backoff with full jitter. `attempt` is the number of
/// attempts already made (1 after the first failure).
fn backoff_delay(attempt: u8, base: Duration, cap: Duration) -> Duration {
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

    let seed = Uuid::new_v4().as_u128() as u64;
    Duration::from_millis(seed % window_ms.saturating_add(1))
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    loop {
        if *shutdown.borrow() {
            return;
        }
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}
