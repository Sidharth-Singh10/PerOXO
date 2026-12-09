//! Startup contract for a LOCAL synthetic/disposable authority.
//!
//! With the default `sqlite-journal` Cargo feature (which implies
//! `persistence`), an absent `PER_OXO_LOCAL_AUTHORITY` selects
//! `synthetic-disposable`. Every remaining setting is then required, so an
//! incomplete configuration fails startup instead of silently using the
//! legacy remote path. Building with `--no-default-features --features
//! persistence` restores the legacy default, where an absent mode means
//! `disabled`. An explicit `disabled` always selects the legacy path, and an
//! explicit `synthetic-disposable` is honoured under either build.
//!
//! This module owns the project-scoped DIRECT thin slice. It still does not
//! create a database, mint an identity, emit `LocallyAccepted`, or change the
//! legacy path for ordinary projects. Activation is explicit and happens only
//! after the authenticated chat-service readiness probe confirms the exact
//! project and an existing journal opens successfully.
//!
//! # Gateway adapter
//!
//! The runtime uses the committed gateway adapter directly:
//! `per_oxo::local_journal::LocalJournalHandle::open_existing(JournalConfig,
//! usize).await`. That adapter owns one dedicated OS thread for
//! `sqlite_journal::Journal` and never runs SQLite on a Tokio worker. Its
//! `admit`, `lookup_admission`, `pending_page`, `pending_unsettled_page`,
//! `mark_persisted`, `stats` and `shutdown` methods are the exact operations
//! used by the gateway.
//!
//! Opening is never part of the legacy remote-mint path. A disabled mode does
//! not touch the journal, and the runtime always calls `open_existing`; it
//! never calls `initialize`, so it cannot create a database. The DIRECT
//! session path admits only after the existing authorization/validation, and
//! emits best-effort live only for a fresh committed append. A legacy
//! `Persisted` acknowledgement is sent only after the exact journal row reaches
//! state 2 or 3; a timeout is deferred/retryable and never a fabricated
//! rejection of the commit.
//!
//! The mirror settings are parsed and required, including the exact project
//! and dedicated credential used by the chat-service mirror authority.
//! `activate` performs the authenticated `CheckMirrorAuthority` readiness
//! probe and only then opens the existing journal. The redrive owner calls
//! `MirrorClaimIdentity` before the existing `WriteDM`/`WriteRoom` gate; this
//! module does not guess or reimplement that sequence, and it never logs the
//! credential.
//!
//! Activation is project-scoped. A configured mode that the server does not
//! confirm fails startup instead of silently falling back to remote identity
//! minting. Local ROOM admission remains disabled until membership is checked
//! before admission.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::CheckMirrorAuthorityRequest;
use crate::grpc_auth::ChatClient;
use crate::local_journal::{
    AdmissionRequest, AdmitOutcome, CloseReport, DEFAULT_COMMAND_CAPACITY, JournalConfig,
    JournalError, LocalJournalError, LocalJournalHandle, MAX_COMMAND_CAPACITY,
};
use sqlite_journal::journal::{Admission, KIND_DIRECT, KIND_ROOM};
use sqlite_journal::schema::{STATE_PERSISTED, STATE_PUBLISHED, STATE_QUARANTINED};
use uuid::Uuid;

pub const MODE_ENV: &str = "PER_OXO_LOCAL_AUTHORITY";
pub const PROJECT_ENV: &str = "PER_OXO_LOCAL_AUTHORITY_PROJECT";
pub const JOURNAL_PATH_ENV: &str = "PER_OXO_LOCAL_AUTHORITY_JOURNAL_PATH";
pub const AUTHORITY_ID_ENV: &str = "PER_OXO_LOCAL_AUTHORITY_ID";
pub const DATASET_EPOCH_ENV: &str = "PER_OXO_LOCAL_AUTHORITY_EPOCH";
pub const MIRROR_ADDR_ENV: &str = "PER_OXO_LOCAL_AUTHORITY_MIRROR_ADDR";
pub const MIRROR_MODE_ENV: &str = "PER_OXO_LOCAL_AUTHORITY_MIRROR_MODE";
pub const MIRROR_PROJECT_ENV: &str = "PER_OXO_LOCAL_AUTHORITY_MIRROR_PROJECT";
pub const MIRROR_SECRET_ENV: &str = "PER_OXO_LOCAL_AUTHORITY_MIRROR_SECRET";
pub const MAX_STORAGE_BYTES_ENV: &str = "PER_OXO_LOCAL_AUTHORITY_MAX_STORAGE_BYTES";
pub const MAX_IDENTITIES_ENV: &str = "PER_OXO_LOCAL_AUTHORITY_MAX_IDENTITIES";
pub const MAX_RETAINED_BYTES_ENV: &str = "PER_OXO_LOCAL_AUTHORITY_MAX_RETAINED_BYTES";
pub const MAX_UNSETTLED_BYTES_ENV: &str = "PER_OXO_LOCAL_AUTHORITY_MAX_UNSETTLED_BYTES";
pub const COMMAND_CAPACITY_ENV: &str = "PER_OXO_LOCAL_AUTHORITY_COMMAND_CAPACITY";

/// Header the chat-service mirror authority requires on `MirrorClaimIdentity`.
pub const MIRROR_CREDENTIAL_HEADER: &str = "x-authority-credential";

pub const MODE_DISABLED: &str = "disabled";
pub const MODE_SYNTHETIC_DISPOSABLE: &str = "synthetic-disposable";
pub const MIRROR_MODE_VERIFY_ONLY: &str = "verify-only";

const MAX_MIRROR_ADDR_LEN: usize = 512;
const MAX_MIRROR_SECRET_LEN: usize = 512;
const READINESS_TIMEOUT: Duration = Duration::from_secs(5);
const LOCAL_SETTLE_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Conservative standby limits for the synthetic/disposable mode. They are
/// finite, so the core's bounded-configuration gate is satisfied without the
/// unsafe unbounded escape hatch. Operators can override each value.
const DEFAULT_MAX_STORAGE_BYTES: u64 = 1024 * 1024 * 1024;
const DEFAULT_MAX_IDENTITIES: u64 = 1_000_000;
const DEFAULT_MAX_RETAINED_ENVELOPE_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_MAX_UNSETTLED_CHARGE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalAuthorityMode {
    Disabled,
    SyntheticDisposable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalAuthorityActivation {
    Disabled,
    /// All startup inputs are present and valid. Activation still happens
    /// later in state construction only after the authenticated readiness
    /// probe and the existing-journal open both succeed.
    Configured,
}

/// Startup status that is safe to log. It deliberately carries no project,
/// path, authority id, epoch, endpoint or credential value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalAuthorityStatus {
    pub mode: LocalAuthorityMode,
    pub activation: LocalAuthorityActivation,
    pub configured: bool,
}

/// Mirror settings required before any activation request can be accepted.
///
/// The mirror is the verify-only chat-service authority. It must never mint an
/// id. The credential is dedicated to this gateway/authority pair; it is not a
/// generic service token. Debug output redacts both the endpoint and the
/// credential so neither can leak through structured logging.
#[derive(Clone, PartialEq, Eq)]
pub struct MirrorAuthoritySettings {
    endpoint: String,
    project_id: String,
    credential: String,
}

impl MirrorAuthoritySettings {
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Must be identical to the local synthetic authority project.
    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    /// Dedicated `x-authority-credential` value. Never log or include this in
    /// an error, status line or debug output.
    pub fn credential(&self) -> &str {
        &self.credential
    }

    /// Header pair for the future `MirrorClaimIdentity` request. The caller
    /// must not log the returned value.
    pub fn credential_header(&self) -> (&'static str, &str) {
        (MIRROR_CREDENTIAL_HEADER, &self.credential)
    }

    /// The only supported mode. Kept as a method so callers do not assume the
    /// mode can be changed at runtime.
    pub const fn verify_only(&self) -> bool {
        true
    }
}

impl std::fmt::Debug for MirrorAuthoritySettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MirrorAuthoritySettings")
            .field("endpoint", &"<configured>")
            .field("project_id", &"<configured>")
            .field("credential", &"<redacted>")
            .finish()
    }
}

/// Parsed, validated startup input for the LOCAL synthetic/disposable mode.
///
/// Constructing this value does not create the journal, open the journal, or
/// enable any session path. The journal path must already exist; a missing
/// database is an error rather than an implicit `initialize`.
pub struct LocalAuthorityStartup {
    mode: LocalAuthorityMode,
    details: Option<LocalAuthorityDetails>,
}

struct LocalAuthorityDetails {
    project_id: String,
    journal_path: PathBuf,
    authority_id: [u8; 16],
    dataset_epoch: u64,
    mirror: MirrorAuthoritySettings,
    max_storage_bytes: u64,
    max_identities: u64,
    max_retained_envelope_bytes: u64,
    max_unsettled_charge_bytes: u64,
    command_capacity: usize,
}

impl std::fmt::Debug for LocalAuthorityStartup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalAuthorityStartup")
            .field("mode", &self.mode)
            .field("configured", &self.details.is_some())
            .finish_non_exhaustive()
    }
}

impl LocalAuthorityStartup {
    /// Parse startup configuration.
    ///
    /// An absent mode selects `synthetic-disposable` when the
    /// `sqlite-journal` feature is enabled and `disabled` otherwise. The
    /// synthetic branch validates every remaining field, so an incomplete
    /// setup is an error rather than an implicit fallback to the legacy path.
    pub fn from_env() -> Result<Self, LocalAuthorityConfigError> {
        match env::var(MODE_ENV) {
            Ok(value) if value == MODE_DISABLED => Ok(Self::disabled()),
            Ok(value) if value == MODE_SYNTHETIC_DISPOSABLE => Self::synthetic_from_env(),
            Ok(_) => Err(LocalAuthorityConfigError::InvalidMode),
            Err(env::VarError::NotPresent) => Self::mode_when_absent(),
            Err(env::VarError::NotUnicode(_)) => Err(LocalAuthorityConfigError::InvalidMode),
        }
    }

    #[cfg(feature = "sqlite-journal")]
    fn mode_when_absent() -> Result<Self, LocalAuthorityConfigError> {
        Self::synthetic_from_env()
    }

    #[cfg(not(feature = "sqlite-journal"))]
    fn mode_when_absent() -> Result<Self, LocalAuthorityConfigError> {
        Ok(Self::disabled())
    }

    pub const fn disabled() -> Self {
        Self {
            mode: LocalAuthorityMode::Disabled,
            details: None,
        }
    }

    fn synthetic_from_env() -> Result<Self, LocalAuthorityConfigError> {
        let project_id = required(PROJECT_ENV)?;
        crate::validate::validate_id(&project_id)
            .map_err(|_| LocalAuthorityConfigError::InvalidProject)?;

        let raw_path = required(JOURNAL_PATH_ENV)?;
        let journal_path = PathBuf::from(raw_path);
        if !journal_path.is_absolute() {
            return Err(LocalAuthorityConfigError::JournalPathNotAbsolute);
        }
        verify_existing_journal_path(&journal_path)?;

        let authority_id = parse_authority_id(&required(AUTHORITY_ID_ENV)?)?;
        let dataset_epoch = parse_dataset_epoch(&required(DATASET_EPOCH_ENV)?)?;

        let max_storage_bytes = optional_u64(MAX_STORAGE_BYTES_ENV, DEFAULT_MAX_STORAGE_BYTES)?;
        let max_identities = optional_u64(MAX_IDENTITIES_ENV, DEFAULT_MAX_IDENTITIES)?;
        let max_retained_envelope_bytes =
            optional_u64(MAX_RETAINED_BYTES_ENV, DEFAULT_MAX_RETAINED_ENVELOPE_BYTES)?;
        let max_unsettled_charge_bytes =
            optional_u64(MAX_UNSETTLED_BYTES_ENV, DEFAULT_MAX_UNSETTLED_CHARGE_BYTES)?;
        let command_capacity = optional_command_capacity()?;

        let endpoint = required(MIRROR_ADDR_ENV)?;
        verify_mirror_endpoint(&endpoint)?;
        let mirror_mode = required(MIRROR_MODE_ENV)?;
        if mirror_mode != MIRROR_MODE_VERIFY_ONLY {
            return Err(LocalAuthorityConfigError::InvalidMirrorMode);
        }
        let mirror_project = required(MIRROR_PROJECT_ENV)?;
        crate::validate::validate_id(&mirror_project)
            .map_err(|_| LocalAuthorityConfigError::InvalidMirrorProject)?;
        if mirror_project != project_id {
            return Err(LocalAuthorityConfigError::MirrorProjectMismatch);
        }
        let credential = required(MIRROR_SECRET_ENV)?;
        verify_mirror_credential(&credential)?;

        let details = LocalAuthorityDetails {
            project_id,
            journal_path,
            authority_id,
            dataset_epoch,
            mirror: MirrorAuthoritySettings {
                endpoint,
                project_id: mirror_project,
                credential,
            },
            max_storage_bytes,
            max_identities,
            max_retained_envelope_bytes,
            max_unsettled_charge_bytes,
            command_capacity,
        };

        // Validate the bounded configuration without opening or creating the
        // database. The core repeats this check under its own lock.
        details
            .journal_config()
            .validate_bounded()
            .map_err(|_| LocalAuthorityConfigError::InvalidLimits)?;

        Ok(Self {
            mode: LocalAuthorityMode::SyntheticDisposable,
            details: Some(details),
        })
    }

    pub const fn mode(&self) -> LocalAuthorityMode {
        self.mode
    }

    pub fn status(&self) -> LocalAuthorityStatus {
        LocalAuthorityStatus {
            mode: self.mode,
            activation: self.activation(),
            configured: self.details.is_some(),
        }
    }

    pub const fn activation(&self) -> LocalAuthorityActivation {
        match self.mode {
            LocalAuthorityMode::Disabled => LocalAuthorityActivation::Disabled,
            // Configuration is never sufficient. The lead-owned writer,
            // mirror and persistence wiring is a separate, reviewed change.
            LocalAuthorityMode::SyntheticDisposable => LocalAuthorityActivation::Configured,
        }
    }

    /// One bounded startup line. Values are intentionally absent so a log
    /// pipeline cannot capture the project, path, authority id or endpoint.
    pub fn log_startup_status(&self) {
        match self.activation() {
            LocalAuthorityActivation::Disabled => {
                tracing::debug!("LOCAL authority disabled");
            }
            LocalAuthorityActivation::Configured => {
                tracing::warn!(
                    "LOCAL synthetic/disposable authority requested; activation requires \
                     authenticated mirror-authority readiness and an existing validated journal"
                );
            }
        }
    }

    pub fn project_id(&self) -> Option<&str> {
        self.details.as_ref().map(|d| d.project_id.as_str())
    }

    pub fn journal_path(&self) -> Option<&Path> {
        self.details.as_ref().map(|d| d.journal_path.as_path())
    }

    /// The exact 16-byte authority id. This is an identifier, not a secret,
    /// but callers must not log it as startup telemetry.
    pub fn authority_id(&self) -> Option<[u8; 16]> {
        self.details.as_ref().map(|d| d.authority_id)
    }

    pub fn dataset_epoch(&self) -> Option<u64> {
        self.details.as_ref().map(|d| d.dataset_epoch)
    }

    pub fn mirror_authority(&self) -> Option<MirrorAuthoritySettings> {
        self.details.as_ref().map(|d| d.mirror.clone())
    }

    /// Open the validated journal as a **standby** runtime.
    ///
    /// Called by [`activate`] only after the authenticated readiness probe has
    /// confirmed this exact project. It always uses `open_existing`; it never
    /// creates a database. A disabled mode returns `None` and never touches the
    /// journal.
    ///
    /// The caller owns the returned handle and must call
    /// [`LocalAuthorityRuntime::shutdown`] only after ingress and all required
    /// queued operations have stopped.
    pub async fn open_standby(
        &self,
    ) -> Result<Option<LocalAuthorityRuntime>, LocalAuthorityOpenError> {
        let Some(details) = self.details.as_ref() else {
            // Legacy mode: never touch the journal.
            return Ok(None);
        };

        let journal =
            LocalJournalHandle::open_existing(details.journal_config(), details.command_capacity)
                .await
                .map_err(LocalAuthorityOpenError::from_local_journal)?;

        Ok(Some(LocalAuthorityRuntime { journal }))
    }
}

impl LocalAuthorityDetails {
    fn journal_config(&self) -> JournalConfig {
        let mut config = JournalConfig::new(
            self.journal_path.clone(),
            self.authority_id,
            self.dataset_epoch,
        );
        config.max_storage_bytes = self.max_storage_bytes;
        config.max_identities = self.max_identities;
        config.max_retained_envelope_bytes = self.max_retained_envelope_bytes;
        config.max_unsettled_charge_bytes = self.max_unsettled_charge_bytes;
        // Keep the runtime default (`start_checkpoint = true`). The journal
        // handle owns the checkpoint worker; once redrive has stopped,
        // `Journal::close_with_report` stops and joins that worker before it
        // closes the connection.
        config
    }
}

/// An opened journal wrapper used between successful readiness and construction
/// of the process-scoped [`LocalDirectAuthority`].
pub struct LocalAuthorityRuntime {
    journal: LocalJournalHandle,
}

impl LocalAuthorityRuntime {
    /// The exact adapter handle.
    pub fn handle(&self) -> &LocalJournalHandle {
        &self.journal
    }

    fn into_journal(self) -> LocalJournalHandle {
        self.journal
    }

    /// Request shutdown and own the writer join.
    ///
    /// Call only after ingress has stopped and all queued admission/persistence
    /// operations that must finish have completed. The adapter itself drops
    /// unstarted queued commands and lets an in-flight command finish.
    pub async fn shutdown(self) -> Result<CloseReport, LocalAuthorityOpenError> {
        self.journal
            .shutdown()
            .await
            .map_err(LocalAuthorityOpenError::from_local_journal)
    }
}

/// The process/project-scoped local DIRECT authority.
///
/// It is created only after the authenticated chat-service readiness probe
/// echoed the exact local project and the existing journal opened successfully.
/// It contains no mirror write path and no second live path; session admission
/// calls `admit_direct`, and live enqueue happens only after a fresh
/// `AdmitOutcome::Accepted`.
pub struct LocalDirectAuthority {
    project_id: String,
    dataset_epoch: u64,
    journal: LocalJournalHandle,
    mirror: MirrorAuthoritySettings,
    chat_client: ChatClient,
    failed: AtomicBool,
    diagnostic: OnceLock<&'static str>,
}

impl LocalDirectAuthority {
    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    pub fn dataset_epoch(&self) -> u64 {
        self.dataset_epoch
    }

    /// Dedicated mirror settings for the independent redrive worker. The
    /// credential accessor must never be logged.
    pub fn mirror_authority(&self) -> &MirrorAuthoritySettings {
        &self.mirror
    }

    /// One-way worker/authority health fence. Once set, no new local
    /// admission is accepted and the legacy remote minter is never used as a
    /// fallback.
    pub fn fail_closed(&self, diagnostic: &'static str) {
        let _ = self.diagnostic.set(diagnostic);
        self.failed.store(true, Ordering::Release);
    }

    pub fn is_healthy(&self) -> bool {
        !self.failed.load(Ordering::Acquire)
    }

    pub fn fence_diagnostic(&self) -> Option<&'static str> {
        self.diagnostic.get().copied()
    }

    /// Exact journal handle for the independent redrive owner. Redrive uses
    /// `pending_unsettled_page`/`lookup_admission` and `mark_persisted`; it
    /// must not mint another identity or submit legacy scheduler work.
    pub fn journal(&self) -> &LocalJournalHandle {
        &self.journal
    }

    /// Admit one DIRECT message after the session has completed authorization
    /// and validation. The journal owns the canonical id, timestamp and
    /// sequences.
    pub async fn admit_direct(
        &self,
        sender_id: &str,
        destination_id: &str,
        client_message_id: Uuid,
        content: String,
    ) -> Result<AdmitOutcome, LocalDirectAdmissionError> {
        if !self.is_healthy() {
            return Err(LocalDirectAdmissionError::Fenced);
        }

        self.journal
            .admit(AdmissionRequest {
                project_id: self.project_id.clone(),
                sender_id: sender_id.to_string(),
                destination_id: destination_id.to_string(),
                kind: KIND_DIRECT,
                client_message_id: *client_message_id.as_bytes(),
                tick_100ns: 0,
                received_at_ms: now_ms(),
                content: content.into_bytes(),
                payload_fingerprint: None,
            })
            .await
            .map_err(LocalDirectAdmissionError::Journal)
    }

    /// Bounded direct catch-up through the enrolled chat-service projection.
    ///
    /// The project and caller are supplied by the authenticated session; this
    /// method only forwards the exact peer, opaque cursor and capped limit. It
    /// never mints, maps or advances a cursor locally.
    pub async fn read_direct_sync(
        &self,
        caller_user_id: &str,
        peer_user_id: &str,
        cursor: Vec<u8>,
        limit: i32,
        timeout: Duration,
    ) -> Result<crate::ReadDirectSyncResponse, LocalDirectSyncError> {
        let dataset_epoch =
            i64::try_from(self.dataset_epoch).map_err(|_| LocalDirectSyncError::InvalidEpoch)?;
        let credential: tonic::metadata::MetadataValue<tonic::metadata::Ascii> = self
            .mirror
            .credential()
            .parse()
            .map_err(|_| LocalDirectSyncError::InvalidCredential)?;

        let mut request = tonic::Request::new(crate::ReadDirectSyncRequest {
            project_id: self.project_id.clone(),
            dataset_epoch,
            caller_user_id: caller_user_id.to_string(),
            peer_user_id: peer_user_id.to_string(),
            cursor,
            limit,
        });
        request
            .metadata_mut()
            .insert(MIRROR_CREDENTIAL_HEADER, credential);
        request.set_timeout(timeout);

        let mut client = self.chat_client.clone();
        match tokio::time::timeout(timeout, client.read_direct_sync(request)).await {
            Ok(Ok(response)) => Ok(response.into_inner()),
            Ok(Err(_)) => Err(LocalDirectSyncError::Rejected),
            Err(_) => Err(LocalDirectSyncError::TimedOut),
        }
    }

    /// Bounded room catch-up through the enrolled chat-service projection.
    ///
    /// Caller identity and live membership are checked by the gateway before
    /// this call. The request carries only the exact room, opaque cursor and
    /// capped limit; no cursor is minted or advanced locally.
    pub async fn read_room_sync(
        &self,
        caller_user_id: &str,
        room_id: &str,
        cursor: Vec<u8>,
        limit: i32,
        timeout: Duration,
    ) -> Result<crate::ReadRoomSyncResponse, LocalRoomSyncError> {
        let dataset_epoch =
            i64::try_from(self.dataset_epoch).map_err(|_| LocalRoomSyncError::InvalidEpoch)?;
        let credential: tonic::metadata::MetadataValue<tonic::metadata::Ascii> = self
            .mirror
            .credential()
            .parse()
            .map_err(|_| LocalRoomSyncError::InvalidCredential)?;

        let mut request = tonic::Request::new(crate::ReadRoomSyncRequest {
            project_id: self.project_id.clone(),
            dataset_epoch,
            caller_user_id: caller_user_id.to_string(),
            room_id: room_id.to_string(),
            cursor,
            limit,
        });
        request
            .metadata_mut()
            .insert(MIRROR_CREDENTIAL_HEADER, credential);
        request.set_timeout(timeout);

        let mut client = self.chat_client.clone();
        match tokio::time::timeout(timeout, client.read_room_sync(request)).await {
            Ok(Ok(response)) => Ok(response.into_inner()),
            Ok(Err(_)) => Err(LocalRoomSyncError::Rejected),
            Err(_) => Err(LocalRoomSyncError::TimedOut),
        }
    }

    /// Request shutdown and wait for the writer thread to close.
    ///
    /// Call only after ingress has stopped and all required queued operations
    /// have completed. Other cloned handles will observe `Unavailable` after
    /// this begins.
    pub async fn shutdown(&self) -> Result<CloseReport, LocalAuthorityOpenError> {
        self.journal
            .clone()
            .shutdown()
            .await
            .map_err(LocalAuthorityOpenError::from_local_journal)
    }

    /// Admit one ROOM message after the router has confirmed point-in-time
    /// live membership for the exact authenticated tenant identity.
    pub async fn admit_room(
        &self,
        sender_id: &str,
        room_id: &str,
        client_message_id: Uuid,
        content: String,
    ) -> Result<AdmitOutcome, LocalDirectAdmissionError> {
        if !self.is_healthy() {
            return Err(LocalDirectAdmissionError::Fenced);
        }

        self.journal
            .admit(AdmissionRequest {
                project_id: self.project_id.clone(),
                sender_id: sender_id.to_string(),
                destination_id: room_id.to_string(),
                kind: KIND_ROOM,
                client_message_id: *client_message_id.as_bytes(),
                tick_100ns: 0,
                received_at_ms: now_ms(),
                content: content.into_bytes(),
                payload_fingerprint: None,
            })
            .await
            .map_err(LocalDirectAdmissionError::Journal)
    }

    /// Wait for the exact journal row to reach persisted (2) or published (3).
    ///
    /// `expected` is the exact admission binding returned by `admit`. The
    /// sequence, server UUID, fingerprint, canonical timestamp and stream
    /// sequence must all match; any mismatch fences the authority and never
    /// produces a `Persisted` acknowledgement. Each read is bounded by the
    /// caller's deadline, independent of the adapter's longer command budget.
    pub async fn wait_for_persisted(
        &self,
        expected: &Admission,
        timeout: Duration,
    ) -> LocalSettleOutcome {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let healthy = self.is_healthy();

            let now = tokio::time::Instant::now();
            if now >= deadline {
                return LocalSettleOutcome::Deferred;
            }

            // The adapter's per-command deadline is much larger than the
            // legacy ack budget, so bound each read at the session deadline.
            let read = tokio::time::timeout_at(
                deadline,
                self.journal.lookup_admission(expected.admission_seq),
            )
            .await;

            match read {
                Err(_) => return LocalSettleOutcome::Deferred,
                Ok(Ok(Some(lookup))) => {
                    if lookup.admission_seq != expected.admission_seq
                        || lookup.server_message_id != expected.server_message_id
                        || lookup.payload_fingerprint != expected.payload_fingerprint
                        || lookup.canonical_timestamp_ms != expected.canonical_timestamp_ms
                        || lookup.stream_seq != expected.stream_seq
                    {
                        self.fail_closed("local journal binding mismatch");
                        return LocalSettleOutcome::Mismatch;
                    }

                    match lookup.status {
                        STATE_PERSISTED | STATE_PUBLISHED => return LocalSettleOutcome::Persisted,
                        STATE_QUARANTINED => return LocalSettleOutcome::Quarantined,
                        _ => {}
                    }
                }
                // Missing/not-yet-visible or transient read failure: keep the
                // bounded waiter alive. The admission itself is unchanged.
                Ok(Ok(None)) | Ok(Err(_)) => {}
            }

            // A fenced authority cannot make more progress on this row. One
            // exact-state read above still allows an already-persisted row to
            // be acknowledged honestly.
            if !healthy {
                return LocalSettleOutcome::Deferred;
            }

            let now = tokio::time::Instant::now();
            if now >= deadline {
                return LocalSettleOutcome::Deferred;
            }
            let remaining = deadline
                .checked_duration_since(now)
                .unwrap_or(Duration::ZERO);
            tokio::time::sleep(remaining.min(LOCAL_SETTLE_POLL_INTERVAL)).await;
        }
    }
}

/// Gateway-side admission failure. A fenced authority is never retried
/// against the remote minter.
#[derive(Debug)]
pub enum LocalDirectAdmissionError {
    Fenced,
    Journal(LocalJournalError),
}

impl std::fmt::Display for LocalDirectAdmissionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fenced => formatter.write_str("local authority is fenced"),
            Self::Journal(error) => write!(formatter, "local journal: {error}"),
        }
    }
}

impl std::error::Error for LocalDirectAdmissionError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalSettleOutcome {
    /// Journal state 2 or 3: the legacy `Persisted` acknowledgement is honest.
    Persisted,
    /// Journal state 4: retained but blocked, not a completed write.
    Quarantined,
    /// The bounded waiter expired. The admission is still committed and may
    /// later be advanced by redrive; the client may retry the same key.
    Deferred,
    /// The journal row no longer matches the exact admission binding. The
    /// authority is fenced; no `Persisted` acknowledgement is emitted.
    Mismatch,
}

/// Confirm the enrolled mirror authority and open the existing journal.
///
/// Order is mandatory: authenticated readiness first, existing-journal open
/// second. A failed readiness check must not open the journal and must not
/// leave the gateway free to fall back to the old remote mint for this project.
pub async fn activate(
    startup: &LocalAuthorityStartup,
    chat_client: &ChatClient,
) -> Result<LocalDirectAuthority, LocalAuthorityActivationError> {
    let project_id = startup
        .project_id()
        .ok_or(LocalAuthorityActivationError::NotConfigured)?;
    let dataset_epoch = startup
        .dataset_epoch()
        .ok_or(LocalAuthorityActivationError::NotConfigured)?;
    let mirror = startup
        .mirror_authority()
        .ok_or(LocalAuthorityActivationError::NotConfigured)?;

    let credential: tonic::metadata::MetadataValue<tonic::metadata::Ascii> = mirror
        .credential()
        .parse()
        .map_err(|_| LocalAuthorityActivationError::InvalidCredential)?;
    let mut request = tonic::Request::new(CheckMirrorAuthorityRequest {
        project_id: project_id.to_string(),
    });
    request
        .metadata_mut()
        .insert(MIRROR_CREDENTIAL_HEADER, credential);
    request.set_timeout(READINESS_TIMEOUT);

    let mut client = chat_client.clone();
    let response =
        match tokio::time::timeout(READINESS_TIMEOUT, client.check_mirror_authority(request)).await
        {
            Ok(Ok(response)) => response.into_inner(),
            Ok(Err(_)) => return Err(LocalAuthorityActivationError::ReadinessRejected),
            Err(_) => return Err(LocalAuthorityActivationError::ReadinessTimedOut),
        };

    if response.project_id != project_id {
        return Err(LocalAuthorityActivationError::ReadinessMismatch);
    }

    // Only now touch the journal, and only through open_existing.
    let runtime = startup
        .open_standby()
        .await
        .map_err(LocalAuthorityActivationError::Open)?
        .ok_or(LocalAuthorityActivationError::NotConfigured)?;

    Ok(LocalDirectAuthority {
        project_id: project_id.to_string(),
        dataset_epoch,
        journal: runtime.into_journal(),
        mirror,
        chat_client: chat_client.clone(),
        failed: AtomicBool::new(false),
        diagnostic: OnceLock::new(),
    })
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// Bounded direct catch-up failure. Stable codes are sent to the client; no
/// cursor is advanced on any failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalDirectSyncError {
    InvalidEpoch,
    InvalidCredential,
    Rejected,
    TimedOut,
}

impl LocalDirectSyncError {
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::InvalidEpoch => "direct_sync_invalid_epoch",
            Self::InvalidCredential => "direct_sync_credential",
            Self::Rejected => "direct_sync_unavailable",
            Self::TimedOut => "direct_sync_timeout",
        }
    }
}

/// Bounded room catch-up failure. Stable codes distinguish denial from
/// retryable transport/authority failures; no cursor advances on error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalRoomSyncError {
    InvalidEpoch,
    InvalidCredential,
    Rejected,
    TimedOut,
}

impl LocalRoomSyncError {
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::InvalidEpoch => "room_sync_invalid_epoch",
            Self::InvalidCredential => "room_sync_credential",
            Self::Rejected => "room_sync_unavailable",
            Self::TimedOut => "room_sync_timeout",
        }
    }
}

/// Startup activation failure. No project, path, credential or gRPC status
/// text is retained, so logging it cannot expose authority secrets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LocalAuthorityActivationError {
    #[error("local authority activation requires the synthetic/disposable configuration")]
    NotConfigured,
    #[error("local authority mirror credential is not a valid metadata value")]
    InvalidCredential,
    #[error("chat-service did not confirm the mirror authority")]
    ReadinessRejected,
    #[error("chat-service mirror authority readiness timed out")]
    ReadinessTimedOut,
    #[error("chat-service confirmed a different authority project")]
    ReadinessMismatch,
    #[error("configured local authority journal could not be opened: {0}")]
    Open(LocalAuthorityOpenError),
}

/// Open/shutdown failure summary. Values and inner errors are not retained, so
/// a startup log cannot expose a path, credential or SQLite detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LocalAuthorityOpenError {
    #[error("configured local authority is not initialized")]
    NotInitialized,
    #[error("configured local authority belongs to a different authority id")]
    AuthorityMismatch,
    #[error("configured local authority belongs to a different dataset epoch")]
    DatasetMismatch,
    #[error("configured local authority has an incompatible schema")]
    SchemaMismatch,
    #[error("configured local authority is busy")]
    Busy,
    #[error("configured local authority configuration is invalid")]
    InvalidConfig,
    #[error("configured local authority is unavailable")]
    Unavailable,
    #[error("configured local authority operation timed out")]
    TimedOut,
    #[error("configured local authority rejected the request")]
    Rejected,
}

impl LocalAuthorityOpenError {
    /// Stable reason for logs; no inner message is included.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotInitialized => "not_initialized",
            Self::AuthorityMismatch => "authority_mismatch",
            Self::DatasetMismatch => "dataset_mismatch",
            Self::SchemaMismatch => "schema_mismatch",
            Self::Busy => "busy",
            Self::InvalidConfig => "invalid_config",
            Self::Unavailable => "unavailable",
            Self::TimedOut => "timed_out",
            Self::Rejected => "rejected",
        }
    }

    fn from_local_journal(error: LocalJournalError) -> Self {
        match error {
            LocalJournalError::Busy => Self::Busy,
            LocalJournalError::Unavailable => Self::Unavailable,
            LocalJournalError::TimedOut => Self::TimedOut,
            LocalJournalError::Full => Self::Unavailable,
            LocalJournalError::InvalidInput(_) => Self::InvalidConfig,
            LocalJournalError::Journal(error) => match error {
                JournalError::NotInitialized(_) => Self::NotInitialized,
                JournalError::AlreadyInitialized(_) => Self::Rejected,
                JournalError::AuthorityMismatch => Self::AuthorityMismatch,
                JournalError::DatasetMismatch => Self::DatasetMismatch,
                JournalError::SchemaMismatch(_) => Self::SchemaMismatch,
                JournalError::InvalidConfig(_) => Self::InvalidConfig,
                JournalError::AuthorityBusy => Self::Busy,
                _ => Self::Rejected,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LocalAuthorityConfigError {
    #[error("local authority mode must be 'disabled' or 'synthetic-disposable'")]
    InvalidMode,
    #[error("missing local authority setting: {0}")]
    Missing(&'static str),
    #[error("local authority setting is empty: {0}")]
    Empty(&'static str),
    #[error("local authority project is not a valid identifier")]
    InvalidProject,
    #[error("local authority journal path must be absolute")]
    JournalPathNotAbsolute,
    #[error("local authority journal path does not exist; refusing to create it")]
    JournalPathMissing,
    #[error("local authority journal path must be a regular file")]
    JournalPathNotRegularFile,
    #[error("local authority journal path must not be a symlink")]
    JournalPathSymlink,
    #[error("local authority journal path is not accessible")]
    JournalPathUnavailable,
    #[error("local authority id must be exactly 32 hexadecimal characters")]
    InvalidAuthorityId,
    #[error("local authority id must not be all zero")]
    ZeroAuthorityId,
    #[error("local authority dataset epoch must be a positive integer")]
    InvalidDatasetEpoch,
    #[error("local authority setting is not a valid number: {0}")]
    InvalidNumber(&'static str),
    #[error("local authority command capacity is out of range")]
    InvalidCommandCapacity,
    #[error("local authority finite storage/identity limits are invalid")]
    InvalidLimits,
    #[error("local authority mirror address must be an http(s) URL without credentials")]
    InvalidMirrorAddress,
    #[error("local authority mirror mode must be 'verify-only'")]
    InvalidMirrorMode,
    #[error("local authority mirror project is not a valid identifier")]
    InvalidMirrorProject,
    #[error("local authority mirror project must exactly match the local project")]
    MirrorProjectMismatch,
    #[error("local authority mirror credential is invalid")]
    InvalidMirrorCredential,
}

fn required(key: &'static str) -> Result<String, LocalAuthorityConfigError> {
    match env::var(key) {
        Ok(value) if value.is_empty() => Err(LocalAuthorityConfigError::Empty(key)),
        Ok(value) => Ok(value),
        Err(env::VarError::NotPresent) | Err(env::VarError::NotUnicode(_)) => {
            Err(LocalAuthorityConfigError::Missing(key))
        }
    }
}

fn optional_u64(key: &'static str, default: u64) -> Result<u64, LocalAuthorityConfigError> {
    match env::var(key) {
        Ok(value) if value.is_empty() => Err(LocalAuthorityConfigError::Empty(key)),
        Ok(value) => value
            .parse::<u64>()
            .map_err(|_| LocalAuthorityConfigError::InvalidNumber(key)),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(env::VarError::NotUnicode(_)) => Err(LocalAuthorityConfigError::InvalidNumber(key)),
    }
}

fn optional_command_capacity() -> Result<usize, LocalAuthorityConfigError> {
    let capacity = match env::var(COMMAND_CAPACITY_ENV) {
        Ok(value) if value.is_empty() => {
            return Err(LocalAuthorityConfigError::Empty(COMMAND_CAPACITY_ENV));
        }
        Ok(value) => value
            .parse::<usize>()
            .map_err(|_| LocalAuthorityConfigError::InvalidCommandCapacity)?,
        Err(env::VarError::NotPresent) => DEFAULT_COMMAND_CAPACITY,
        Err(env::VarError::NotUnicode(_)) => {
            return Err(LocalAuthorityConfigError::InvalidCommandCapacity);
        }
    };

    if capacity == 0 || capacity > MAX_COMMAND_CAPACITY {
        return Err(LocalAuthorityConfigError::InvalidCommandCapacity);
    }
    Ok(capacity)
}

fn verify_existing_journal_path(path: &Path) -> Result<(), LocalAuthorityConfigError> {
    let metadata = fs::symlink_metadata(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => LocalAuthorityConfigError::JournalPathMissing,
        _ => LocalAuthorityConfigError::JournalPathUnavailable,
    })?;

    if metadata.file_type().is_symlink() {
        return Err(LocalAuthorityConfigError::JournalPathSymlink);
    }
    if !metadata.is_file() {
        return Err(LocalAuthorityConfigError::JournalPathNotRegularFile);
    }
    Ok(())
}

fn parse_authority_id(raw: &str) -> Result<[u8; 16], LocalAuthorityConfigError> {
    if raw.len() != 32 || !raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(LocalAuthorityConfigError::InvalidAuthorityId);
    }

    let mut authority_id = [0u8; 16];
    for (index, chunk) in raw.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let text = std::str::from_utf8(chunk)
            .map_err(|_| LocalAuthorityConfigError::InvalidAuthorityId)?;
        authority_id[index] = u8::from_str_radix(text, 16)
            .map_err(|_| LocalAuthorityConfigError::InvalidAuthorityId)?;
    }

    if authority_id == [0u8; 16] {
        return Err(LocalAuthorityConfigError::ZeroAuthorityId);
    }
    Ok(authority_id)
}

fn parse_dataset_epoch(raw: &str) -> Result<u64, LocalAuthorityConfigError> {
    let epoch = raw
        .parse::<u64>()
        .map_err(|_| LocalAuthorityConfigError::InvalidDatasetEpoch)?;
    if epoch == 0 {
        return Err(LocalAuthorityConfigError::InvalidDatasetEpoch);
    }
    Ok(epoch)
}

fn verify_mirror_endpoint(endpoint: &str) -> Result<(), LocalAuthorityConfigError> {
    if endpoint.len() > MAX_MIRROR_ADDR_LEN {
        return Err(LocalAuthorityConfigError::InvalidMirrorAddress);
    }

    let url =
        url::Url::parse(endpoint).map_err(|_| LocalAuthorityConfigError::InvalidMirrorAddress)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(LocalAuthorityConfigError::InvalidMirrorAddress);
    }
    Ok(())
}

fn verify_mirror_credential(credential: &str) -> Result<(), LocalAuthorityConfigError> {
    if credential.len() > MAX_MIRROR_SECRET_LEN
        || !credential.is_ascii()
        || credential.chars().any(char::is_control)
    {
        return Err(LocalAuthorityConfigError::InvalidMirrorCredential);
    }
    Ok(())
}
