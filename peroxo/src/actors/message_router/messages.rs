#[cfg(any(feature = "mongo_db", feature = "persistence"))]
use crate::chat::PaginatedMessagesResponse;
use crate::{
    chat::{ChatMessage, MessageAckResponse},
    tenant::TenantUserId,
};

use tokio::sync::{mpsc, oneshot};

#[cfg(feature = "persistence")]
pub type SyncMessagesResult = Result<
    (
        Vec<crate::chat::ResponseDirectMessage>,
        Vec<crate::chat::ConversationReadCursor>,
    ),
    String,
>;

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
        message_id: uuid::Uuid,
        respond_to: Option<oneshot::Sender<MessageAckResponse>>,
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
        message_id: uuid::Uuid,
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
