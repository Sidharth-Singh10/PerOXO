use crate::actors::message_router::RouterMessage;
use crate::actors::user_session::acceptance::SessionCapabilities;
use crate::actors::user_session::identity::{
    ClaimError, ClaimKey, ClaimOutcome, ClaimedIdentity, IdentityClaimer,
};
use crate::actors::user_session::local_authority::{
    LocalDirectAdmissionError, LocalDirectAuthority, LocalSettleOutcome,
};
use crate::chat::{ChatMessage, LocalPersistenceState};
use crate::local_journal::{JournalError, LocalJournalError};
use crate::metrics::Metrics;
use crate::tenant::TenantUserId;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Semaphore, mpsc, oneshot};
use tracing::{debug, error};
use uuid::Uuid;

const PERSIST_ACK_TIMEOUT: Duration = Duration::from_secs(20);

/// Bound the local admission round trip so a stalled writer cannot hold a
/// session frame forever. A timeout is retryable uncertainty, not a rejected
/// commit; the client retries the same `client_message_id`.
const LOCAL_ADMIT_TIMEOUT: Duration = Duration::from_secs(5);

/// At most this many persistence acknowledgements may be outstanding per
/// session. Beyond this the message is still routed/persisted, but the ack is
/// completed immediately as retryable instead of spawning an unbounded waiter.
pub const MAX_PENDING_ACKS_PER_SESSION: usize = 8;

/// The concrete per-session messaging plumbing. Passing this instead of four
/// separate arguments keeps the dispatcher signatures small and makes the
/// ownership of the claimer and the ack budget explicit.
#[derive(Clone, Copy)]
pub struct SessionMessagingContext<'a> {
    pub tenant_user_id: &'a TenantUserId,
    pub router_sender: &'a mpsc::Sender<RouterMessage>,
    pub ack_sender: &'a mpsc::Sender<ChatMessage>,
    identity_claimer: &'a Arc<dyn IdentityClaimer>,
    pub ack_gate: &'a Arc<Semaphore>,
    capabilities: SessionCapabilities,
    local_authority: Option<&'a Arc<LocalDirectAuthority>>,
}

impl<'a> SessionMessagingContext<'a> {
    #[cfg(test)]
    pub fn new(
        tenant_user_id: &'a TenantUserId,
        router_sender: &'a mpsc::Sender<RouterMessage>,
        ack_sender: &'a mpsc::Sender<ChatMessage>,
        identity_claimer: &'a Arc<dyn IdentityClaimer>,
        ack_gate: &'a Arc<Semaphore>,
    ) -> Self {
        Self::with_local_authority(
            tenant_user_id,
            router_sender,
            ack_sender,
            identity_claimer,
            ack_gate,
            None,
        )
    }

    #[cfg(test)]
    pub fn with_local_authority(
        tenant_user_id: &'a TenantUserId,
        router_sender: &'a mpsc::Sender<RouterMessage>,
        ack_sender: &'a mpsc::Sender<ChatMessage>,
        identity_claimer: &'a Arc<dyn IdentityClaimer>,
        ack_gate: &'a Arc<Semaphore>,
        local_authority: Option<&'a Arc<LocalDirectAuthority>>,
    ) -> Self {
        Self::with_capabilities(
            tenant_user_id,
            router_sender,
            ack_sender,
            identity_claimer,
            ack_gate,
            local_authority,
            SessionCapabilities::legacy(),
        )
    }

    pub fn with_capabilities(
        tenant_user_id: &'a TenantUserId,
        router_sender: &'a mpsc::Sender<RouterMessage>,
        ack_sender: &'a mpsc::Sender<ChatMessage>,
        identity_claimer: &'a Arc<dyn IdentityClaimer>,
        ack_gate: &'a Arc<Semaphore>,
        local_authority: Option<&'a Arc<LocalDirectAuthority>>,
        capabilities: SessionCapabilities,
    ) -> Self {
        Self {
            tenant_user_id,
            router_sender,
            ack_sender,
            identity_claimer,
            ack_gate,
            capabilities,
            local_authority,
        }
    }

    pub const fn capabilities(&self) -> SessionCapabilities {
        self.capabilities
    }

    /// The process-scoped local authority applies only to its exact project.
    pub fn local_authority_for_project(
        &self,
        project_id: &str,
    ) -> Option<&'a Arc<LocalDirectAuthority>> {
        self.local_authority
            .filter(|authority| authority.project_id() == project_id)
    }

    /// Claim-before-live through the injected transport. No live delivery or
    /// router work may happen until this succeeds.
    ///
    /// A future local authority must not be squeezed into `ClaimOutcome`:
    /// its `AdmitOutcome` carries sequences, and the existing scheduler still
    /// writes before the verify-only mirror. Its distinct replacement for this
    /// method must be wired together with the writer/mirror/persistence path.
    pub async fn claim(&self, key: ClaimKey, content: String) -> Result<ClaimOutcome, ClaimError> {
        self.identity_claimer.claim(key, content).await
    }
}

/// A read receipt is only acknowledged after validation and the durable
/// write, so it gets its own budget rather than the message-ack one.
#[cfg(feature = "persistence")]
const READ_RECEIPT_TIMEOUT: Duration = Duration::from_secs(10);

/// Local DIRECT thin slice: admit through the journal, fan out live only for a
/// fresh accepted record, then let a bounded waiter map exact journal state
/// 2/3 to the legacy `Persisted` acknowledgement.
pub async fn handle_local_direct_message(
    local: Arc<LocalDirectAuthority>,
    to: TenantUserId,
    content: String,
    client_message_id: Uuid,
    context: SessionMessagingContext<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    Metrics::websocket_message_received();
    let sender = context.tenant_user_id.clone();

    let outcome = match tokio::time::timeout(
        LOCAL_ADMIT_TIMEOUT,
        local.admit_direct(
            &sender.user_id,
            &to.user_id,
            client_message_id,
            content.clone(),
        ),
    )
    .await
    {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => {
            Metrics::websocket_message_dropped("local_admission_failed");
            let (reason, retryable) = local_admission_error(&error);
            let _ = context
                .ack_sender
                .send(ChatMessage::failed_message_ack(
                    client_message_id,
                    Uuid::nil(),
                    0,
                    reason,
                    retryable,
                    error_is_conflict(&error).then(|| reason.to_string()),
                ))
                .await;
            return Ok(());
        }
        Err(_) => {
            // The writer may still commit. The same client key resolves the
            // exact canonical identity on retry; no different id is minted.
            let _ = context
                .ack_sender
                .send(ChatMessage::failed_message_ack(
                    client_message_id,
                    Uuid::nil(),
                    0,
                    "Local admission deferred; retry with the same client_message_id",
                    true,
                    None,
                ))
                .await;
            return Ok(());
        }
    };

    let (admission, deduplicated) = match outcome {
        crate::local_journal::AdmitOutcome::Accepted(admission) => (admission, false),
        crate::local_journal::AdmitOutcome::Duplicate(admission) => (admission, true),
    };

    let identity = ClaimedIdentity {
        message_id: Uuid::from_bytes(admission.server_message_id),
        timestamp: admission.canonical_timestamp_ms,
    };

    emit_locally_accepted(&context, client_message_id, identity, deduplicated);

    // A duplicate resolves the same identity and must not emit a second live
    // copy. Only a fresh committed append is eligible for best-effort live.
    if !deduplicated {
        let live = RouterMessage::SendDirectMessageLive {
            from: sender,
            to: to.clone(),
            content,
            message_id: identity.message_id,
            created_at: identity.timestamp,
            queued_at: std::time::Instant::now(),
        };
        if context.router_sender.try_send(live).is_err() {
            Metrics::websocket_message_dropped("local_live_router_full");
            debug!("Local live fanout not enqueued");
        }
    }

    let ack_permit = match context.ack_gate.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            let _ = context
                .ack_sender
                .send(ChatMessage::failed_message_ack(
                    client_message_id,
                    identity.message_id,
                    identity.timestamp,
                    "Local message is deferred; retry with the same client_message_id",
                    true,
                    None,
                ))
                .await;
            return Ok(());
        }
    };

    let ack_sender = context.ack_sender.clone();
    let capabilities = context.capabilities();
    // No `wal_events_v1` negotiation exists yet, so no `LocallyAccepted`
    // event is emitted. The only wire outcome is the legacy acknowledgement,
    // which is `Persisted` only for exact journal state 2/3.
    tokio::spawn(async move {
        let _ack_permit = ack_permit;
        let settle = local
            .wait_for_persisted(&admission, PERSIST_ACK_TIMEOUT)
            .await;
        let ack = match settle {
            LocalSettleOutcome::Persisted => capabilities.message_ack(
                client_message_id,
                identity.message_id,
                identity.timestamp,
                crate::chat::MessageStatus::Persisted,
                deduplicated,
                false,
                None,
            ),
            LocalSettleOutcome::Quarantined => ChatMessage::failed_message_ack(
                client_message_id,
                identity.message_id,
                identity.timestamp,
                "Local message is quarantined",
                false,
                None,
            ),
            LocalSettleOutcome::Deferred => {
                // Committed and retained; only the legacy durable confirmation
                // is late. Never report the admission as rejected.
                ChatMessage::failed_message_ack(
                    client_message_id,
                    identity.message_id,
                    identity.timestamp,
                    "Local message is deferred; retry with the same client_message_id",
                    true,
                    None,
                )
            }
            LocalSettleOutcome::Mismatch => ChatMessage::failed_message_ack(
                client_message_id,
                identity.message_id,
                identity.timestamp,
                "Local authority binding mismatch; operator intervention required",
                false,
                None,
            ),
        };
        let _ = ack_sender.send(ack).await;
    });

    Ok(())
}

pub async fn handle_local_room_message(
    local: Arc<LocalDirectAuthority>,
    room_id: String,
    from: TenantUserId,
    content: String,
    client_message_id: Uuid,
    context: SessionMessagingContext<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    Metrics::websocket_message_received();
    let sender = context.tenant_user_id.clone();

    if from != sender {
        let _ = context
            .ack_sender
            .send(ChatMessage::failed_message_ack(
                client_message_id,
                Uuid::nil(),
                0,
                "User ID mismatch",
                false,
                None,
            ))
            .await;
        return Ok(());
    }

    let outcome = match tokio::time::timeout(
        LOCAL_ADMIT_TIMEOUT,
        local.admit_room(
            &sender.user_id,
            &room_id,
            client_message_id,
            content.clone(),
        ),
    )
    .await
    {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => {
            Metrics::websocket_message_dropped("local_room_admission_failed");
            let (reason, retryable) = local_admission_error(&error);
            let _ = context
                .ack_sender
                .send(ChatMessage::failed_message_ack(
                    client_message_id,
                    Uuid::nil(),
                    0,
                    reason,
                    retryable,
                    error_is_conflict(&error).then(|| reason.to_string()),
                ))
                .await;
            return Ok(());
        }
        Err(_) => {
            // The writer may still commit. The same client key resolves the
            // exact canonical identity on retry; no different id is minted.
            let _ = context
                .ack_sender
                .send(ChatMessage::failed_message_ack(
                    client_message_id,
                    Uuid::nil(),
                    0,
                    "Local room admission deferred; retry with the same client_message_id",
                    true,
                    None,
                ))
                .await;
            return Ok(());
        }
    };

    let (admission, deduplicated) = match outcome {
        crate::local_journal::AdmitOutcome::Accepted(admission) => (admission, false),
        crate::local_journal::AdmitOutcome::Duplicate(admission) => (admission, true),
    };

    let identity = ClaimedIdentity {
        message_id: Uuid::from_bytes(admission.server_message_id),
        timestamp: admission.canonical_timestamp_ms,
    };

    emit_locally_accepted(&context, client_message_id, identity, deduplicated);

    // Only a fresh committed append fans out. The room actor applies the
    // stricter live/open-channel membership check again at dispatch time.
    if !deduplicated {
        let live = RouterMessage::SendCommittedLocalMessage {
            room_id,
            from: sender,
            content,
            message_id: identity.message_id,
            created_at: identity.timestamp,
        };
        if context.router_sender.try_send(live).is_err() {
            Metrics::websocket_message_dropped("local_room_live_router_full");
            debug!("Local room live fanout not enqueued");
        }
    }

    let ack_permit = match context.ack_gate.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            let _ = context
                .ack_sender
                .send(ChatMessage::failed_message_ack(
                    client_message_id,
                    identity.message_id,
                    identity.timestamp,
                    "Local room message is deferred; retry with the same client_message_id",
                    true,
                    None,
                ))
                .await;
            return Ok(());
        }
    };

    let ack_sender = context.ack_sender.clone();
    let capabilities = context.capabilities();
    tokio::spawn(async move {
        let _ack_permit = ack_permit;
        let settle = local
            .wait_for_persisted(&admission, PERSIST_ACK_TIMEOUT)
            .await;
        let ack = match settle {
            LocalSettleOutcome::Persisted => capabilities.message_ack(
                client_message_id,
                identity.message_id,
                identity.timestamp,
                crate::chat::MessageStatus::Persisted,
                deduplicated,
                false,
                None,
            ),
            LocalSettleOutcome::Quarantined => ChatMessage::failed_message_ack(
                client_message_id,
                identity.message_id,
                identity.timestamp,
                "Local room message is quarantined",
                false,
                None,
            ),
            LocalSettleOutcome::Deferred => ChatMessage::failed_message_ack(
                client_message_id,
                identity.message_id,
                identity.timestamp,
                "Local room message is deferred; retry with the same client_message_id",
                true,
                None,
            ),
            LocalSettleOutcome::Mismatch => ChatMessage::failed_message_ack(
                client_message_id,
                identity.message_id,
                identity.timestamp,
                "Local authority binding mismatch; operator intervention required",
                false,
                None,
            ),
        };
        let _ = ack_sender.send(ack).await;
    });

    Ok(())
}

fn emit_locally_accepted(
    context: &SessionMessagingContext<'_>,
    client_message_id: Uuid,
    identity: ClaimedIdentity,
    deduplicated: bool,
) {
    if !context.capabilities().accepts_wal_events_v1() {
        return;
    }

    let event = ChatMessage::LocallyAccepted {
        client_message_id,
        message_id: identity.message_id,
        timestamp: identity.timestamp,
        deduplicated,
        persistence: LocalPersistenceState::Deferred,
    };
    if context.ack_sender.try_send(event).is_err() {
        Metrics::websocket_message_dropped("locally_accepted_queue_full");
    }
}

fn journal_error_is_conflict(error: &LocalJournalError) -> bool {
    matches!(
        error,
        LocalJournalError::Journal(JournalError::Conflict { .. })
    )
}

fn error_is_conflict(error: &LocalDirectAdmissionError) -> bool {
    matches!(error, LocalDirectAdmissionError::Journal(error) if journal_error_is_conflict(error))
}

fn local_admission_error(error: &LocalDirectAdmissionError) -> (&'static str, bool) {
    match error {
        LocalDirectAdmissionError::Fenced => (
            "Local authority is fenced; operator intervention required",
            false,
        ),
        LocalDirectAdmissionError::Journal(error) => {
            if journal_error_is_conflict(error) {
                return ("Identity key already accepted different content", false);
            }
            if error.is_capacity() {
                return ("Local admission capacity is full", true);
            }
            if error.is_retryable() {
                return ("Local admission is temporarily unavailable", true);
            }
            ("Local admission rejected the message", false)
        }
    }
}

pub async fn handle_direct_message(
    to: TenantUserId,
    content: String,
    client_message_id: Uuid,
    identity: ClaimedIdentity,
    deduplicated: bool,
    context: SessionMessagingContext<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    Metrics::websocket_message_received();
    let sender = context.tenant_user_id;

    // Tenant isolation is normally checked before the claim so a rejected
    // recipient never burns an identity. Keep the check here as defence in
    // depth; a claim that already exists still has a canonical id to report.
    if to.project_id != sender.project_id {
        error!("User {} attempted cross-tenant message to {}", sender, to);
        let _ = context
            .ack_sender
            .send(ChatMessage::failed_message_ack(
                client_message_id,
                identity.message_id,
                identity.timestamp,
                "Cross-tenant recipient rejected",
                false,
                None,
            ))
            .await;
        return Ok(());
    }

    let (respond_to, response) = oneshot::channel();

    let router_msg = RouterMessage::SendDirectMessage {
        from: sender.clone(),
        to,
        content,
        message_id: identity.message_id,
        client_message_id,
        created_at: identity.timestamp,
        is_new_identity: !deduplicated,
        // Mailbox-wait start. This is not the canonical message timestamp.
        queued_at: std::time::Instant::now(),
        respond_to: Some(respond_to),
    };

    if context.router_sender.send(router_msg).await.is_err() {
        error!("Failed to send message to router for user {}", sender);
        let _ = context
            .ack_sender
            .send(ChatMessage::failed_message_ack(
                client_message_id,
                identity.message_id,
                identity.timestamp,
                "Router communication failed",
                true,
                None,
            ))
            .await;
        return Err("Router communication failed".into());
    }

    // Bound per-session ack waiters. The router has already accepted the
    // message, so if this session is at its waiter budget we complete the ack
    // as retryable rather than spawning another task. The client retry uses
    // the same client_message_id and resolves to the same identity.
    let ack_permit = match context.ack_gate.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            let _ = context
                .ack_sender
                .send(ChatMessage::failed_message_ack(
                    client_message_id,
                    identity.message_id,
                    identity.timestamp,
                    "Too many pending acknowledgements",
                    true,
                    None,
                ))
                .await;
            return Ok(());
        }
    };

    let ack_sender = context.ack_sender.clone();
    let capabilities = context.capabilities();
    tokio::spawn(async move {
        let _ack_permit = ack_permit;
        match tokio::time::timeout(PERSIST_ACK_TIMEOUT, response).await {
            Ok(Ok(ack_response)) => {
                // The claim is already canonical, so retrying a failed
                // persistence write with the same client id is always safe.
                // MessageAckResponse does not yet carry a retryability flag;
                // treat every persistence failure as retryable and keep
                // durable/offline outcomes non-retryable.
                let retryable = ack_response.retryable;
                let ack_message = capabilities.message_ack(
                    client_message_id,
                    ack_response.message_id,
                    ack_response.timestamp,
                    ack_response.status,
                    deduplicated,
                    retryable,
                    None,
                );

                if let Err(e) = ack_sender.send(ack_message).await {
                    error!("Failed to send acknowledgment message: {}", e);
                }
            }
            Ok(Err(_)) => {
                debug!("Persistence response channel closed before ack");
            }
            Err(_) => {
                error!(
                    "Persistence ack timed out for message {}",
                    identity.message_id
                );
                // The claim already allocated this identity. A persistence
                // timeout is retryable with the same client id, and the
                // canonical id/time must not be replaced by wall-clock time.
                let _ = ack_sender
                    .send(ChatMessage::failed_message_ack(
                        client_message_id,
                        identity.message_id,
                        identity.timestamp,
                        "Persistence timeout",
                        true,
                        None,
                    ))
                    .await;
            }
        }
    });

    debug!("Direct message handled successfully for user {}", sender);
    Ok(())
}
// Add to handlers module in user_session:

/// Reports the durable outcome to the reader. The ack carries the
/// authoritative cursor, so a client can advance its local state even when
/// receipts were coalesced or reordered.
#[cfg(feature = "persistence")]
async fn send_read_ack(
    ack_sender: &mpsc::Sender<ChatMessage>,
    conversation_id: &str,
    through_message_id: Uuid,
    status: crate::chat::ReadReceiptStatus,
) {
    let _ = ack_sender
        .send(ChatMessage::ReadReceiptAck {
            conversation_id: conversation_id.to_string(),
            through_message_id,
            status,
        })
        .await;
}

/// Validates a receipt, then notifies the peer and persists the cursor
/// concurrently.
///
/// Validation is awaited first: an invalid receipt must not reach the peer or
/// the database. After that the two side effects are independent — the
/// notification is queued by the router immediately, while the durable write
/// runs in its own task.
#[cfg(feature = "persistence")]
pub async fn handle_mark_conversation_read(
    user_token: TenantUserId,
    conversation_id: String,
    through_message_id: Uuid,
    router_sender: &mpsc::Sender<RouterMessage>,
    ack_sender: &mpsc::Sender<ChatMessage>,
) -> Result<(), Box<dyn std::error::Error>> {
    let router_sender = router_sender.clone();
    let ack_sender = ack_sender.clone();
    let project_id = user_token.project_id.clone();
    let reader_user_id = user_token.user_id.clone();

    tokio::spawn(async move {
        let (validate_tx, validate_rx) = oneshot::channel();
        let validate_msg = RouterMessage::ValidateReadReceipt {
            project_id: project_id.clone(),
            conversation_id: conversation_id.clone(),
            reader_user_id,
            through_message_id,
            respond_to: validate_tx,
        };

        if router_sender.send(validate_msg).await.is_err() {
            error!("Failed to send read receipt validation to router");
            send_read_ack(
                &ack_sender,
                &conversation_id,
                through_message_id,
                crate::chat::ReadReceiptStatus::Retryable("validation unavailable".to_string()),
            )
            .await;
            return;
        }

        let validated = match tokio::time::timeout(READ_RECEIPT_TIMEOUT, validate_rx).await {
            Ok(Ok(Ok(validated))) => validated,
            Ok(Ok(Err(rejection))) => {
                send_read_ack(
                    &ack_sender,
                    &conversation_id,
                    through_message_id,
                    rejection.status(),
                )
                .await;
                return;
            }
            Ok(Err(_)) => {
                send_read_ack(
                    &ack_sender,
                    &conversation_id,
                    through_message_id,
                    crate::chat::ReadReceiptStatus::Retryable(
                        "validation channel closed".to_string(),
                    ),
                )
                .await;
                return;
            }
            Err(_) => {
                send_read_ack(
                    &ack_sender,
                    &conversation_id,
                    through_message_id,
                    crate::chat::ReadReceiptStatus::Retryable("validation timed out".to_string()),
                )
                .await;
                return;
            }
        };

        // The router derives the notification target from the server-side
        // validation, so the reader cannot address someone else's session.
        let notify_user = TenantUserId::new(project_id, validated.notify_user_id);

        let (commit_tx, commit_rx) = oneshot::channel();
        let commit_msg = RouterMessage::CommitReadReceipt {
            notify_user,
            conversation_id: conversation_id.clone(),
            reader: user_token,
            through_message_id: validated.through_message_id,
            through_timestamp: validated.through_timestamp,
            respond_to: commit_tx,
        };

        if router_sender.send(commit_msg).await.is_err() {
            error!("Failed to send read receipt commit to router");
            send_read_ack(
                &ack_sender,
                &conversation_id,
                through_message_id,
                crate::chat::ReadReceiptStatus::Retryable("commit unavailable".to_string()),
            )
            .await;
            return;
        }

        match tokio::time::timeout(READ_RECEIPT_TIMEOUT, commit_rx).await {
            Ok(Ok(Ok(authoritative_cursor))) => {
                send_read_ack(
                    &ack_sender,
                    &conversation_id,
                    authoritative_cursor,
                    crate::chat::ReadReceiptStatus::Persisted,
                )
                .await;
            }
            Ok(Ok(Err(error))) => {
                send_read_ack(
                    &ack_sender,
                    &conversation_id,
                    through_message_id,
                    error.status(),
                )
                .await;
            }
            Ok(Err(_)) => {
                send_read_ack(
                    &ack_sender,
                    &conversation_id,
                    through_message_id,
                    crate::chat::ReadReceiptStatus::Retryable(
                        "persistence channel closed".to_string(),
                    ),
                )
                .await;
            }
            Err(_) => {
                send_read_ack(
                    &ack_sender,
                    &conversation_id,
                    through_message_id,
                    crate::chat::ReadReceiptStatus::Retryable("persistence timed out".to_string()),
                )
                .await;
            }
        }
    });

    Ok(())
}

pub async fn handle_room_message(
    room_id: String,
    from: TenantUserId,
    content: String,
    client_message_id: uuid::Uuid,
    identity: ClaimedIdentity,
    deduplicated: bool,
    context: SessionMessagingContext<'_>,
) -> Result<(), String> {
    if from != *context.tenant_user_id {
        let _ = context
            .ack_sender
            .send(ChatMessage::failed_message_ack(
                client_message_id,
                identity.message_id,
                identity.timestamp,
                "User ID mismatch",
                false,
                None,
            ))
            .await;
        return Err("User ID mismatch".to_string());
    }

    let (respond_to, response) = oneshot::channel();
    let router_msg = RouterMessage::SendRoomMessage {
        room_id,
        from,
        content,
        message_id: identity.message_id,
        client_message_id,
        created_at: identity.timestamp,
        is_new_identity: !deduplicated,
        // Mailbox-wait start. This is not the canonical message timestamp.
        queued_at: std::time::Instant::now(),
        respond_to: Some(respond_to),
    };

    if context.router_sender.send(router_msg).await.is_err() {
        let _ = context
            .ack_sender
            .send(ChatMessage::failed_message_ack(
                client_message_id,
                identity.message_id,
                identity.timestamp,
                "Failed to send to router",
                true,
                None,
            ))
            .await;
        return Err("Failed to send to router".to_string());
    }

    let ack_permit = match context.ack_gate.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            let _ = context
                .ack_sender
                .send(ChatMessage::failed_message_ack(
                    client_message_id,
                    identity.message_id,
                    identity.timestamp,
                    "Too many pending acknowledgements",
                    true,
                    None,
                ))
                .await;
            return Ok(());
        }
    };

    let ack_sender = context.ack_sender.clone();
    let capabilities = context.capabilities();
    tokio::spawn(async move {
        let _ack_permit = ack_permit;
        match tokio::time::timeout(PERSIST_ACK_TIMEOUT, response).await {
            Ok(Ok(ack_response)) => {
                let retryable = ack_response.retryable;
                let ack_msg = capabilities.message_ack(
                    client_message_id,
                    ack_response.message_id,
                    ack_response.timestamp,
                    ack_response.status,
                    deduplicated,
                    retryable,
                    None,
                );
                let _ = ack_sender.send(ack_msg).await;
            }
            Ok(Err(_)) => {
                debug!("Room persistence response channel closed before ack");
            }
            Err(_) => {
                error!(
                    "Room persistence ack timed out for message {}",
                    identity.message_id
                );
                let _ = ack_sender
                    .send(ChatMessage::failed_message_ack(
                        client_message_id,
                        identity.message_id,
                        identity.timestamp,
                        "Persistence timeout",
                        true,
                        None,
                    ))
                    .await;
            }
        }
    });

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actors::user_session::identity::{ClaimFuture, UnavailableClaimer};
    use crate::chat::{MessageAckResponse, MessageStatus};
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::sync::{Semaphore, mpsc, oneshot};

    fn user(project: &str, id: &str) -> TenantUserId {
        TenantUserId::new(project.to_string(), id.to_string())
    }

    fn identity() -> ClaimedIdentity {
        let message_id = Uuid::now_v1(&[1, 2, 3, 4, 5, 6]);
        let (seconds, nanos) = message_id.get_timestamp().unwrap().to_unix();
        ClaimedIdentity {
            message_id,
            timestamp: seconds as i64 * 1_000 + i64::from(nanos / 1_000_000),
        }
    }

    struct FakeClaimer {
        outcomes: Mutex<VecDeque<Result<ClaimOutcome, ClaimError>>>,
    }

    impl FakeClaimer {
        fn new(outcomes: Vec<Result<ClaimOutcome, ClaimError>>) -> Self {
            Self {
                outcomes: Mutex::new(outcomes.into()),
            }
        }
    }

    impl IdentityClaimer for FakeClaimer {
        fn claim(&self, _key: ClaimKey, _content: String) -> ClaimFuture {
            let outcome = self
                .outcomes
                .lock()
                .expect("fake claimer lock")
                .pop_front()
                .expect("fake claimer outcome");
            Box::pin(async move { outcome })
        }
    }

    fn identity_with_node(node: [u8; 6]) -> ClaimedIdentity {
        let message_id = Uuid::now_v1(&node);
        let (seconds, nanos) = message_id.get_timestamp().unwrap().to_unix();
        ClaimedIdentity {
            message_id,
            timestamp: seconds as i64 * 1_000 + i64::from(nanos / 1_000_000),
        }
    }

    fn context<'a>(
        tenant: &'a TenantUserId,
        router: &'a mpsc::Sender<RouterMessage>,
        ack: &'a mpsc::Sender<ChatMessage>,
        claimer: &'a Arc<dyn IdentityClaimer>,
        gate: &'a Arc<Semaphore>,
    ) -> SessionMessagingContext<'a> {
        SessionMessagingContext::new(tenant, router, ack, claimer, gate)
    }

    #[tokio::test]
    async fn direct_handler_adopts_claimed_identity_and_channel_outcome() {
        let (router_tx, mut router_rx) = mpsc::channel(1);
        let (ack_tx, mut ack_rx) = mpsc::channel(4);
        let gate = Arc::new(Semaphore::new(4));
        let claimer: Arc<dyn IdentityClaimer> = Arc::new(UnavailableClaimer);
        let tenant = user("p", "alice");
        let identity = identity();
        let client_message_id = Uuid::new_v4();

        let router = tokio::spawn(async move {
            match router_rx.recv().await.expect("router message") {
                RouterMessage::SendDirectMessage {
                    from,
                    message_id,
                    client_message_id: sent_client_id,
                    created_at,
                    is_new_identity,
                    respond_to,
                    ..
                } => {
                    assert_eq!(from, tenant);
                    assert_eq!(message_id, identity.message_id);
                    assert_eq!(created_at, identity.timestamp);
                    assert_eq!(sent_client_id, client_message_id);
                    assert!(is_new_identity);
                    respond_to
                        .expect("responder")
                        .send(MessageAckResponse {
                            message_id,
                            timestamp: created_at,
                            status: MessageStatus::Persisted,
                            retryable: false,
                        })
                        .expect("ack sent");
                }
                other => panic!("unexpected router message: {other:?}"),
            }
        });

        let owner = user("p", "alice");
        let ctx = context(&owner, &router_tx, &ack_tx, &claimer, &gate);
        handle_direct_message(
            user("p", "bob"),
            "hello".to_string(),
            client_message_id,
            identity,
            false,
            ctx,
        )
        .await
        .expect("handler");

        let ack = tokio::time::timeout(Duration::from_secs(1), ack_rx.recv())
            .await
            .expect("ack timeout")
            .expect("ack");
        match ack {
            ChatMessage::MessageAck {
                client_message_id: ack_client_id,
                message_id,
                timestamp,
                status: MessageStatus::Persisted,
                deduplicated,
                retryable,
                conflict,
            } => {
                assert_eq!(ack_client_id, client_message_id);
                assert_eq!(message_id, identity.message_id);
                assert_eq!(timestamp, identity.timestamp);
                assert!(!deduplicated);
                assert!(!retryable);
                assert!(conflict.is_none());
            }
            other => panic!("unexpected ack: {other:?}"),
        }

        router.await.expect("router task");
    }

    #[tokio::test]
    async fn persistence_retryable_flag_is_propagated() {
        let (router_tx, mut router_rx) = mpsc::channel(1);
        let (ack_tx, mut ack_rx) = mpsc::channel(4);
        let gate = Arc::new(Semaphore::new(4));
        let claimer: Arc<dyn IdentityClaimer> = Arc::new(UnavailableClaimer);
        let identity = identity();
        let client_message_id = Uuid::new_v4();

        let router = tokio::spawn(async move {
            match router_rx.recv().await.expect("router message") {
                RouterMessage::SendDirectMessage {
                    message_id,
                    created_at,
                    respond_to,
                    ..
                } => {
                    respond_to
                        .expect("responder")
                        .send(MessageAckResponse {
                            message_id,
                            timestamp: created_at,
                            status: MessageStatus::Failed("store unavailable".to_string()),
                            retryable: true,
                        })
                        .expect("ack sent");
                }
                other => panic!("unexpected router message: {other:?}"),
            }
        });

        let tenant = user("p", "alice");
        let ctx = context(&tenant, &router_tx, &ack_tx, &claimer, &gate);
        handle_direct_message(
            user("p", "bob"),
            "hello".to_string(),
            client_message_id,
            identity,
            false,
            ctx,
        )
        .await
        .expect("handler");

        let ack = tokio::time::timeout(Duration::from_secs(1), ack_rx.recv())
            .await
            .expect("ack timeout")
            .expect("ack");
        match ack {
            ChatMessage::MessageAck {
                message_id,
                timestamp,
                status: MessageStatus::Failed(reason),
                retryable,
                ..
            } => {
                assert_eq!(message_id, identity.message_id);
                assert_eq!(timestamp, identity.timestamp);
                assert_eq!(reason, "store unavailable");
                assert!(retryable);
            }
            other => panic!("unexpected ack: {other:?}"),
        }

        router.await.expect("router task");
    }

    #[tokio::test]
    async fn duplicate_claim_keeps_identity_and_marks_deduplicated() {
        let (router_tx, mut router_rx) = mpsc::channel(1);
        let (ack_tx, mut ack_rx) = mpsc::channel(4);
        let gate = Arc::new(Semaphore::new(4));
        let claimer: Arc<dyn IdentityClaimer> = Arc::new(UnavailableClaimer);
        let identity = identity();
        let client_message_id = Uuid::new_v4();

        let router = tokio::spawn(async move {
            match router_rx.recv().await.expect("router message") {
                RouterMessage::SendDirectMessage {
                    message_id,
                    created_at,
                    is_new_identity,
                    respond_to,
                    ..
                } => {
                    assert_eq!(message_id, identity.message_id);
                    assert_eq!(created_at, identity.timestamp);
                    assert!(!is_new_identity);
                    respond_to
                        .expect("responder")
                        .send(MessageAckResponse {
                            message_id,
                            timestamp: created_at,
                            status: MessageStatus::Persisted,
                            retryable: false,
                        })
                        .expect("ack sent");
                }
                other => panic!("unexpected router message: {other:?}"),
            }
        });

        let tenant = user("p", "alice");
        let ctx = context(&tenant, &router_tx, &ack_tx, &claimer, &gate);
        handle_direct_message(
            user("p", "bob"),
            "hello".to_string(),
            client_message_id,
            identity,
            true,
            ctx,
        )
        .await
        .expect("handler");

        let ack = tokio::time::timeout(Duration::from_secs(1), ack_rx.recv())
            .await
            .expect("ack timeout")
            .expect("ack");
        match ack {
            ChatMessage::MessageAck {
                message_id,
                timestamp,
                deduplicated,
                ..
            } => {
                assert_eq!(message_id, identity.message_id);
                assert_eq!(timestamp, identity.timestamp);
                assert!(deduplicated);
            }
            other => panic!("unexpected ack: {other:?}"),
        }

        router.await.expect("router task");
    }

    #[tokio::test]
    async fn room_handler_adopts_claimed_identity_and_channel_outcome() {
        let (router_tx, mut router_rx) = mpsc::channel(1);
        let (ack_tx, mut ack_rx) = mpsc::channel(4);
        let gate = Arc::new(Semaphore::new(4));
        let claimer: Arc<dyn IdentityClaimer> = Arc::new(UnavailableClaimer);
        let identity = identity();
        let client_message_id = Uuid::new_v4();
        let alice = user("p", "alice");

        let router = tokio::spawn(async move {
            match router_rx.recv().await.expect("router message") {
                RouterMessage::SendRoomMessage {
                    message_id,
                    client_message_id: sent_client_id,
                    created_at,
                    is_new_identity,
                    respond_to,
                    ..
                } => {
                    assert_eq!(message_id, identity.message_id);
                    assert_eq!(created_at, identity.timestamp);
                    assert_eq!(sent_client_id, client_message_id);
                    assert!(is_new_identity);
                    respond_to
                        .expect("responder")
                        .send(MessageAckResponse {
                            message_id,
                            timestamp: created_at,
                            status: MessageStatus::Persisted,
                            retryable: false,
                        })
                        .expect("ack sent");
                }
                other => panic!("unexpected router message: {other:?}"),
            }
        });

        let ctx = context(&alice, &router_tx, &ack_tx, &claimer, &gate);
        handle_room_message(
            "room-1".to_string(),
            alice.clone(),
            "hello".to_string(),
            client_message_id,
            identity,
            false,
            ctx,
        )
        .await
        .expect("handler");

        let ack = tokio::time::timeout(Duration::from_secs(1), ack_rx.recv())
            .await
            .expect("ack timeout")
            .expect("ack");
        match ack {
            ChatMessage::MessageAck {
                client_message_id: ack_client_id,
                message_id,
                timestamp,
                status: MessageStatus::Persisted,
                ..
            } => {
                assert_eq!(ack_client_id, client_message_id);
                assert_eq!(message_id, identity.message_id);
                assert_eq!(timestamp, identity.timestamp);
            }
            other => panic!("unexpected ack: {other:?}"),
        }

        router.await.expect("router task");
    }

    #[tokio::test]
    async fn full_ack_gate_completes_immediately_with_canonical_identity() {
        let (router_tx, mut router_rx) = mpsc::channel(1);
        let (ack_tx, mut ack_rx) = mpsc::channel(4);
        let gate = Arc::new(Semaphore::new(1));
        let _held = gate.clone().try_acquire_owned().expect("hold only permit");
        let claimer: Arc<dyn IdentityClaimer> = Arc::new(UnavailableClaimer);
        let identity = identity();
        let client_message_id = Uuid::new_v4();
        let tenant = user("p", "alice");

        let router = tokio::spawn(async move {
            assert!(matches!(
                router_rx.recv().await,
                Some(RouterMessage::SendDirectMessage { .. })
            ));
        });

        let ctx = context(&tenant, &router_tx, &ack_tx, &claimer, &gate);
        handle_direct_message(
            user("p", "bob"),
            "hello".to_string(),
            client_message_id,
            identity,
            false,
            ctx,
        )
        .await
        .expect("handler");

        let ack = tokio::time::timeout(Duration::from_secs(1), ack_rx.recv())
            .await
            .expect("ack timeout")
            .expect("ack");
        match ack {
            ChatMessage::MessageAck {
                message_id,
                timestamp,
                retryable,
                status: MessageStatus::Failed(reason),
                ..
            } => {
                assert_eq!(message_id, identity.message_id);
                assert_eq!(timestamp, identity.timestamp);
                assert!(retryable);
                assert!(reason.contains("pending acknowledgements"));
            }
            other => panic!("unexpected ack: {other:?}"),
        }

        router.await.expect("router task");
    }

    #[tokio::test]
    async fn pipelined_messages_route_before_first_persistence_ack() {
        let (router_tx, mut router_rx) = mpsc::channel(4);
        let (ack_tx, mut ack_rx) = mpsc::channel(4);
        let gate = Arc::new(Semaphore::new(2));

        let first = identity_with_node([1, 2, 3, 4, 5, 6]);
        let second = identity_with_node([9, 8, 7, 6, 5, 4]);
        let claimer: Arc<dyn IdentityClaimer> = Arc::new(FakeClaimer::new(vec![
            Ok(ClaimOutcome::Created(first)),
            Ok(ClaimOutcome::Created(second)),
        ]));

        let (seen_tx, mut seen_rx) = mpsc::channel(2);
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let router = tokio::spawn(async move {
            let mut responders = Vec::new();
            for _ in 0..2 {
                match router_rx.recv().await.expect("router message") {
                    RouterMessage::SendDirectMessage {
                        message_id,
                        created_at,
                        respond_to,
                        ..
                    } => {
                        responders.push((message_id, created_at, respond_to.expect("responder")));
                        seen_tx.send(()).await.expect("seen");
                    }
                    other => panic!("unexpected router message: {other:?}"),
                }
            }

            // Hold both persistence acks until the test has observed both
            // messages routed. The handler must not wait for these.
            let _ = release_rx.await;
            for (message_id, created_at, responder) in responders {
                let _ = responder.send(MessageAckResponse {
                    message_id,
                    timestamp: created_at,
                    status: MessageStatus::Persisted,
                    retryable: false,
                });
            }
        });

        let tenant = user("p", "alice");
        for (identity, client_message_id) in [(first, Uuid::new_v4()), (second, Uuid::new_v4())] {
            let ctx = context(&tenant, &router_tx, &ack_tx, &claimer, &gate);
            let key = ClaimKey::direct("p", "alice", "bob", client_message_id).unwrap();
            let outcome =
                tokio::time::timeout(Duration::from_secs(1), ctx.claim(key, "hello".into()))
                    .await
                    .expect("claim is immediate")
                    .expect("claim outcome");
            assert_eq!(outcome.identity(), identity);

            tokio::time::timeout(
                Duration::from_secs(1),
                handle_direct_message(
                    user("p", "bob"),
                    "hello".to_string(),
                    client_message_id,
                    identity,
                    false,
                    ctx,
                ),
            )
            .await
            .expect("handler returns before persistence ack")
            .expect("handler");
        }

        // Both messages reached the router while both persistence acks were
        // still withheld: no per-session head-of-line wait on the ack.
        seen_rx.recv().await.expect("first routed");
        seen_rx.recv().await.expect("second routed");
        assert!(ack_rx.try_recv().is_err(), "no ack before persistence");

        release_tx.send(()).expect("release acks");
        let mut acknowledged = Vec::new();
        for _ in 0..2 {
            match tokio::time::timeout(Duration::from_secs(1), ack_rx.recv())
                .await
                .expect("ack timeout")
                .expect("ack")
            {
                ChatMessage::MessageAck { message_id, .. } => acknowledged.push(message_id),
                other => panic!("unexpected ack: {other:?}"),
            }
        }
        assert!(acknowledged.contains(&first.message_id));
        assert!(acknowledged.contains(&second.message_id));
        router.await.expect("router task");
    }

    #[tokio::test]
    async fn aborted_ack_forwarder_releases_permit_before_first_poll() {
        let gate = Arc::new(Semaphore::new(1));
        let permit = gate.clone().try_acquire_owned().expect("permit");
        assert_eq!(gate.available_permits(), 0);

        let task = tokio::spawn(async move {
            let _permit = permit;
            std::future::pending::<()>().await;
        });
        task.abort();
        let _ = task.await;
        assert_eq!(gate.available_permits(), 1);
    }
}
