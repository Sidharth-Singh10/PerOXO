use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::tenant::TenantUserId;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ChatMessage {
    // client to server (naming from client POV, can be improved)
    SendDirectMessage {
        /// Accepted for backwards compatibility and ignored. The server
        /// resolves the conversation from the authenticated sender and `to`,
        /// so a client cannot address a thread it is not part of.
        conversation_id: String,
        to: TenantUserId,
        content: String,
        client_message_id: uuid::Uuid,
        // message_id: Option<uuid::Uuid>,
    },
    // server to client
    DirectMessage {
        from: TenantUserId,
        content: String,
        server_message_id: uuid::Uuid,
        timestamp: i64,
    },
    // Presence update (user online/offline)
    Presence {
        user: TenantUserId,
        status: PresenceStatus,
    },

    MessageAck {
        client_message_id: uuid::Uuid,
        message_id: uuid::Uuid,
        timestamp: i64,
        status: MessageStatus,
    },

    // Client -> server: "I displayed this conversation through
    // `through_message_id`". Reported only for the message that was addressed
    // to the sender of this frame; the server rejects anything else.
    MarkConversationRead {
        conversation_id: String,
        through_message_id: uuid::Uuid,
    },
    // Server -> reporting client: the cursor is durable (or why it is not).
    ReadReceiptAck {
        conversation_id: String,
        through_message_id: uuid::Uuid,
        status: ReadReceiptStatus,
    },
    // Server -> sender of the acknowledged message: the peer has seen it.
    ConversationRead {
        conversation_id: String,
        reader: TenantUserId,
        through_message_id: uuid::Uuid,
        /// Created-at of the cursor message, so the sender's client can place
        /// the cursor without parsing a timeuuid.
        through_timestamp: i64,
    },

    GetPaginatedMessages {
        project_id: String,
        // paginataion cursor
        message_id: Option<uuid::Uuid>,
        // feat: add limit for pagination
        // limit: Option<u32>,
        conversation_id: String,
    },
    ChatHistoryResponse {
        messages: Vec<ResponseDirectMessage>,
        has_more: bool,
        next_cursor: Option<uuid::Uuid>,
        /// Durable read cursors for both participants. Fetching history never
        /// marks anything read; this only restores ticks after a reconnect.
        read_state: Vec<ConversationReadCursor>,
    },
    RoomMessage {
        room_id: String,
        from: TenantUserId,
        content: String,
        message_id: uuid::Uuid,
    },
    JoinRoom {
        room_id: String,
    },

    LeaveRoom {
        room_id: String,
    },

    #[cfg(feature = "persistence")]
    SyncMessages {
        project_id: String,
        conversation_id: String,
        message_id: uuid::Uuid,
    },
    #[cfg(feature = "persistence")]
    SyncMessagesResponse {
        messages: Vec<ResponseDirectMessage>,
        read_state: Vec<ConversationReadCursor>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum MessageStatus {
    Delivered,
    Persisted,
    NotDelivered(String),
    Failed(String),
}

/// Durable outcome of a read receipt, as reported back to the reader.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ReadReceiptStatus {
    /// The cursor is stored and will survive a reconnect.
    Persisted,
    /// The receipt may succeed if retried (for example the message is still
    /// being persisted). The client keeps queuing it.
    Retryable(String),
    /// The receipt is invalid; retrying it changes nothing.
    Failed(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MessageAckResponse {
    pub message_id: uuid::Uuid,
    pub timestamp: i64,
    pub status: MessageStatus,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum PresenceStatus {
    Online,
    Offline,
}

// Rename Struct to something more appropriate
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResponseDirectMessage {
    pub conversation_id: String,
    pub message_id: Uuid,
    pub sender_id: String,
    pub recipient_id: String,
    pub message_text: String,
    pub created_at: i64,
}

/// One participant's durable read cursor, as returned with history/sync.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConversationReadCursor {
    pub user_id: String,
    pub through_message_id: Uuid,
    pub through_timestamp: i64,
    pub read_at: i64,
}

/// Internal outcome of a read-receipt operation. Never serialized: the wire
/// representation is [`ReadReceiptStatus`].
#[derive(Clone, Debug)]
pub struct ReadReceiptError {
    pub retryable: bool,
    pub message: String,
}

impl ReadReceiptError {
    pub fn retryable(message: impl Into<String>) -> Self {
        Self {
            retryable: true,
            message: message.into(),
        }
    }

    pub fn rejected(message: impl Into<String>) -> Self {
        Self {
            retryable: false,
            message: message.into(),
        }
    }

    pub fn status(&self) -> ReadReceiptStatus {
        if self.retryable {
            ReadReceiptStatus::Retryable(self.message.clone())
        } else {
            ReadReceiptStatus::Failed(self.message.clone())
        }
    }
}

/// A receipt the server has checked: only the sender of the acknowledged
/// message can be notified, and the cursor is already known to be real.
#[derive(Clone, Debug)]
pub struct ValidatedReadReceipt {
    pub notify_user_id: String,
    pub through_message_id: Uuid,
    pub through_timestamp: i64,
}

#[derive(Clone, Debug)]
pub struct PaginatedMessagesResponse {
    pub messages: Vec<ResponseDirectMessage>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
    pub read_state: Vec<ConversationReadCursor>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v1_message_id() -> Uuid {
        Uuid::now_v1(&[1, 2, 3, 4, 5, 6])
    }

    #[test]
    fn receipt_errors_are_classified_for_the_client() {
        assert!(matches!(
            ReadReceiptError::retryable("later").status(),
            ReadReceiptStatus::Retryable(_)
        ));
        assert!(matches!(
            ReadReceiptError::rejected("never").status(),
            ReadReceiptStatus::Failed(_)
        ));
    }

    #[test]
    fn mark_read_round_trips_through_json() {
        let through_message_id = v1_message_id();
        let message = ChatMessage::MarkConversationRead {
            conversation_id: "conversation-1".to_string(),
            through_message_id,
        };

        let json = serde_json::to_string(&message).expect("serializes");
        assert!(json.contains("MarkConversationRead"));

        let parsed: ChatMessage = serde_json::from_str(&json).expect("deserializes");
        match parsed {
            ChatMessage::MarkConversationRead {
                conversation_id,
                through_message_id: parsed_id,
            } => {
                assert_eq!(conversation_id, "conversation-1");
                assert_eq!(parsed_id, through_message_id);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn conversation_read_identifies_the_reader_and_cursor() {
        let message = ChatMessage::ConversationRead {
            conversation_id: "conversation-1".to_string(),
            reader: TenantUserId::new("project-1".to_string(), "alice".to_string()),
            through_message_id: v1_message_id(),
            through_timestamp: 1_700_000_000_000,
        };

        let json = serde_json::to_value(&message).expect("serializes");
        let event = &json["ConversationRead"];

        assert_eq!(event["reader"]["user_id"], "alice");
        assert_eq!(event["reader"]["project_id"], "project-1");
        assert_eq!(event["through_timestamp"], 1_700_000_000_000i64);
    }
}
