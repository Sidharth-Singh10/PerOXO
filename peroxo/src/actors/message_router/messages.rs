#[cfg(any(feature = "mongo_db", feature = "persistence"))]
use crate::chat::PaginatedMessagesResponse;
use crate::{
    chat::{ChatMessage, MessageAckResponse},
    tenant::TenantUserId,
};

use tokio::sync::{mpsc, oneshot};

#[cfg(feature = "persistence")]
pub type SyncMessagesResult = Result<crate::chat::SyncMessagesPayload, String>;

/// Read-receipt operations share one failure type so the router, session, and
/// persistence layers all report retryability the same way.
#[cfg(feature = "persistence")]
pub type ReadReceiptResult<T> = Result<T, crate::chat::ReadReceiptError>;

#[derive(Debug)]
pub enum RouterMessage {
    RegisterUser {
        tenant_user_id: TenantUserId,
        sender: tokio::sync::mpsc::Sender<ChatMessage>,
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    UnregisterUser {
        tenant_user_id: TenantUserId,
    },
    SendDirectMessage {
        from: TenantUserId,
        to: TenantUserId,
        content: String,
        /// Server-issued timeuuid for storage ordering.
        message_id: uuid::Uuid,
        /// Client idempotency key, preserved across retries.
        client_message_id: uuid::Uuid,
        /// Canonical claim timestamp for the live copy, the stored row, and
        /// the ack.
        created_at: i64,
        /// True when the claim created a new identity. A duplicate claim still
        /// persists and may still deliver live; this is not exactly-once.
        is_new_identity: bool,
        /// Set by the session immediately before the router send. Used to
        /// observe router-queue wait without carrying a clock read in the
        /// actor.
        queued_at: std::time::Instant,
        respond_to: Option<oneshot::Sender<MessageAckResponse>>,
    },
    /// Best-effort live fanout for an already committed local admission.
    /// This variant must never submit legacy scheduler persistence.
    SendDirectMessageLive {
        from: TenantUserId,
        to: TenantUserId,
        content: String,
        message_id: uuid::Uuid,
        created_at: i64,
        queued_at: std::time::Instant,
    },
    /// Bounded, read-only authorization for a LOCAL room admission. The
    /// router resolves the tenant-namespaced room and forwards to its live
    /// membership map. A missing room, full mailbox or timeout is denial.
    AuthorizeLocalRoomAdmission {
        room_id: String,
        tenant_user_id: TenantUserId,
        respond_to: oneshot::Sender<bool>,
    },
    /// Best-effort live fanout for a room message already committed by the
    /// local journal. The room actor rechecks open membership and must not
    /// submit legacy scheduler persistence.
    SendCommittedLocalMessage {
        room_id: String,
        from: TenantUserId,
        content: String,
        message_id: uuid::Uuid,
        created_at: i64,
    },
    GetOnlineUsers {
        respond_to: oneshot::Sender<Vec<TenantUserId>>,
    },
    #[cfg(any(feature = "mongo_db", feature = "persistence"))]
    GetPaginatedMessages {
        project_id: String,
        caller_user_id: String,
        message_id: Option<uuid::Uuid>,
        conversation_id: String,
        respond_to: oneshot::Sender<Result<PaginatedMessagesResponse, String>>,
    },
    JoinRoom {
        tenant_user_id: TenantUserId,
        room_id: String,
        sender: mpsc::Sender<ChatMessage>,
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    LeaveRoom {
        tenant_user_id: TenantUserId,
        room_id: String,
    },
    SendRoomMessage {
        room_id: String,
        from: TenantUserId,
        content: String,
        /// Server-issued timeuuid for storage ordering.
        message_id: uuid::Uuid,
        /// Client idempotency key, preserved across retries.
        client_message_id: uuid::Uuid,
        /// Canonical claim timestamp for the live copy, the stored row, and
        /// the ack.
        created_at: i64,
        /// True when the claim created a new identity. A duplicate claim still
        /// persists and may still deliver live; this is not exactly-once.
        is_new_identity: bool,
        /// Set by the session immediately before the router send. Used to
        /// observe router-queue wait without carrying a clock read in the
        /// actor.
        queued_at: std::time::Instant,
        respond_to: Option<oneshot::Sender<MessageAckResponse>>,
    },
    GetRoomMembers {
        room_id: String,
        respond_to: oneshot::Sender<Option<Vec<TenantUserId>>>,
    },

    #[cfg(feature = "persistence")]
    SyncMessages {
        project_id: String,
        caller_user_id: String,
        conversation_id: String,
        message_id: uuid::Uuid,
        respond_to: oneshot::Sender<SyncMessagesResult>,
    },

    // Read receipt path. Validation is a separate round trip on purpose: no
    // notification and no write may happen until the receipt is known good.
    #[cfg(feature = "persistence")]
    ValidateReadReceipt {
        project_id: String,
        conversation_id: String,
        reader_user_id: String,
        through_message_id: uuid::Uuid,
        respond_to: oneshot::Sender<ReadReceiptResult<crate::chat::ValidatedReadReceipt>>,
    },
    #[cfg(feature = "persistence")]
    CommitReadReceipt {
        /// The other participant: the only user notified about the read.
        notify_user: TenantUserId,
        conversation_id: String,
        reader: TenantUserId,
        through_message_id: uuid::Uuid,
        through_timestamp: i64,
        respond_to: oneshot::Sender<ReadReceiptResult<uuid::Uuid>>,
    },
}

impl RouterMessage {
    /// Router-queue wait for message-bearing variants. The session stamps
    /// `queued_at` immediately before sending; the router observes the wait
    /// when it dequeues, never inside the actor work itself.
    pub(crate) fn queue_wait(&self) -> Option<(crate::metrics::RoutingKind, std::time::Instant)> {
        match self {
            Self::SendDirectMessage { queued_at, .. } => {
                Some((crate::metrics::RoutingKind::Direct, *queued_at))
            }
            Self::SendDirectMessageLive { queued_at, .. } => {
                Some((crate::metrics::RoutingKind::Direct, *queued_at))
            }
            Self::SendRoomMessage { queued_at, .. } => {
                Some((crate::metrics::RoutingKind::Room, *queued_at))
            }
            _ => None,
        }
    }
}

/// Owned direct-message route payload. The router builds it once from the
/// inbound `RouterMessage`; the handler does not take a long argument list.
pub(crate) struct DirectMessageEnvelope {
    pub from: TenantUserId,
    pub to: TenantUserId,
    pub content: String,
    pub message_id: uuid::Uuid,
    pub client_message_id: uuid::Uuid,
    pub created_at: i64,
    pub respond_to: Option<oneshot::Sender<MessageAckResponse>>,
}

/// Owned room-message route payload.
pub(crate) struct RoomMessageEnvelope {
    pub room_id: String,
    pub from: TenantUserId,
    pub content: String,
    pub message_id: uuid::Uuid,
    pub client_message_id: uuid::Uuid,
    pub created_at: i64,
    pub respond_to: Option<oneshot::Sender<MessageAckResponse>>,
}
