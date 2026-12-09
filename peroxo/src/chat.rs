use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::tenant::TenantUserId;

/// Versioned capability for additive local-acceptance events.
pub const WAL_EVENTS_V1: &str = "wal_events_v1";

/// Stable disclosure of what `LocallyAccepted` means. It is not a delivery,
/// read, mirror or persistence claim.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum LocallyAcceptedSemantics {
    /// The full record is committed to the local SQLite journal. Mirror,
    /// database persistence and publication may still be outstanding.
    LocalJournalCommitted,
}

/// Persistence state carried by a `LocallyAccepted` event.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum LocalPersistenceState {
    /// No storage confirmation exists yet. A legacy `MessageAck` with
    /// `Persisted` may follow after real storage confirmation.
    Deferred,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ChatMessage {
    // client to server (naming from client POV, can be improved)
    /// Versioned capability negotiation. Absent by default; a legacy client
    /// never sends this and remains on the existing acknowledgement contract.
    NegotiateCapabilities {
        protocol_version: u32,
        capabilities: Vec<String>,
    },
    // server to client
    /// Response to `NegotiateCapabilities`. `locally_accepted` is present only
    /// when the capability is active for this authenticated session/project.
    CapabilitiesNegotiated {
        protocol_version: u32,
        accepted: Vec<String>,
        rejected: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        locally_accepted: Option<LocallyAcceptedSemantics>,
    },
    /// Additive local-append milestone. Never replaces or reinterprets the
    /// existing `MessageAck`/`MessageStatus::Persisted` contract.
    LocallyAccepted {
        client_message_id: Uuid,
        /// Exact canonical server id from the committed journal admission.
        message_id: Uuid,
        /// Exact canonical timestamp from the committed admission.
        timestamp: i64,
        deduplicated: bool,
        persistence: LocalPersistenceState,
    },
    /// Versioned direct catch-up request for the configured local authority
    /// project. The project and caller are taken from the authenticated
    /// session; the client supplies only the peer and opaque stream cursor.
    DirectSyncV1 {
        peer_user_id: String,
        #[serde(default)]
        cursor: Vec<u8>,
        #[serde(default)]
        limit: i32,
    },
    /// Versioned direct catch-up response. `next_cursor` is the server's exact
    /// opaque cursor and advances only through rows actually returned.
    DirectSyncV1Response {
        messages: Vec<ResponseDirectMessage>,
        #[serde(default)]
        next_cursor: Vec<u8>,
        has_more: bool,
        /// Stable local failure code; absent on success. No cursor advancement
        /// accompanies an error.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Versioned room catch-up request for the configured local authority
    /// project. The project and caller are taken from the authenticated
    /// session; current live membership is checked before any read.
    RoomSyncV1 {
        room_id: String,
        #[serde(default)]
        cursor: Vec<u8>,
        #[serde(default)]
        limit: i32,
    },
    /// Versioned room catch-up response. `next_cursor` is the exact opaque
    /// server cursor; it advances only through rows actually returned.
    RoomSyncV1Response {
        messages: Vec<ResponseRoomMessage>,
        #[serde(default)]
        next_cursor: Vec<u8>,
        has_more: bool,
        /// Stable local failure code; absent on success. No cursor advancement
        /// accompanies an error.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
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
        /// Canonical server id when one exists. Nil only when the identity
        /// claim itself failed and no canonical id was ever allocated.
        message_id: uuid::Uuid,
        /// Canonical claim timestamp when one exists; 0 when identity failed.
        timestamp: i64,
        status: MessageStatus,
        /// True when the identity already existed with byte-identical content.
        /// The message is still written/confirmed by persistence; this is not
        /// an exactly-once guarantee and live delivery may repeat.
        #[serde(default)]
        deduplicated: bool,
        /// True when retrying the same `client_message_id` may succeed.
        #[serde(default)]
        retryable: bool,
        /// Set when the identity key already accepted a different payload.
        /// Failed before any live delivery.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conflict: Option<String>,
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
        /// Canonical server message id for an outbound frame. For an inbound
        /// frame this is the legacy client id; prefer `client_message_id` when
        /// present.
        message_id: uuid::Uuid,
        /// Client-generated idempotency key for inbound frames. Additive and
        /// omitted on outbound frames.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_message_id: Option<uuid::Uuid>,
        /// Canonical claim timestamp for outbound frames. Defaults to 0 for
        /// legacy inbound frames that do not carry it.
        #[serde(default)]
        timestamp: i64,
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
        /// True when the server had rows above the last one returned. The
        /// gateway pages internally up to a bounded budget; if that budget (or
        /// its time slice) runs out first, this stays true and the client must
        /// sync again from the last id it received rather than treat the frame
        /// as a complete catch-up. Absent on older frames, where it defaults to
        /// `false`.
        #[serde(default)]
        has_more: bool,
        /// Present only when the legacy request cannot serve this scope. For
        /// an enrolled local direct project this is `direct_sync_v1_required`;
        /// non-local behavior leaves it absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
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
    /// Whether the client may retry the same `client_message_id`.
    /// `false` for permanent rejections (validation, auth, conflict, schema).
    #[serde(default)]
    pub retryable: bool,
}

impl ChatMessage {
    /// Build a failed message ack without inventing a canonical identity.
    /// `message_id`/`timestamp` must be the claim's values when a claim
    /// succeeded, or nil/0 when it did not.
    pub fn failed_message_ack(
        client_message_id: uuid::Uuid,
        message_id: uuid::Uuid,
        timestamp: i64,
        reason: impl Into<String>,
        retryable: bool,
        conflict: Option<String>,
    ) -> Self {
        Self::MessageAck {
            client_message_id,
            message_id,
            timestamp,
            status: MessageStatus::Failed(reason.into()),
            deduplicated: false,
            retryable,
            conflict,
        }
    }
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
    /// Client idempotency key the stored row was written under, when it has
    /// one. Absent for rows written before the column existed, and omitted
    /// from the frame in that case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_message_id: Option<Uuid>,
}

/// One canonical room message in a versioned catch-up response.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResponseRoomMessage {
    pub room_id: String,
    pub message_id: Uuid,
    pub sender_id: String,
    pub content: String,
    pub created_at: i64,
    /// Client idempotency key when the stored row has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_message_id: Option<Uuid>,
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

/// Everything one sync job produced: the rows from every page it fetched, the
/// durable read cursors, and whether rows above the last one were left
/// unfetched.
///
/// `has_more` is true only when the gateway stopped early (page or time budget)
/// while the server still had rows. It is what the client-visible
/// [`ChatMessage::SyncMessagesResponse`] reports.
#[cfg(feature = "persistence")]
#[derive(Clone, Debug)]
pub struct SyncMessagesPayload {
    pub messages: Vec<ResponseDirectMessage>,
    pub read_state: Vec<ConversationReadCursor>,
    pub has_more: bool,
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
    fn failed_ack_preserves_the_claimed_identity() {
        let client_id = Uuid::new_v4();
        let message_id = v1_message_id();
        let message = ChatMessage::failed_message_ack(
            client_id,
            message_id,
            1_700_000_000_123,
            "persistence timeout",
            true,
            None,
        );

        match message {
            ChatMessage::MessageAck {
                client_message_id,
                message_id: canonical,
                timestamp,
                status: MessageStatus::Failed(reason),
                deduplicated,
                retryable,
                conflict,
            } => {
                assert_eq!(client_message_id, client_id);
                assert_eq!(canonical, message_id);
                assert_eq!(timestamp, 1_700_000_000_123);
                assert_eq!(reason, "persistence timeout");
                assert!(!deduplicated);
                assert!(retryable);
                assert!(conflict.is_none());
            }
            other => panic!("unexpected ack: {other:?}"),
        }
    }

    #[test]
    fn legacy_room_frames_without_new_fields_still_parse() {
        let json = r#"{
            "RoomMessage": {
                "room_id": "room-1",
                "from": {"project_id": "p", "user_id": "alice"},
                "content": "hello",
                "message_id": "8f14e45f-ceea-5678-9abc-def012345678"
            }
        }"#;

        match serde_json::from_str::<ChatMessage>(json).expect("legacy frame parses") {
            ChatMessage::RoomMessage {
                room_id,
                message_id,
                client_message_id,
                timestamp,
                ..
            } => {
                assert_eq!(room_id, "room-1");
                assert_eq!(
                    message_id.to_string(),
                    "8f14e45f-ceea-5678-9abc-def012345678"
                );
                assert!(client_message_id.is_none());
                assert_eq!(timestamp, 0);
            }
            other => panic!("unexpected frame: {other:?}"),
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
