use std::sync::Arc;

use scylla::client::session::Session;
use tonic::{Request, Response, Status};

use crate::chat_service::GetPaginatedMessagesRequest;
use crate::chat_service::GetPaginatedMessagesResponse;
use crate::chat_service::GetPaginatedRoomMessagesRequest;
use crate::chat_service::GetPaginatedRoomMessagesResponse;
use crate::chat_service::GetSertConversationRequest;
use crate::chat_service::GetSertConversationResponse;
use crate::chat_service::MarkConversationReadRequest;
use crate::chat_service::MarkConversationReadResponse;
use crate::chat_service::ReadCursor as ProtoReadCursor;
use crate::chat_service::RoomMessage;
use crate::chat_service::SyncMessagesRequest;
use crate::chat_service::SyncMessagesResponse;
use crate::chat_service::ValidateReadReceiptRequest;
use crate::chat_service::ValidateReadReceiptResponse;
use crate::chat_service::WriteRoomMessageRequest;
use crate::chat_service::WriteRoomMessageResponse;
use crate::queries::ReadCursor as StoredReadCursor;
use crate::queries::ReadReceiptTarget;
use crate::queries::advance_read_cursor;
use crate::queries::fetch_messages_after;
use crate::queries::fetch_paginated_room_messages;
use crate::queries::fetch_read_cursors;
use crate::queries::fetch_read_receipt_target;
use crate::queries::getsert_conversation_id;
use crate::queries::is_conversation_participant;
use crate::queries::message_write_timestamp;
use crate::queries::write_direct_message;
use crate::queries::write_room_message;
use crate::utils::DbRoomMessageEx;
use crate::{
    chat_service::{
        ConversationMessage, FetchConversationHistoryRequest, FetchConversationHistoryResponse,
        FetchUserConversationsRequest, FetchUserConversationsResponse, UserConversation,
        WriteDmRequest, WriteDmResponse, chat_service_server::ChatService,
    },
    queries::{fetch_conversation_history, fetch_paginated_messages, fetch_user_conversations},
};
use scylla::value::CqlTimestamp;
use uuid::Uuid;

pub struct ChatServiceImpl {
    session: Arc<Session>,
    queries: Arc<crate::Queries>,
}

impl ChatServiceImpl {
    pub fn new(session: Arc<Session>, queries: Arc<crate::Queries>) -> Self {
        Self { session, queries }
    }
}

/// Logs the real cause and returns a generic message for the caller.
fn internal_error(context: &str, error: &dyn std::fmt::Display) -> String {
    tracing::error!("{context}: {error}");
    "Internal error".to_string()
}

/// Bounds enforced again here, not only at the gateway: a caller holding the
/// service secret must not be able to write unbounded rows either.
const MAX_ID_LEN: usize = 128;
const MAX_CONTENT_CHARS: usize = 4_000;

fn within_id_bound(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_ID_LEN
}

fn within_content_bound(value: &str) -> bool {
    value.chars().count() <= MAX_CONTENT_CHARS
}

/// A conversation belongs to exactly two users; the caller must be one of them.
fn caller_is_participant(caller_user_id: &str, user_id_1: &str, user_id_2: &str) -> bool {
    !caller_user_id.is_empty() && (caller_user_id == user_id_1 || caller_user_id == user_id_2)
}

/// Rejects reads from callers who are not participants of the conversation.
///
/// The gateway identifies the caller from the verified token; chat-service
/// enforces the rule again so that a direct gRPC call cannot bypass it.
async fn authorize_conversation(
    session: &Session,
    project_id: &str,
    conversation_id: &str,
    caller_user_id: &str,
) -> Result<(), String> {
    if caller_user_id.is_empty() {
        return Err("caller_user_id is required".to_string());
    }

    match is_conversation_participant(session, project_id, conversation_id, caller_user_id).await {
        Ok(true) => Ok(()),
        Ok(false) => Err("Not a participant of this conversation".to_string()),
        Err(e) => {
            tracing::error!("conversation membership lookup failed: {e}");
            Err("Internal error".to_string())
        }
    }
}

/// A read receipt that cannot be accepted, classified so the gateway knows
/// whether retrying the same receipt could ever succeed.
enum ReceiptRejection {
    /// The request may succeed later (for example the message is still being
    /// persisted, or the database is temporarily unavailable).
    Retryable(String),
    /// The request is invalid and retrying it changes nothing.
    Rejected(String),
}

impl ReceiptRejection {
    fn retryable(&self) -> bool {
        matches!(self, ReceiptRejection::Retryable(_))
    }

    fn message(&self) -> &str {
        match self {
            ReceiptRejection::Retryable(message) | ReceiptRejection::Rejected(message) => message,
        }
    }
}

/// Pure input checks for a read receipt, split out so they are testable
/// without a database.
fn parse_receipt_input(
    project_id: &str,
    conversation_id: &str,
    reader_user_id: &str,
    through_message_id: &str,
) -> Result<Uuid, ReceiptRejection> {
    if !within_id_bound(project_id) || !within_id_bound(reader_user_id) {
        return Err(ReceiptRejection::Rejected(
            "project_id and reader_user_id are required".to_string(),
        ));
    }

    if !within_id_bound(conversation_id) {
        return Err(ReceiptRejection::Rejected(
            "conversation_id is required".to_string(),
        ));
    }

    let message_id = Uuid::parse_str(through_message_id)
        .map_err(|_| ReceiptRejection::Rejected("Invalid through_message_id".to_string()))?;

    // A cursor is ordered by the uuid's embedded timestamp, so only a
    // server-issued v1 message id can be one.
    if message_write_timestamp(message_id).is_none() {
        return Err(ReceiptRejection::Rejected(
            "through_message_id must be a server message id".to_string(),
        ));
    }

    Ok(message_id)
}

/// Returns the user to notify for a receipt pointing at `target`.
///
/// A cursor may point at either participant's message: reporting the newest
/// displayed message is the natural client behaviour, and reading your own
/// message still implies you read everything before it. The notification
/// always goes to the *other* participant, never to whoever the reader picks.
fn notification_recipient<'a>(
    target: &'a ReadReceiptTarget,
    reader_user_id: &str,
) -> Result<&'a str, ReceiptRejection> {
    if target.sender_id == reader_user_id && target.recipient_id != reader_user_id {
        return Ok(&target.recipient_id);
    }

    if target.recipient_id == reader_user_id && target.sender_id != reader_user_id {
        return Ok(&target.sender_id);
    }

    Err(ReceiptRejection::Rejected(
        "message does not belong to this reader".to_string(),
    ))
}

/// Validates a receipt without writing anything.
///
/// A receipt is only meaningful when the reader is a participant of the
/// conversation and the cursor message is one of that conversation's two
/// endpoints. A reader cannot acknowledge a message from another conversation
/// or tenant, and cannot claim to have read a message they never received.
async fn validate_read_target(
    session: &Session,
    project_id: &str,
    conversation_id: &str,
    reader_user_id: &str,
    through_message_id: Uuid,
) -> Result<ReadReceiptTarget, ReceiptRejection> {
    match is_conversation_participant(session, project_id, conversation_id, reader_user_id).await {
        Ok(true) => {}
        Ok(false) => {
            return Err(ReceiptRejection::Rejected(
                "Not a participant of this conversation".to_string(),
            ));
        }
        Err(e) => {
            tracing::error!("conversation membership lookup failed: {e}");
            return Err(ReceiptRejection::Retryable("Internal error".to_string()));
        }
    }

    match fetch_read_receipt_target(session, project_id, conversation_id, through_message_id).await
    {
        Ok(Some(target)) => {
            // Loading the message and checking its endpoints in the same
            // request keeps a guessed conversation id from vouching for a
            // message that lives somewhere else.
            notification_recipient(&target, reader_user_id)?;
            Ok(target)
        }
        // The client can see a live message before its write is durable.
        // Rejecting with a retryable error lets the client retry instead of
        // losing the receipt.
        Ok(None) => Err(ReceiptRejection::Retryable(
            "message is not persisted yet".to_string(),
        )),
        Err(e) => {
            tracing::error!("read receipt target lookup failed: {e}");
            Err(ReceiptRejection::Retryable("Internal error".to_string()))
        }
    }
}

fn to_proto_cursor(cursor: StoredReadCursor) -> ProtoReadCursor {
    ProtoReadCursor {
        user_id: cursor.user_id,
        through_message_id: cursor.through_message_id.to_string(),
        through_timestamp: cursor.through_timestamp.0,
        read_at: cursor.read_at.0,
    }
}

/// Read state is secondary to the messages themselves: a failed lookup must
/// not fail a history or sync request, so callers degrade to "nothing known".
async fn read_state_or_empty(
    session: &Session,
    project_id: &str,
    conversation_id: &str,
) -> Vec<ProtoReadCursor> {
    match fetch_read_cursors(session, project_id, conversation_id).await {
        Ok(cursors) => cursors.into_iter().map(to_proto_cursor).collect(),
        Err(e) => {
            tracing::error!("read cursor lookup failed: {e}");
            Vec::new()
        }
    }
}

#[tonic::async_trait]
impl ChatService for ChatServiceImpl {
    async fn get_sert_conversation(
        &self,
        request: Request<GetSertConversationRequest>,
    ) -> Result<Response<GetSertConversationResponse>, Status> {
        let req = request.into_inner();

        // 1. Validation
        if req.project_id.is_empty() || req.user_id_1.is_empty() || req.user_id_2.is_empty() {
            return Ok(Response::new(GetSertConversationResponse {
                success: false,
                error_message: "project_id, user_id_1, and user_id_2 are required".to_string(),
                conversation_id: String::new(),
                created_new: false,
            }));
        }

        if req.user_id_1 == req.user_id_2 {
            return Ok(Response::new(GetSertConversationResponse {
                success: false,
                error_message: "Cannot create conversation with self".to_string(),
                conversation_id: String::new(),
                created_new: false,
            }));
        }

        // Only a participant may ask for (or create) the conversation. Without
        // this, any tenant member could enumerate the conversation ids of any
        // other pair in the project.
        if !caller_is_participant(&req.caller_user_id, &req.user_id_1, &req.user_id_2) {
            return Ok(Response::new(GetSertConversationResponse {
                success: false,
                error_message: "Not a participant of this conversation".to_string(),
                conversation_id: String::new(),
                created_new: false,
            }));
        }

        match getsert_conversation_id(
            &self.session,
            &req.project_id,
            &req.user_id_1,
            &req.user_id_2,
        )
        .await
        {
            Ok((conversation_id, created_new)) => Ok(Response::new(GetSertConversationResponse {
                success: true,
                error_message: String::new(),
                conversation_id,
                created_new,
            })),
            Err(e) => Ok(Response::new(GetSertConversationResponse {
                success: false,
                error_message: internal_error("get_sert_conversation failed", &e),
                conversation_id: String::new(),
                created_new: false,
            })),
        }
    }

    async fn write_dm(
        &self,
        request: Request<WriteDmRequest>,
    ) -> Result<Response<WriteDmResponse>, Status> {
        let req = request.into_inner();

        // 1. Input Validation
        if !within_id_bound(&req.project_id)
            || !within_id_bound(&req.sender_id)
            || !within_id_bound(&req.receiver_id)
        {
            return Ok(Response::new(WriteDmResponse {
                success: false,
                error_message: "project_id, sender_id and receiver_id are required".to_string(),
            }));
        }

        if !within_content_bound(&req.message) {
            return Ok(Response::new(WriteDmResponse {
                success: false,
                error_message: "message is too long".to_string(),
            }));
        }

        // 2. Parse UUID
        let message_id = match Uuid::parse_str(&req.message_id) {
            Ok(uuid) => uuid,
            Err(_) => {
                return Ok(Response::new(WriteDmResponse {
                    success: false,
                    error_message: "Invalid message_id UUID".to_string(),
                }));
            }
        };

        // A self-conversation is not a meaningful thread and the lookup would
        // record the same user twice.
        if req.sender_id == req.receiver_id {
            return Ok(Response::new(WriteDmResponse {
                success: false,
                error_message: "Cannot message self".to_string(),
            }));
        }

        // 3. Resolve the conversation server-side from the authenticated
        //    sender and the recipient. The client no longer supplies a
        //    conversation id, so it cannot write into a thread it is not part
        //    of. Existing conversations keep their id via `dm_lookup`, so
        //    older threads are not split.
        let conversation_id = match getsert_conversation_id(
            &self.session,
            &req.project_id,
            &req.sender_id,
            &req.receiver_id,
        )
        .await
        {
            Ok((conversation_id, _)) => conversation_id,
            Err(e) => {
                tracing::error!("failed to resolve conversation for write: {e}");
                return Ok(Response::new(WriteDmResponse {
                    success: false,
                    error_message: "Internal error".to_string(),
                }));
            }
        };

        // 4. Construct the internal struct
        let message = crate::queries::DirectMessage {
            project_id: req.project_id,
            conversation_id,
            message_id,
            sender_id: req.sender_id,
            recipient_id: req.receiver_id, // Map receiver_id (proto) to recipient_id (db)
            message_text: req.message,
            created_at: CqlTimestamp(req.timestamp),
        };

        // 5. Execute Batch Write
        match write_direct_message(&self.session, message).await {
            Ok(_) => Ok(Response::new(WriteDmResponse {
                success: true,
                error_message: String::new(),
            })),
            Err(e) => {
                tracing::error!("failed to write direct message: {e}");
                Ok(Response::new(WriteDmResponse {
                    success: false,
                    error_message: "Internal error".to_string(),
                }))
            }
        }
    }

    async fn fetch_user_conversations(
        &self,
        request: Request<FetchUserConversationsRequest>,
    ) -> Result<Response<FetchUserConversationsResponse>, Status> {
        let req = request.into_inner();

        let tenant_id = match req.tenant_user_id {
            Some(id) => id,
            None => {
                return Ok(Response::new(FetchUserConversationsResponse {
                    success: false,
                    error_message: "Missing tenant_user_id".to_string(),
                    conversations: Vec::new(),
                }));
            }
        };

        if tenant_id.project_id.is_empty() || tenant_id.user_id.is_empty() {
            return Ok(Response::new(FetchUserConversationsResponse {
                success: false,
                error_message: "project_id and user_id are required".to_string(),
                conversations: Vec::new(),
            }));
        }

        match fetch_user_conversations(&self.session, &tenant_id.project_id, &tenant_id.user_id)
            .await
        {
            Ok(conversations_data) => {
                let conversations: Vec<UserConversation> = conversations_data
                    .into_iter()
                    .map(|(conversation_id, last_message)| UserConversation {
                        conversation_id,
                        last_message: last_message.0,
                    })
                    .collect();

                let response = FetchUserConversationsResponse {
                    success: true,
                    error_message: String::new(),
                    conversations,
                };
                Ok(Response::new(response))
            }
            Err(e) => {
                // ... error handling
                let response = FetchUserConversationsResponse {
                    success: false,
                    error_message: internal_error("fetch_user_conversations failed", &e),
                    conversations: Vec::new(),
                };
                Ok(Response::new(response))
            }
        }
    }

    async fn fetch_conversation_history(
        &self,
        request: Request<FetchConversationHistoryRequest>,
    ) -> Result<Response<FetchConversationHistoryResponse>, Status> {
        let req = request.into_inner();

        if req.project_id.is_empty() || req.conversation_id.is_empty() {
            return Ok(Response::new(FetchConversationHistoryResponse {
                success: false,
                error_message: "project_id and conversation_id are required".to_string(),
                messages: Vec::new(),
            }));
        }

        if let Err(reason) = authorize_conversation(
            &self.session,
            &req.project_id,
            &req.conversation_id,
            &req.caller_user_id,
        )
        .await
        {
            return Ok(Response::new(FetchConversationHistoryResponse {
                success: false,
                error_message: reason,
                messages: Vec::new(),
            }));
        }

        match fetch_conversation_history(&self.session, &req.project_id, &req.conversation_id).await
        {
            Ok(messages_data) => {
                let messages: Vec<ConversationMessage> = messages_data
                    .into_iter()
                    .map(
                        |(message_id, message_text, sender_id, recipient_id, created_at)| {
                            ConversationMessage {
                                message_id: message_id.to_string(),
                                message_text,
                                sender_id,
                                recipient_id,
                                created_at: created_at.0,
                            }
                        },
                    )
                    .collect();

                let response = FetchConversationHistoryResponse {
                    success: true,
                    error_message: String::new(),
                    messages,
                };
                Ok(Response::new(response))
            }
            Err(e) => {
                let response = FetchConversationHistoryResponse {
                    success: false,
                    error_message: internal_error("fetch_conversation_history failed", &e),
                    messages: Vec::new(),
                };
                Ok(Response::new(response))
            }
        }
    }

    async fn get_paginated_messages(
        &self,
        request: Request<GetPaginatedMessagesRequest>,
    ) -> Result<Response<GetPaginatedMessagesResponse>, Status> {
        let req = request.into_inner();

        let cursor = if req.cursor_message_id.trim().is_empty() {
            None
        } else {
            match Uuid::parse_str(&req.cursor_message_id) {
                Ok(uuid) => Some(uuid),
                Err(_) => {
                    return Ok(Response::new(GetPaginatedMessagesResponse {
                        success: false,
                        error_message: "Invalid cursor_message_id".to_string(),
                        messages: Vec::new(),
                        next_cursor: String::new(),
                        read_state: Vec::new(),
                    }));
                }
            }
        };

        if req.project_id.is_empty() || req.conversation_id.is_empty() {
            return Ok(Response::new(GetPaginatedMessagesResponse {
                success: false,
                error_message: "project_id and conversation_id are required".to_string(),
                messages: Vec::new(),
                next_cursor: String::new(),
                read_state: Vec::new(),
            }));
        }

        if let Err(reason) = authorize_conversation(
            &self.session,
            &req.project_id,
            &req.conversation_id,
            &req.caller_user_id,
        )
        .await
        {
            return Ok(Response::new(GetPaginatedMessagesResponse {
                success: false,
                error_message: reason,
                messages: Vec::new(),
                next_cursor: String::new(),
                read_state: Vec::new(),
            }));
        }

        let read_state =
            read_state_or_empty(&self.session, &req.project_id, &req.conversation_id).await;

        match fetch_paginated_messages(&self.session, &req.project_id, &req.conversation_id, cursor)
            .await
        {
            Ok(messages_data) => {
                // Get next cursor from last message
                let next_cursor = messages_data
                    .last()
                    .map(|m| m.message_id.to_string())
                    .unwrap_or_default();

                // Map DB result to Proto message
                let messages: Vec<crate::chat_service::DirectMessage> = messages_data
                    .into_iter()
                    .map(|m| crate::chat_service::DirectMessage {
                        conversation_id: m.conversation_id,
                        message_id: m.message_id.to_string(),
                        sender_id: m.sender_id,
                        recipient_id: m.recipient_id,
                        message_text: m.message_text,
                        created_at: m.created_at.0,
                    })
                    .collect();

                let response = GetPaginatedMessagesResponse {
                    success: true,
                    error_message: String::new(),
                    messages,
                    next_cursor,
                    read_state,
                };

                Ok(Response::new(response))
            }
            Err(e) => {
                let response = GetPaginatedMessagesResponse {
                    success: false,
                    error_message: internal_error("get_paginated_messages failed", &e),
                    messages: Vec::new(),
                    next_cursor: String::new(),
                    read_state: Vec::new(),
                };
                Ok(Response::new(response))
            }
        }
    }

    async fn write_room_message(
        &self,
        request: Request<WriteRoomMessageRequest>,
    ) -> Result<Response<WriteRoomMessageResponse>, Status> {
        let req = request.into_inner();

        // 1. Validate Inputs
        if !within_id_bound(&req.project_id)
            || !within_id_bound(&req.room_id)
            || !within_id_bound(&req.sender_id)
        {
            return Ok(Response::new(WriteRoomMessageResponse {
                success: false,
                error_message: "project_id and room_id are required".to_string(),
            }));
        }

        if !within_content_bound(&req.content) {
            return Ok(Response::new(WriteRoomMessageResponse {
                success: false,
                error_message: "message is too long".to_string(),
            }));
        }

        // 2. Parse UUID
        let message_id = match Uuid::parse_str(&req.message_id) {
            Ok(uuid) => uuid,
            Err(_) => {
                return Ok(Response::new(WriteRoomMessageResponse {
                    success: false,
                    error_message: "Invalid message_id UUID".to_string(),
                }));
            }
        };

        // 3. Construct DB Struct
        let message = DbRoomMessageEx {
            project_id: req.project_id,
            room_id: req.room_id,
            message_id,
            sender_id: req.sender_id,
            content: req.content,
            created_at: CqlTimestamp(req.timestamp),
        };

        // 4. Execute Batch
        match write_room_message(&self.session, message).await {
            Ok(_) => Ok(Response::new(WriteRoomMessageResponse {
                success: true,
                error_message: String::new(),
            })),
            Err(e) => Ok(Response::new(WriteRoomMessageResponse {
                success: false,
                error_message: internal_error("write_room_message failed", &e),
            })),
        }
    }

    async fn get_paginated_room_messages(
        &self,
        request: Request<GetPaginatedRoomMessagesRequest>,
    ) -> Result<Response<GetPaginatedRoomMessagesResponse>, Status> {
        let req = request.into_inner();

        let cursor = if req.cursor_message_id.trim().is_empty() {
            None
        } else {
            match Uuid::parse_str(&req.cursor_message_id) {
                Ok(uuid) => Some(uuid),
                Err(_) => {
                    return Ok(Response::new(GetPaginatedRoomMessagesResponse {
                        success: false,
                        error_message: "Invalid cursor_message_id".to_string(),
                        messages: Vec::new(),
                        next_cursor: String::new(),
                    }));
                }
            }
        };

        if req.project_id.is_empty() || req.room_id.is_empty() {
            return Ok(Response::new(GetPaginatedRoomMessagesResponse {
                success: false,
                error_message: "project_id and room_id are required".to_string(),
                messages: Vec::new(),
                next_cursor: String::new(),
            }));
        }

        match fetch_paginated_room_messages(&self.session, &req.project_id, &req.room_id, cursor)
            .await
        {
            Ok(messages_data) => {
                let next_cursor = messages_data
                    .last()
                    .map(|m| m.message_id.to_string())
                    .unwrap_or_default();

                let messages: Vec<RoomMessage> = messages_data
                    .into_iter()
                    .map(|m| RoomMessage {
                        room_id: m.room_id,
                        message_id: m.message_id.to_string(),
                        sender_id: m.sender_id,
                        content: m.content,
                        created_at: m.created_at.0,
                    })
                    .collect();

                let response = GetPaginatedRoomMessagesResponse {
                    success: true,
                    error_message: String::new(),
                    messages,
                    next_cursor,
                };

                Ok(Response::new(response))
            }
            Err(e) => {
                let response = GetPaginatedRoomMessagesResponse {
                    success: false,
                    error_message: internal_error("get_paginated_room_messages failed", &e),
                    messages: Vec::new(),
                    next_cursor: String::new(),
                };
                Ok(Response::new(response))
            }
        }
    }

    async fn sync_messages(
        &self,
        request: Request<SyncMessagesRequest>,
    ) -> Result<Response<SyncMessagesResponse>, Status> {
        let req = request.into_inner();

        // 1. Parse UUID
        let last_message_id = match Uuid::parse_str(&req.last_message_id) {
            Ok(uuid) => uuid,
            Err(_) => {
                return Ok(Response::new(SyncMessagesResponse {
                    success: false,
                    error_message: "Invalid last_message_id".to_string(),
                    messages: Vec::new(),
                    read_state: Vec::new(),
                }));
            }
        };

        // 2. Validate Inputs
        if req.project_id.is_empty() || req.conversation_id.is_empty() {
            return Ok(Response::new(SyncMessagesResponse {
                success: false,
                error_message: "project_id and conversation_id are required".to_string(),
                messages: Vec::new(),
                read_state: Vec::new(),
            }));
        }

        if let Err(reason) = authorize_conversation(
            &self.session,
            &req.project_id,
            &req.conversation_id,
            &req.caller_user_id,
        )
        .await
        {
            return Ok(Response::new(SyncMessagesResponse {
                success: false,
                error_message: reason,
                messages: Vec::new(),
                read_state: Vec::new(),
            }));
        }

        // Read state is fetched for both participants, including when there
        // are no new messages: that is how a sender restores seen ticks after
        // missing the live notification.
        let read_state =
            read_state_or_empty(&self.session, &req.project_id, &req.conversation_id).await;

        // 3. Fetch Messages
        match fetch_messages_after(
            &self.session,
            Arc::clone(&self.queries),
            &req.project_id, // Pass project_id
            &req.conversation_id,
            last_message_id,
        )
        .await
        {
            Ok(messages_data) => {
                let messages: Vec<crate::chat_service::DirectMessage> = messages_data
                    .into_iter()
                    .map(|m| crate::chat_service::DirectMessage {
                        conversation_id: m.conversation_id,
                        message_id: m.message_id.to_string(),
                        sender_id: m.sender_id,
                        recipient_id: m.recipient_id,
                        message_text: m.message_text,
                        created_at: m.created_at.0,
                    })
                    .collect();

                let response = SyncMessagesResponse {
                    success: true,
                    error_message: String::new(),
                    messages,
                    read_state,
                };
                Ok(Response::new(response))
            }
            Err(e) => {
                let response = SyncMessagesResponse {
                    success: false,
                    error_message: internal_error("sync_messages failed", &e),
                    messages: Vec::new(),
                    read_state: Vec::new(),
                };
                Ok(Response::new(response))
            }
        }
    }

    async fn validate_read_receipt(
        &self,
        request: Request<ValidateReadReceiptRequest>,
    ) -> Result<Response<ValidateReadReceiptResponse>, Status> {
        let req = request.into_inner();

        let message_id = match parse_receipt_input(
            &req.project_id,
            &req.conversation_id,
            &req.reader_user_id,
            &req.through_message_id,
        ) {
            Ok(message_id) => message_id,
            Err(rejection) => {
                return Ok(Response::new(ValidateReadReceiptResponse {
                    success: false,
                    error_message: rejection.message().to_string(),
                    retryable: rejection.retryable(),
                    notify_user_id: String::new(),
                    through_message_id: String::new(),
                    through_timestamp: 0,
                }));
            }
        };

        match validate_read_target(
            &self.session,
            &req.project_id,
            &req.conversation_id,
            &req.reader_user_id,
            message_id,
        )
        .await
        {
            Ok(target) => {
                let notify_user = notification_recipient(&target, &req.reader_user_id)
                    .map_err(|rejection| rejection.message().to_string());

                match notify_user {
                    Ok(notify_user_id) => Ok(Response::new(ValidateReadReceiptResponse {
                        success: true,
                        error_message: String::new(),
                        retryable: false,
                        // Only the other participant may be told about the
                        // read; the reader cannot choose the recipient.
                        notify_user_id: notify_user_id.to_string(),
                        through_message_id: message_id.to_string(),
                        through_timestamp: target.created_at.0,
                    })),
                    Err(error_message) => Ok(Response::new(ValidateReadReceiptResponse {
                        success: false,
                        error_message,
                        retryable: false,
                        notify_user_id: String::new(),
                        through_message_id: String::new(),
                        through_timestamp: 0,
                    })),
                }
            }
            Err(rejection) => Ok(Response::new(ValidateReadReceiptResponse {
                success: false,
                error_message: rejection.message().to_string(),
                retryable: rejection.retryable(),
                notify_user_id: String::new(),
                through_message_id: String::new(),
                through_timestamp: 0,
            })),
        }
    }

    async fn mark_conversation_read(
        &self,
        request: Request<MarkConversationReadRequest>,
    ) -> Result<Response<MarkConversationReadResponse>, Status> {
        let req = request.into_inner();

        let message_id = match parse_receipt_input(
            &req.project_id,
            &req.conversation_id,
            &req.reader_user_id,
            &req.through_message_id,
        ) {
            Ok(message_id) => message_id,
            Err(rejection) => {
                return Ok(Response::new(MarkConversationReadResponse {
                    success: false,
                    error_message: rejection.message().to_string(),
                    retryable: rejection.retryable(),
                    through_message_id: String::new(),
                }));
            }
        };

        // Validation is repeated here so that a direct gRPC call cannot write
        // a cursor for a conversation or message the reader does not own.
        let target = match validate_read_target(
            &self.session,
            &req.project_id,
            &req.conversation_id,
            &req.reader_user_id,
            message_id,
        )
        .await
        {
            Ok(target) => target,
            Err(rejection) => {
                return Ok(Response::new(MarkConversationReadResponse {
                    success: false,
                    error_message: rejection.message().to_string(),
                    retryable: rejection.retryable(),
                    through_message_id: String::new(),
                }));
            }
        };

        if let Err(e) = advance_read_cursor(
            &self.session,
            &req.project_id,
            &req.conversation_id,
            &req.reader_user_id,
            message_id,
            target.created_at,
        )
        .await
        {
            tracing::error!("failed to advance read cursor: {e}");
            return Ok(Response::new(MarkConversationReadResponse {
                success: false,
                error_message: "Internal error".to_string(),
                retryable: true,
                through_message_id: String::new(),
            }));
        }

        // Acknowledge with the stored cursor, which can be ahead of this
        // receipt when receipts arrive out of order.
        match fetch_read_cursors(&self.session, &req.project_id, &req.conversation_id).await {
            Ok(cursors) => {
                let stored = cursors
                    .into_iter()
                    .find(|cursor| cursor.user_id == req.reader_user_id);

                match stored {
                    Some(cursor) => Ok(Response::new(MarkConversationReadResponse {
                        success: true,
                        error_message: String::new(),
                        retryable: false,
                        through_message_id: cursor.through_message_id.to_string(),
                    })),
                    None => Ok(Response::new(MarkConversationReadResponse {
                        success: false,
                        error_message: "read cursor is not visible yet".to_string(),
                        retryable: true,
                        through_message_id: String::new(),
                    })),
                }
            }
            Err(e) => {
                tracing::error!("failed to read back cursor after write: {e}");
                Ok(Response::new(MarkConversationReadResponse {
                    success: false,
                    error_message: "Internal error".to_string(),
                    retryable: true,
                    through_message_id: String::new(),
                }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_participants_may_resolve_a_conversation() {
        assert!(caller_is_participant("alice", "alice", "bob"));
        assert!(caller_is_participant("bob", "alice", "bob"));
    }

    #[test]
    fn third_parties_and_empty_callers_are_rejected() {
        assert!(!caller_is_participant("carol", "alice", "bob"));
        assert!(!caller_is_participant("", "alice", "bob"));
    }

    #[test]
    fn identifiers_and_content_are_bounded() {
        assert!(within_id_bound("user-1"));
        assert!(!within_id_bound(""));
        assert!(!within_id_bound(&"a".repeat(MAX_ID_LEN + 1)));

        assert!(within_content_bound("hello"));
        assert!(within_content_bound(&"a".repeat(MAX_CONTENT_CHARS)));
        assert!(!within_content_bound(&"a".repeat(MAX_CONTENT_CHARS + 1)));
    }

    fn receipt_target(sender: &str, recipient: &str) -> ReadReceiptTarget {
        ReadReceiptTarget {
            sender_id: sender.to_string(),
            recipient_id: recipient.to_string(),
            created_at: CqlTimestamp(0),
        }
    }

    #[test]
    fn read_receipts_notify_the_other_participant() {
        // Alice's message read by Bob: notify Alice.
        let from_alice = receipt_target("alice", "bob");
        assert_eq!(
            notification_recipient(&from_alice, "bob").ok(),
            Some("alice")
        );

        // Bob may report his own newest message as the cursor; Bob is still
        // the reader, so Alice is the one notified.
        assert_eq!(
            notification_recipient(&from_alice, "alice").ok(),
            Some("bob")
        );

        // Outsiders and self-conversations are invalid.
        assert!(notification_recipient(&from_alice, "carol").is_err());
        assert!(notification_recipient(&receipt_target("alice", "alice"), "alice").is_err());
    }

    #[test]
    fn receipt_input_requires_ids_and_a_server_message_uuid() {
        let node = [9, 8, 7, 6, 5, 4];
        let message_id = Uuid::now_v1(&node).to_string();

        assert!(parse_receipt_input("proj", "conv", "bob", &message_id).is_ok());

        assert!(matches!(
            parse_receipt_input("", "conv", "bob", &message_id),
            Err(ReceiptRejection::Rejected(_))
        ));
        assert!(matches!(
            parse_receipt_input("proj", "", "bob", &message_id),
            Err(ReceiptRejection::Rejected(_))
        ));
        assert!(matches!(
            parse_receipt_input("proj", "conv", "", &message_id),
            Err(ReceiptRejection::Rejected(_))
        ));
        assert!(matches!(
            parse_receipt_input("proj", "conv", "bob", "not-a-uuid"),
            Err(ReceiptRejection::Rejected(_))
        ));
        // A v4 id has no embedded time, so it cannot order a cursor.
        assert!(matches!(
            parse_receipt_input("proj", "conv", "bob", &Uuid::new_v4().to_string()),
            Err(ReceiptRejection::Rejected(_))
        ));
    }
}
