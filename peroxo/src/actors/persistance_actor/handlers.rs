use std::future::Future;
use std::time::Duration;

use tokio::sync::oneshot;
use tracing::debug;
#[cfg(feature = "mongo_db")]
use tracing::error;
#[cfg(feature = "persistence")]
use tracing::warn;
use uuid::Uuid;

use super::actor::PersistenceService;
use super::error::{AttemptError, JobError};
use super::retry::{JobPolicy, spawn_bounded};

use crate::chat::{ReadReceiptError, ValidatedReadReceipt};

#[cfg(feature = "persistence")]
use crate::chat::SyncMessagesPayload;

#[cfg(feature = "persistence")]
use crate::metrics::Metrics;

/// One direct-message write. The router builds this once; every retry clones
/// the same canonical ids and timestamp.
#[cfg(any(feature = "mongo_db", feature = "persistence"))]
pub(crate) struct DirectMessageWrite {
    pub sender: TenantUserId,
    pub receiver: TenantUserId,
    pub content: String,
    pub message_id: Uuid,
    pub client_message_id: Uuid,
    pub created_at: i64,
    pub delivery_outcome: Option<&'static str>,
    pub respond_to: Option<oneshot::Sender<MessageAckResponse>>,
}

/// One room-message write. The room actor builds this once; every retry clones
/// the same canonical ids and timestamp.
#[cfg(any(feature = "mongo_db", feature = "persistence"))]
pub(crate) struct RoomMessageWrite {
    pub room_id: String,
    pub sender: TenantUserId,
    pub content: String,
    pub message_id: Uuid,
    pub client_message_id: Uuid,
    pub created_at: i64,
    pub respond_to: Option<oneshot::Sender<MessageAckResponse>>,
}
#[cfg(any(feature = "mongo_db", feature = "persistence"))]
use crate::chat::{
    ConversationReadCursor, MessageAckResponse, MessageStatus, PaginatedMessagesResponse,
    ResponseDirectMessage,
};

#[cfg(all(feature = "persistence", not(feature = "mongo_db")))]
use crate::WriteDmResponse;
#[cfg(feature = "persistence")]
use crate::WriteRoomMessageResponse;
#[cfg(feature = "persistence")]
use crate::grpc_auth::ChatClient;
use crate::tenant::TenantUserId;
#[cfg(all(feature = "persistence", not(feature = "mongo_db")))]
use crate::{
    GetPaginatedMessagesRequest, MarkConversationReadRequest, ValidateReadReceiptRequest,
    WriteDmRequest,
};
#[cfg(feature = "persistence")]
use crate::{GetPaginatedRoomMessagesRequest, SyncMessagesRequest, WriteRoomMessageRequest};

impl PersistenceService {
    /// Common admission + retry + completion path. The task is spawned only
    /// after a work permit is reserved; a rejected submission completes
    /// synchronously with no task and no queue entry.
    fn submit<F, Fut, T>(
        &self,
        policy: JobPolicy,
        body: F,
        complete: impl FnOnce(Result<T, JobError>) + Send + 'static,
    ) where
        F: FnMut(Duration) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, AttemptError>> + Send + 'static,
        T: Send + 'static,
    {
        let _ = spawn_bounded(&self.scheduler, policy, body, complete);
    }
}

// ---------------------------------------------------------------------------
// Single-attempt storage calls
// ---------------------------------------------------------------------------

#[cfg(all(feature = "persistence", not(feature = "mongo_db")))]
async fn attempt_validate_read_receipt(
    mut client: ChatClient,
    request: ValidateReadReceiptRequest,
    timeout: Duration,
) -> Result<ValidatedReadReceipt, AttemptError> {
    let mut request = tonic::Request::new(request);
    request.set_timeout(timeout);

    match client.validate_read_receipt(request).await {
        Ok(response) => {
            let response = response.into_inner();
            if response.success {
                let cursor = Uuid::parse_str(&response.through_message_id).map_err(|_| {
                    AttemptError::Application {
                        message: "invalid cursor returned by server".to_string(),
                        retryable: true,
                    }
                })?;

                Ok(ValidatedReadReceipt {
                    notify_user_id: response.notify_user_id,
                    through_message_id: cursor,
                    through_timestamp: response.through_timestamp,
                })
            } else if response.retryable {
                Err(AttemptError::Application {
                    message: response.error_message,
                    retryable: true,
                })
            } else {
                Err(AttemptError::Application {
                    message: response.error_message,
                    retryable: false,
                })
            }
        }
        Err(status) => Err(AttemptError::Status(status)),
    }
}

#[cfg(all(feature = "persistence", not(feature = "mongo_db")))]
async fn attempt_mark_conversation_read(
    mut client: ChatClient,
    request: MarkConversationReadRequest,
    timeout: Duration,
) -> Result<Uuid, AttemptError> {
    let mut request = tonic::Request::new(request);
    request.set_timeout(timeout);

    match client.mark_conversation_read(request).await {
        Ok(response) => {
            let response = response.into_inner();
            if response.success {
                Uuid::parse_str(&response.through_message_id).map_err(|_| {
                    AttemptError::Application {
                        message: "invalid cursor returned by server".to_string(),
                        retryable: true,
                    }
                })
            } else if response.retryable {
                Err(AttemptError::Application {
                    message: response.error_message,
                    retryable: true,
                })
            } else {
                Err(AttemptError::Application {
                    message: response.error_message,
                    retryable: false,
                })
            }
        }
        Err(status) => Err(AttemptError::Status(status)),
    }
}

#[cfg(all(feature = "persistence", not(feature = "mongo_db")))]
async fn attempt_write_dm(
    mut client: ChatClient,
    request: WriteDmRequest,
    timeout: Duration,
) -> Result<(), AttemptError> {
    let mut request = tonic::Request::new(request);
    request.set_timeout(timeout);

    match client.write_dm(request).await {
        Ok(response) => {
            let response: WriteDmResponse = response.into_inner();
            if response.success {
                Ok(())
            } else {
                // The legacy server reports application failures in the
                // response body. They cannot be classified safely, so they are
                // permanent; the new DB contract uses gRPC status codes.
                Err(AttemptError::Application {
                    message: response.error_message,
                    retryable: false,
                })
            }
        }
        Err(status) => Err(AttemptError::Status(status)),
    }
}

#[cfg(feature = "persistence")]
async fn attempt_write_room_message(
    mut client: ChatClient,
    request: WriteRoomMessageRequest,
    timeout: Duration,
) -> Result<(), AttemptError> {
    let mut request = tonic::Request::new(request);
    request.set_timeout(timeout);

    match client.write_room_message(request).await {
        Ok(response) => {
            let response: WriteRoomMessageResponse = response.into_inner();
            if response.success {
                Ok(())
            } else {
                Err(AttemptError::Application {
                    message: response.error_message,
                    retryable: false,
                })
            }
        }
        Err(status) => Err(AttemptError::Status(status)),
    }
}

#[cfg(all(feature = "persistence", not(feature = "mongo_db")))]
async fn attempt_get_paginated_messages(
    mut client: ChatClient,
    request: GetPaginatedMessagesRequest,
    timeout: Duration,
) -> Result<PaginatedMessagesResponse, AttemptError> {
    let mut request = tonic::Request::new(request);
    request.set_timeout(timeout);

    match client.get_paginated_messages(request).await {
        Ok(response) => {
            let response = response.into_inner();
            if !response.success {
                return Err(AttemptError::Application {
                    message: response.error_message,
                    retryable: false,
                });
            }

            let messages: Vec<ResponseDirectMessage> = response
                .messages
                .into_iter()
                .map(|message| {
                    Ok(ResponseDirectMessage {
                        conversation_id: message.conversation_id,
                        message_id: parse_server_message_id(&message.message_id)?,
                        sender_id: message.sender_id,
                        recipient_id: message.recipient_id,
                        message_text: message.message_text,
                        created_at: message.created_at,
                        client_message_id: optional_client_message_id(&message.client_message_id),
                    })
                })
                .collect::<Result<Vec<_>, AttemptError>>()?;

            let next_cursor = if response.next_cursor.is_empty() {
                None
            } else {
                Some(response.next_cursor)
            };
            let has_more = next_cursor.is_some();
            let read_state = map_read_state(response.read_state);

            debug!("Successfully fetched {} paginated messages", messages.len());
            Ok(PaginatedMessagesResponse {
                messages,
                next_cursor,
                has_more,
                read_state,
            })
        }
        Err(status) => Err(AttemptError::Status(status)),
    }
}

#[cfg(feature = "persistence")]
async fn attempt_get_paginated_room_messages(
    mut client: ChatClient,
    request: GetPaginatedRoomMessagesRequest,
    timeout: Duration,
) -> Result<PaginatedMessagesResponse, AttemptError> {
    let mut request = tonic::Request::new(request);
    request.set_timeout(timeout);

    match client.get_paginated_room_messages(request).await {
        Ok(response) => {
            let response = response.into_inner();
            if !response.success {
                return Err(AttemptError::Application {
                    message: response.error_message,
                    retryable: false,
                });
            }

            let messages: Vec<ResponseDirectMessage> = response
                .messages
                .into_iter()
                .map(|message| {
                    Ok(ResponseDirectMessage {
                        conversation_id: message.room_id,
                        message_id: parse_server_message_id(&message.message_id)?,
                        sender_id: message.sender_id,
                        recipient_id: String::new(),
                        message_text: message.content,
                        created_at: message.created_at,
                        client_message_id: optional_client_message_id(&message.client_message_id),
                    })
                })
                .collect::<Result<Vec<_>, AttemptError>>()?;

            let next_cursor = if response.next_cursor.is_empty() {
                None
            } else {
                Some(response.next_cursor)
            };

            Ok(PaginatedMessagesResponse {
                has_more: next_cursor.is_some(),
                messages,
                next_cursor,
                read_state: Vec::new(),
            })
        }
        Err(status) => Err(AttemptError::Status(status)),
    }
}

/// Hard cap on pages one sync job fetches. One page is at most 200 rows
/// (chat-service's `SYNC_PAGE_LIMIT`), so a single client frame carries at most
/// 2 000 messages; a larger backlog is reported as `has_more` rather than held
/// inside the job past its budget.
#[cfg(feature = "persistence")]
const SYNC_MAX_PAGES: usize = 10;

/// Part of the job's time slice that the paging loop leaves unused, so it can
/// always return a partial result instead of being cancelled by its own
/// deadline (which would lose everything fetched so far).
#[cfg(feature = "persistence")]
const SYNC_DEADLINE_MARGIN: Duration = Duration::from_millis(100);

/// One page exactly as chat-service returned it.
#[cfg(feature = "persistence")]
struct SyncPage {
    messages: Vec<ResponseDirectMessage>,
    read_state: Vec<ConversationReadCursor>,
    has_more: bool,
}

#[cfg(feature = "persistence")]
async fn attempt_sync_messages(
    mut client: ChatClient,
    request: SyncMessagesRequest,
    timeout: Duration,
) -> Result<SyncPage, AttemptError> {
    let mut request = tonic::Request::new(request);
    request.set_timeout(timeout);

    match client.sync_messages(request).await {
        Ok(response) => {
            let response = response.into_inner();
            if !response.success {
                return Err(AttemptError::Application {
                    message: response.error_message,
                    retryable: false,
                });
            }

            let messages: Vec<ResponseDirectMessage> = response
                .messages
                .into_iter()
                .map(|message| {
                    Ok(ResponseDirectMessage {
                        conversation_id: message.conversation_id,
                        message_id: parse_server_message_id(&message.message_id)?,
                        sender_id: message.sender_id,
                        recipient_id: message.recipient_id,
                        message_text: message.message_text,
                        created_at: message.created_at,
                        client_message_id: optional_client_message_id(&message.client_message_id),
                    })
                })
                .collect::<Result<Vec<_>, AttemptError>>()?;

            Ok(SyncPage {
                messages,
                read_state: map_read_state(response.read_state),
                has_more: response.has_more,
            })
        }
        Err(status) => Err(AttemptError::Status(status)),
    }
}

/// Pages sync internally until the server has no more rows, the page budget is
/// spent, or the job's time slice runs out.
///
/// Why loop here instead of adding a cursor to the client frame: the client
/// still receives exactly one [`crate::chat::ChatMessage::SyncMessagesResponse`],
/// which keeps the frame shape stable. Looping is bounded — by pages and by
/// time — so a huge backlog cannot hold the job past its budget.
///
/// Any stop that is not "the server said there are no more rows" returns
/// `has_more: true` with everything fetched so far and increments
/// `sync_page_budget_exhausted_total`. Nothing is dropped silently: the client
/// is told to sync again.
#[cfg(feature = "persistence")]
async fn fetch_all_sync_pages(
    client: ChatClient,
    project_id: String,
    caller_user_id: String,
    conversation_id: String,
    after_message_id: Uuid,
    timeout: Duration,
) -> Result<SyncMessagesPayload, AttemptError> {
    let deadline = tokio::time::Instant::now() + timeout.saturating_sub(SYNC_DEADLINE_MARGIN);
    let mut cursor = after_message_id;
    let mut messages: Vec<ResponseDirectMessage> = Vec::new();
    let mut read_state: Vec<ConversationReadCursor> = Vec::new();
    let mut pages = 0usize;

    loop {
        if pages >= SYNC_MAX_PAGES {
            warn!(
                pages,
                limit = SYNC_MAX_PAGES,
                conversation_id = %conversation_id,
                "sync page budget exhausted; returning a partial catch-up"
            );
            Metrics::sync_page_budget_exhausted("page_limit");
            return Ok(SyncMessagesPayload {
                messages,
                read_state,
                has_more: true,
            });
        }

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            // Nothing fetched yet: a failure is honest, an empty "caught up"
            // frame is not. The retry policy owns the next decision.
            if pages == 0 {
                return Err(AttemptError::Timeout);
            }

            warn!(
                pages,
                conversation_id = %conversation_id,
                "sync time slice exhausted; returning a partial catch-up"
            );
            Metrics::sync_page_budget_exhausted("deadline");
            return Ok(SyncMessagesPayload {
                messages,
                read_state,
                has_more: true,
            });
        }

        let request = SyncMessagesRequest {
            project_id: project_id.clone(),
            conversation_id: conversation_id.clone(),
            last_message_id: cursor.to_string(),
            caller_user_id: caller_user_id.clone(),
        };

        let page = match attempt_sync_messages(client.clone(), request, remaining).await {
            Ok(page) => page,
            Err(error) => {
                // The first page is the whole request: let the retry policy
                // see the real failure.
                if pages == 0 {
                    return Err(error);
                }

                // Earlier pages are a valid, useful answer. Failing the frame
                // would throw them away, so return them and say there is more.
                warn!(
                    pages,
                    error = %error,
                    conversation_id = %conversation_id,
                    "sync page failed after a successful page; returning a partial catch-up"
                );
                Metrics::sync_page_budget_exhausted("page_failed");
                return Ok(SyncMessagesPayload {
                    messages,
                    read_state,
                    has_more: true,
                });
            }
        };

        pages += 1;
        let more = page.has_more;
        let next_cursor = advance_sync_cursor(cursor, &page.messages);

        messages.extend(page.messages);
        // A later page's cursors are the freshest view of the same rows.
        if !page.read_state.is_empty() {
            read_state = page.read_state;
        }

        if !more {
            return Ok(SyncMessagesPayload {
                messages,
                read_state,
                has_more: false,
            });
        }

        match next_cursor {
            Some(next) => cursor = next,
            None => {
                // `has_more` says rows exist above the page, but the page does
                // not move the cursor. Paging again would re-fetch it forever,
                // so stop and let the client decide.
                warn!(
                    pages,
                    conversation_id = %conversation_id,
                    "sync page did not advance the cursor; stopping with a partial catch-up"
                );
                Metrics::sync_page_budget_exhausted("no_progress");
                return Ok(SyncMessagesPayload {
                    messages,
                    read_state,
                    has_more: true,
                });
            }
        }
    }
}

#[cfg(feature = "mongo_db")]
async fn attempt_write_dm_mongo(
    client: mongodb::Client,
    database_name: String,
    message: crate::mongo_db::models::DirectMessage,
) -> Result<(), AttemptError> {
    let start = std::time::Instant::now();

    if let Err(error) = insert_direct_message(&client, &database_name, message).await {
        error!("Failed to persist message to MongoDB: {}", error);
        return Err(AttemptError::Application {
            message: format!("MongoDB persistence failed: {error}"),
            retryable: false,
        });
    }

    crate::metrics::Metrics::observe_db_query("mongo_db_write", start.elapsed());
    Ok(())
}

// ---------------------------------------------------------------------------
// Bounded submissions
// ---------------------------------------------------------------------------

impl PersistenceService {
    pub(crate) fn submit_validate_read_receipt(
        &self,
        project_id: String,
        conversation_id: String,
        reader_user_id: String,
        through_message_id: Uuid,
        respond_to: oneshot::Sender<Result<ValidatedReadReceipt, ReadReceiptError>>,
    ) {
        #[cfg(all(feature = "persistence", not(feature = "mongo_db")))]
        {
            let client = self.chat_service_client.clone();
            let request = ValidateReadReceiptRequest {
                project_id,
                conversation_id,
                reader_user_id,
                through_message_id: through_message_id.to_string(),
            };

            self.submit(
                JobPolicy::RECEIPT_VALIDATE,
                move |timeout| {
                    let client = client.clone();
                    let request = request.clone();
                    async move { attempt_validate_read_receipt(client, request, timeout).await }
                },
                move |result| {
                    let _ = respond_to.send(result.map_err(JobError::into_read_receipt_error));
                },
            );
        }

        #[cfg(feature = "mongo_db")]
        {
            let _ = (
                project_id,
                conversation_id,
                reader_user_id,
                through_message_id,
            );
            let _ = respond_to.send(Err(ReadReceiptError::rejected(
                "read receipts require the Scylla persistence backend",
            )));
        }
    }

    pub(crate) fn submit_mark_conversation_read(
        &self,
        project_id: String,
        conversation_id: String,
        reader_user_id: String,
        through_message_id: Uuid,
        respond_to: oneshot::Sender<Result<Uuid, ReadReceiptError>>,
    ) {
        #[cfg(all(feature = "persistence", not(feature = "mongo_db")))]
        {
            let client = self.chat_service_client.clone();
            let request = MarkConversationReadRequest {
                project_id,
                conversation_id,
                reader_user_id,
                through_message_id: through_message_id.to_string(),
            };

            self.submit(
                JobPolicy::RECEIPT_COMMIT,
                move |timeout| {
                    let client = client.clone();
                    let request = request.clone();
                    async move { attempt_mark_conversation_read(client, request, timeout).await }
                },
                move |result| {
                    let _ = respond_to.send(result.map_err(JobError::into_read_receipt_error));
                },
            );
        }

        #[cfg(feature = "mongo_db")]
        {
            let _ = (
                project_id,
                conversation_id,
                reader_user_id,
                through_message_id,
            );
            let _ = respond_to.send(Err(ReadReceiptError::rejected(
                "read receipts require the Scylla persistence backend",
            )));
        }
    }

    pub(crate) fn submit_persist_direct_message(&self, write: DirectMessageWrite) {
        let DirectMessageWrite {
            sender: tenant_sender_id,
            receiver: tenant_receiver_id,
            content: message_content,
            message_id,
            client_message_id,
            created_at: timestamp,
            delivery_outcome,
            respond_to,
        } = write;

        let complete = move |result: Result<(), JobError>| {
            if result.is_ok() {
                crate::metrics::Metrics::websocket_message_persisted();
            }

            if let Some(responder) = respond_to {
                let retryable = match &result {
                    Ok(()) => false,
                    Err(error) => error.is_retryable(),
                };
                let status = match result {
                    Ok(()) => match delivery_outcome {
                        None => MessageStatus::Persisted,
                        Some(reason) => MessageStatus::NotDelivered(format!(
                            "persisted but not delivered to recipient ({reason})"
                        )),
                    },
                    Err(error) => MessageStatus::Failed(error.message()),
                };

                let _ = responder.send(MessageAckResponse {
                    message_id,
                    timestamp,
                    status,
                    retryable,
                });
            }
        };

        #[cfg(feature = "mongo_db")]
        {
            use crate::mongo_db::models::DirectMessageId;

            let _ = client_message_id;
            let sender_id = tenant_sender_id.user_id.clone();
            let receiver_id = tenant_receiver_id.user_id.clone();

            let message = crate::mongo_db::models::DirectMessage {
                id: DirectMessageId {
                    conversation_id: if sender_id < receiver_id {
                        format!("{}_{}", sender_id, receiver_id)
                    } else {
                        format!("{}_{}", receiver_id, sender_id)
                    },
                    message_id: message_id.to_string(),
                },
                sender_id: sender_id.parse::<i32>().unwrap_or_default(),
                recipient_id: receiver_id.parse::<i32>().unwrap_or_default(),
                message_text: message_content,
                created_at: mongodb::bson::DateTime::from_millis(timestamp),
            };

            let client = self.mango_db_client.clone();
            let database_name = self.mongo_config.database_name.clone();

            self.submit(
                JobPolicy::DM,
                move |_timeout| {
                    let client = client.clone();
                    let database_name = database_name.clone();
                    let message = message.clone();
                    async move { attempt_write_dm_mongo(client, database_name, message).await }
                },
                complete,
            );
        }

        #[cfg(all(feature = "persistence", not(feature = "mongo_db")))]
        {
            let request = WriteDmRequest {
                project_id: tenant_sender_id.project_id.clone(),
                sender_id: tenant_sender_id.user_id.clone(),
                receiver_id: tenant_receiver_id.user_id.clone(),
                message: message_content,
                message_id: message_id.to_string(),
                timestamp,
                client_message_id: client_message_id.to_string(),
            };
            let client = self.chat_service_client.clone();

            self.submit(
                JobPolicy::DM,
                move |timeout| {
                    let client = client.clone();
                    let request = request.clone();
                    async move { attempt_write_dm(client, request, timeout).await }
                },
                complete,
            );
        }
    }

    pub(crate) fn submit_persist_room_message(&self, write: RoomMessageWrite) {
        let RoomMessageWrite {
            room_id,
            sender: sender_id,
            content: message_content,
            message_id,
            client_message_id,
            created_at: timestamp,
            respond_to,
        } = write;

        let complete = move |result: Result<(), JobError>| {
            if result.is_ok() {
                crate::metrics::Metrics::websocket_message_persisted();
            }

            if let Some(responder) = respond_to {
                let retryable = match &result {
                    Ok(()) => false,
                    Err(error) => error.is_retryable(),
                };
                let status = match result {
                    Ok(()) => MessageStatus::Persisted,
                    Err(error) => MessageStatus::Failed(error.message()),
                };

                let _ = responder.send(MessageAckResponse {
                    message_id,
                    timestamp,
                    status,
                    retryable,
                });
            }
        };

        #[cfg(feature = "persistence")]
        {
            let request = WriteRoomMessageRequest {
                project_id: sender_id.project_id.clone(),
                room_id,
                sender_id: sender_id.user_id.clone(),
                content: message_content,
                message_id: message_id.to_string(),
                timestamp,
                client_message_id: client_message_id.to_string(),
            };
            let client = self.chat_service_client.clone();

            self.submit(
                JobPolicy::ROOM,
                move |timeout| {
                    let client = client.clone();
                    let request = request.clone();
                    async move { attempt_write_room_message(client, request, timeout).await }
                },
                complete,
            );
        }

        #[cfg(not(feature = "persistence"))]
        {
            let _ = (
                room_id,
                sender_id,
                message_content,
                message_id,
                client_message_id,
                timestamp,
            );
            complete(Err(JobError::Permanent(
                "room persistence requires the persistence feature".to_string(),
            )));
        }
    }

    pub(crate) fn submit_get_paginated_messages(
        &self,
        project_id: String,
        caller_user_id: String,
        message_id: Option<Uuid>,
        conversation_id: String,
        respond_to: oneshot::Sender<Result<PaginatedMessagesResponse, String>>,
    ) {
        let complete = move |result: Result<PaginatedMessagesResponse, JobError>| {
            let _ = respond_to.send(result.map_err(|error| error.message()));
        };

        #[cfg(feature = "mongo_db")]
        {
            let _ = project_id;
            let client = self.mango_db_client.clone();
            let database_name = self.mongo_config.database_name.clone();
            let conversation_id = conversation_id.clone();
            let caller_user_id = caller_user_id.clone();

            self.submit(
                JobPolicy::HISTORY,
                move |_timeout| {
                    let client = client.clone();
                    let database_name = database_name.clone();
                    let conversation_id = conversation_id.clone();
                    let caller_user_id = caller_user_id.clone();
                    async move {
                        assert_mongo_participant(
                            &client,
                            &database_name,
                            &conversation_id,
                            &caller_user_id,
                        )
                        .await?;
                        fetch_paginated_messages_from_mongo(
                            &client,
                            &database_name,
                            conversation_id,
                            message_id,
                        )
                        .await
                    }
                },
                complete,
            );
        }

        #[cfg(all(feature = "persistence", not(feature = "mongo_db")))]
        {
            let request = GetPaginatedMessagesRequest {
                project_id,
                conversation_id,
                cursor_message_id: message_id.map(|id| id.to_string()).unwrap_or_default(),
                caller_user_id,
            };
            let client = self.chat_service_client.clone();

            self.submit(
                JobPolicy::HISTORY,
                move |timeout| {
                    let client = client.clone();
                    let request = request.clone();
                    async move { attempt_get_paginated_messages(client, request, timeout).await }
                },
                complete,
            );
        }
    }

    pub(crate) fn submit_get_paginated_room_messages(
        &self,
        project_id: String,
        message_id: Option<Uuid>,
        room_id: String,
        respond_to: oneshot::Sender<Result<PaginatedMessagesResponse, String>>,
    ) {
        let complete = move |result: Result<PaginatedMessagesResponse, JobError>| {
            let _ = respond_to.send(result.map_err(|error| error.message()));
        };

        #[cfg(feature = "persistence")]
        {
            let request = GetPaginatedRoomMessagesRequest {
                project_id,
                room_id,
                cursor_message_id: message_id.map(|id| id.to_string()).unwrap_or_default(),
            };
            let client = self.chat_service_client.clone();

            self.submit(
                JobPolicy::ROOM_HISTORY,
                move |timeout| {
                    let client = client.clone();
                    let request = request.clone();
                    async move {
                        attempt_get_paginated_room_messages(client, request, timeout).await
                    }
                },
                complete,
            );
        }

        #[cfg(not(feature = "persistence"))]
        {
            let _ = (project_id, message_id, room_id);
            complete(Err(JobError::Permanent(
                "room history requires the persistence feature".to_string(),
            )));
        }
    }

    pub(crate) fn submit_sync_messages(
        &self,
        project_id: String,
        caller_user_id: String,
        conversation_id: String,
        message_id: Uuid,
        respond_to: oneshot::Sender<Result<SyncMessagesPayload, String>>,
    ) {
        let complete = move |result: Result<SyncMessagesPayload, JobError>| {
            let _ = respond_to.send(result.map_err(|error| error.message()));
        };

        #[cfg(feature = "persistence")]
        {
            let client = self.chat_service_client.clone();

            self.submit(
                JobPolicy::SYNC,
                move |timeout| {
                    let client = client.clone();
                    let project_id = project_id.clone();
                    let caller_user_id = caller_user_id.clone();
                    let conversation_id = conversation_id.clone();

                    async move {
                        fetch_all_sync_pages(
                            client,
                            project_id,
                            caller_user_id,
                            conversation_id,
                            message_id,
                            timeout,
                        )
                        .await
                    }
                },
                complete,
            );
        }

        #[cfg(not(feature = "persistence"))]
        {
            let _ = (project_id, caller_user_id, conversation_id, message_id);
            complete(Err(JobError::Permanent(
                "sync requires the persistence feature".to_string(),
            )));
        }
    }
}

// ---------------------------------------------------------------------------
// Compatibility wrappers
// ---------------------------------------------------------------------------

impl PersistenceService {
    pub async fn handle_validate_read_receipt(
        &self,
        project_id: String,
        conversation_id: String,
        reader_user_id: String,
        through_message_id: Uuid,
    ) -> Result<ValidatedReadReceipt, ReadReceiptError> {
        let (respond_to, response) = oneshot::channel();
        self.submit_validate_read_receipt(
            project_id,
            conversation_id,
            reader_user_id,
            through_message_id,
            respond_to,
        );

        match response.await {
            Ok(result) => result,
            Err(_) => Err(ReadReceiptError::retryable(
                "persistence task cancelled".to_string(),
            )),
        }
    }

    pub async fn handle_mark_conversation_read(
        &self,
        project_id: String,
        conversation_id: String,
        reader_user_id: String,
        through_message_id: Uuid,
    ) -> Result<Uuid, ReadReceiptError> {
        let (respond_to, response) = oneshot::channel();
        self.submit_mark_conversation_read(
            project_id,
            conversation_id,
            reader_user_id,
            through_message_id,
            respond_to,
        );

        match response.await {
            Ok(result) => result,
            Err(_) => Err(ReadReceiptError::retryable(
                "persistence task cancelled".to_string(),
            )),
        }
    }

    pub async fn handle_persist_direct_message(
        &self,
        tenant_sender_id: TenantUserId,
        tenant_receiver_id: TenantUserId,
        message_content: String,
        message_id: Uuid,
        client_message_id: Uuid,
        timestamp: i64,
    ) -> Result<(), String> {
        let (respond_to, response) = oneshot::channel();
        self.submit_persist_direct_message(DirectMessageWrite {
            sender: tenant_sender_id,
            receiver: tenant_receiver_id,
            content: message_content,
            message_id,
            client_message_id,
            created_at: timestamp,
            delivery_outcome: None,
            respond_to: Some(respond_to),
        });

        match response.await {
            Ok(ack) => match ack.status {
                MessageStatus::Failed(error) => Err(error),
                _ => Ok(()),
            },
            Err(_) => Err("persistence task cancelled".to_string()),
        }
    }

    pub async fn handle_persist_room_message(
        &self,
        room_id: String,
        sender_id: TenantUserId,
        message_content: String,
        message_id: Uuid,
        client_message_id: Uuid,
        timestamp: i64,
    ) -> Result<(), String> {
        let (respond_to, response) = oneshot::channel();
        self.submit_persist_room_message(RoomMessageWrite {
            room_id,
            sender: sender_id,
            content: message_content,
            message_id,
            client_message_id,
            created_at: timestamp,
            respond_to: Some(respond_to),
        });

        match response.await {
            Ok(ack) => match ack.status {
                MessageStatus::Failed(error) => Err(error),
                _ => Ok(()),
            },
            Err(_) => Err("persistence task cancelled".to_string()),
        }
    }

    pub async fn handle_get_paginated_messages(
        &self,
        project_id: String,
        caller_user_id: String,
        message_id: Option<Uuid>,
        conversation_id: String,
    ) -> Result<PaginatedMessagesResponse, String> {
        let (respond_to, response) = oneshot::channel();
        self.submit_get_paginated_messages(
            project_id,
            caller_user_id,
            message_id,
            conversation_id,
            respond_to,
        );

        match response.await {
            Ok(result) => result,
            Err(_) => Err("persistence task cancelled".to_string()),
        }
    }

    pub async fn handle_get_paginated_room_messages(
        &self,
        project_id: String,
        message_id: Option<Uuid>,
        room_id: String,
    ) -> Result<PaginatedMessagesResponse, String> {
        let (respond_to, response) = oneshot::channel();
        self.submit_get_paginated_room_messages(project_id, message_id, room_id, respond_to);

        match response.await {
            Ok(result) => result,
            Err(_) => Err("persistence task cancelled".to_string()),
        }
    }

    pub async fn handle_sync_messages(
        &self,
        project_id: String,
        caller_user_id: String,
        conversation_id: String,
        message_id: Uuid,
    ) -> Result<SyncMessagesPayload, String> {
        let (respond_to, response) = oneshot::channel();
        self.submit_sync_messages(
            project_id,
            caller_user_id,
            conversation_id,
            message_id,
            respond_to,
        );

        match response.await {
            Ok(result) => result,
            Err(_) => Err("persistence task cancelled".to_string()),
        }
    }

    #[cfg(feature = "mongo_db")]
    pub async fn insert_message_in_mongo(
        &self,
        client: &mongodb::Client,
        message: crate::mongo_db::models::DirectMessage,
    ) -> Result<(), mongodb::error::Error> {
        insert_direct_message(client, &self.mongo_config.database_name, message).await
    }
}

// ---------------------------------------------------------------------------
// Mongo helpers (legacy backend)
// ---------------------------------------------------------------------------

#[cfg(feature = "mongo_db")]
async fn assert_mongo_participant(
    client: &mongodb::Client,
    database_name: &str,
    conversation_id: &str,
    caller_user_id: &str,
) -> Result<(), AttemptError> {
    use crate::mongo_db::models::DirectMessage as MongoDirectMessage;
    use mongodb::bson::doc;

    let Ok(caller_id) = caller_user_id.parse::<i32>() else {
        return Err(AttemptError::Application {
            message: "Not a participant of this conversation".to_string(),
            retryable: false,
        });
    };

    let messages_col = client
        .database(database_name)
        .collection::<MongoDirectMessage>("direct_messages");

    let found = messages_col
        .find_one(doc! {
            "_id.conversation_id": conversation_id,
            "$or": [
                { "sender_id": caller_id },
                { "recipient_id": caller_id },
            ],
        })
        .await
        .map_err(|error| {
            error!("MongoDB membership lookup failed: {}", error);
            AttemptError::Application {
                message: "Internal error".to_string(),
                retryable: false,
            }
        })?;

    if found.is_some() {
        Ok(())
    } else {
        Err(AttemptError::Application {
            message: "Not a participant of this conversation".to_string(),
            retryable: false,
        })
    }
}

#[cfg(feature = "mongo_db")]
async fn fetch_paginated_messages_from_mongo(
    client: &mongodb::Client,
    database_name: &str,
    conversation_id: String,
    cursor: Option<Uuid>,
) -> Result<PaginatedMessagesResponse, AttemptError> {
    use crate::mongo_db::models::DirectMessage as MongoDirectMessage;
    use futures::stream::TryStreamExt;
    use mongodb::bson::doc;

    let messages_col = client
        .database(database_name)
        .collection::<MongoDirectMessage>("direct_messages");

    let mut filter = doc! { "_id.conversation_id": &conversation_id };

    if let Some(cursor_id) = cursor {
        filter.insert("_id.message_id", doc! { "$lt": cursor_id.to_string() });
    }

    let mut cursor = messages_col
        .find(filter)
        .sort(doc! { "_id.message_id": -1 })
        .limit(50)
        .await
        .map_err(|error| AttemptError::Application {
            message: format!("MongoDB query failed: {error}"),
            retryable: false,
        })?;

    let mut messages = Vec::new();
    while let Some(document) =
        cursor
            .try_next()
            .await
            .map_err(|error| AttemptError::Application {
                message: format!("Failed to iterate cursor: {error}"),
                retryable: false,
            })?
    {
        messages.push(ResponseDirectMessage {
            conversation_id: document.id.conversation_id,
            message_id: parse_server_message_id(&document.id.message_id)?,
            sender_id: document.sender_id.to_string(),
            recipient_id: document.recipient_id.to_string(),
            message_text: document.message_text,
            created_at: document.created_at.timestamp_millis(),
            // The legacy MongoDB documents carry no claim key: unlike the
            // Scylla read paths there is nothing to map here.
            client_message_id: None,
        });
    }

    let next_cursor = messages
        .last()
        .map(|message| message.message_id.to_string());
    let has_more = messages.len() == 50;

    debug!(
        "Successfully fetched {} paginated messages from MongoDB",
        messages.len()
    );

    Ok(PaginatedMessagesResponse {
        messages,
        next_cursor,
        has_more,
        read_state: Vec::new(),
    })
}

#[cfg(feature = "mongo_db")]
async fn insert_direct_message(
    client: &mongodb::Client,
    database_name: &str,
    message: crate::mongo_db::models::DirectMessage,
) -> Result<(), mongodb::error::Error> {
    use mongodb::bson::doc;

    let database = client.database(database_name);
    let messages_col =
        database.collection::<crate::mongo_db::models::DirectMessage>("direct_messages");
    let conversations_col =
        database.collection::<crate::mongo_db::models::UserConversation>("user_conversations");

    let mut session = client.start_session().await?;
    session.start_transaction().await?;

    messages_col
        .insert_one(message.clone())
        .session(&mut session)
        .await?;

    conversations_col
        .update_one(
            doc! { "_id.user_id": message.sender_id, "_id.conversation_id": &message.id.conversation_id },
            doc! { "$set": { "last_message": message.created_at } },
        )
        .upsert(true)
        .session(&mut session)
        .await?;

    conversations_col
        .update_one(
            doc! { "_id.user_id": message.recipient_id, "_id.conversation_id": &message.id.conversation_id },
            doc! { "$set": { "last_message": message.created_at } },
        )
        .upsert(true)
        .session(&mut session)
        .await?;

    session.commit_transaction().await?;

    Ok(())
}

/// Rejects malformed server ids instead of inventing a random row id. A fake
/// id would make pagination cursors and client reconciliation incorrect.
fn parse_server_message_id(raw: &str) -> Result<Uuid, AttemptError> {
    Uuid::parse_str(raw).map_err(|_| AttemptError::Application {
        message: format!("server returned invalid message_id: {raw}"),
        retryable: false,
    })
}

/// Optional reconciliation key from a stored row.
///
/// Empty means the row was written before the column existed (proto3 has no
/// presence for a `string`), so it stays `None` and is omitted from the frame.
/// Unlike `message_id`, a malformed value is dropped rather than failing the
/// frame: the key is metadata, and one bad row must not make a conversation
/// unsyncable.
fn optional_client_message_id(raw: &str) -> Option<Uuid> {
    if raw.is_empty() {
        return None;
    }

    Uuid::parse_str(raw).ok()
}

/// Advances a paging cursor to the newest id in `page`.
///
/// Message ids are v1 timeuuids: they are ordered by their embedded timestamp,
/// never by their text. String order inverts once the timestamp's low 32 bits
/// wrap (about every 429.5 s), so comparing ids as strings would move the
/// cursor backwards — which would re-fetch rows and let a caller believe it had
/// advanced when it had not. This picks the row with the greatest
/// `(seconds, nanos)` pair and returns `None` when the page is empty or does
/// not advance past `current`, which is the signal to stop instead of looping
/// on the same page forever.
#[cfg(feature = "persistence")]
fn advance_sync_cursor(current: Uuid, page: &[ResponseDirectMessage]) -> Option<Uuid> {
    fn key(id: Uuid) -> Option<(u64, u32, Uuid)> {
        let (seconds, nanos) = id.get_timestamp()?.to_unix();
        Some((seconds, nanos, id))
    }

    let current_key = key(current);

    page.iter()
        .filter_map(|message| key(message.message_id))
        .max()
        .filter(|candidate| current_key.is_none_or(|current| *candidate > current))
        .map(|(_, _, id)| id)
}

/// Translates proto read cursors into the gateway's wire types.
#[cfg(feature = "persistence")]
fn map_read_state(cursors: Vec<crate::ReadCursor>) -> Vec<ConversationReadCursor> {
    cursors
        .into_iter()
        .filter_map(|cursor| {
            let through_message_id = Uuid::parse_str(&cursor.through_message_id).ok()?;

            Some(ConversationReadCursor {
                user_id: cursor.user_id,
                through_message_id,
                through_timestamp: cursor.through_timestamp,
                read_at: cursor.read_at,
            })
        })
        .collect()
}

#[cfg(all(test, feature = "persistence", not(feature = "mongo_db")))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use tonic::{Request, Response, Status};

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum FakeMode {
        TransientThenSuccess,
        Permanent,
        AlwaysUnavailable,
        InvalidHistory,
        /// Sync: two pages, the second of which says it is the end.
        SyncTwoPages,
        /// Sync: always says there is more, with a fresh advancing cursor, so
        /// only the gateway's own page budget can stop it.
        SyncAlwaysMore,
        /// Sync: the first page succeeds, the second fails with a transient
        /// status.
        SyncFailsOnSecondPage,
    }

    /// One page the fake sync server should return.
    struct FakeSyncPage {
        /// Rows returned in this page.
        messages: Vec<crate::DirectMessage>,
        has_more: bool,
    }

    struct FakeChatService {
        attempts: Arc<AtomicUsize>,
        seen: Arc<Mutex<Vec<(String, i64, String)>>>,
        /// Every `last_message_id` the sync RPC was called with, in order.
        sync_cursors: Arc<Mutex<Vec<String>>>,
        mode: FakeMode,
    }

    #[tonic::async_trait]
    impl crate::chat_service_server::ChatService for FakeChatService {
        async fn write_dm(
            &self,
            request: Request<crate::WriteDmRequest>,
        ) -> Result<Response<crate::WriteDmResponse>, Status> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
            let request = request.into_inner();
            self.seen.lock().unwrap().push((
                request.message_id,
                request.timestamp,
                request.client_message_id,
            ));

            match self.mode {
                FakeMode::TransientThenSuccess if attempt == 0 => {
                    // A transport-level transient failure. The gateway must
                    // retry with the exact same canonical identity.
                    Err(Status::unavailable("transient write failure"))
                }
                FakeMode::TransientThenSuccess => Ok(Response::new(crate::WriteDmResponse {
                    success: true,
                    error_message: String::new(),
                })),
                FakeMode::Permanent => Err(Status::invalid_argument("permanent rejection")),
                FakeMode::AlwaysUnavailable => Err(Status::unavailable("still down")),
                FakeMode::InvalidHistory
                | FakeMode::SyncTwoPages
                | FakeMode::SyncAlwaysMore
                | FakeMode::SyncFailsOnSecondPage => Err(Status::unimplemented("wrong mode")),
            }
        }

        async fn fetch_user_conversations(
            &self,
            _request: Request<crate::FetchUserConversationsRequest>,
        ) -> Result<Response<crate::FetchUserConversationsResponse>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn fetch_conversation_history(
            &self,
            _request: Request<crate::FetchConversationHistoryRequest>,
        ) -> Result<Response<crate::FetchConversationHistoryResponse>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn get_paginated_messages(
            &self,
            _request: Request<crate::GetPaginatedMessagesRequest>,
        ) -> Result<Response<crate::GetPaginatedMessagesResponse>, Status> {
            if self.mode != FakeMode::InvalidHistory {
                return Err(Status::unimplemented("fake"));
            }

            Ok(Response::new(crate::GetPaginatedMessagesResponse {
                success: true,
                error_message: String::new(),
                messages: vec![crate::DirectMessage {
                    conversation_id: "conversation".to_string(),
                    message_id: "not-a-uuid".to_string(),
                    sender_id: "alice".to_string(),
                    recipient_id: "bob".to_string(),
                    message_text: "hello".to_string(),
                    created_at: 1_700_000_000_000,
                    client_message_id: String::new(),
                }],
                next_cursor: String::new(),
                read_state: Vec::new(),
            }))
        }

        async fn write_room_message(
            &self,
            _request: Request<crate::WriteRoomMessageRequest>,
        ) -> Result<Response<crate::WriteRoomMessageResponse>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn get_paginated_room_messages(
            &self,
            _request: Request<crate::GetPaginatedRoomMessagesRequest>,
        ) -> Result<Response<crate::GetPaginatedRoomMessagesResponse>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn sync_messages(
            &self,
            request: Request<crate::SyncMessagesRequest>,
        ) -> Result<Response<crate::SyncMessagesResponse>, Status> {
            let request = request.into_inner();
            let call = self.attempts.fetch_add(1, Ordering::SeqCst);
            self.sync_cursors
                .lock()
                .unwrap()
                .push(request.last_message_id.clone());

            let response = match self.mode {
                FakeMode::SyncTwoPages => fake_sync_page(call, 2),
                FakeMode::SyncAlwaysMore => {
                    // A page that always claims more, with an id above the
                    // cursor it was asked about.
                    let cursor = Uuid::parse_str(&request.last_message_id).expect("cursor");
                    let page = fake_sync_page(0, 1);
                    let mut messages = page.messages;
                    messages[0].message_id = id_after(cursor).to_string();
                    FakeSyncPage {
                        messages,
                        has_more: true,
                    }
                }
                FakeMode::SyncFailsOnSecondPage if call > 0 => {
                    return Err(Status::unavailable("sync page failed"));
                }
                FakeMode::SyncFailsOnSecondPage => fake_sync_page(call, 2),
                _ => return Err(Status::unimplemented("fake")),
            };

            Ok(Response::new(crate::SyncMessagesResponse {
                success: true,
                error_message: String::new(),
                messages: response.messages,
                read_state: Vec::new(),
                has_more: response.has_more,
            }))
        }

        async fn get_sert_conversation(
            &self,
            _request: Request<crate::GetSertConversationRequest>,
        ) -> Result<Response<crate::GetSertConversationResponse>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn validate_read_receipt(
            &self,
            _request: Request<crate::ValidateReadReceiptRequest>,
        ) -> Result<Response<crate::ValidateReadReceiptResponse>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn mark_conversation_read(
            &self,
            _request: Request<crate::MarkConversationReadRequest>,
        ) -> Result<Response<crate::MarkConversationReadResponse>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn claim_message_identity(
            &self,
            _request: Request<crate::ClaimMessageIdentityRequest>,
        ) -> Result<Response<crate::ClaimMessageIdentityResponse>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn mirror_claim_identity(
            &self,
            _request: Request<crate::MirrorClaimIdentityRequest>,
        ) -> Result<Response<crate::MirrorClaimIdentityResponse>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn check_mirror_authority(
            &self,
            _request: Request<crate::CheckMirrorAuthorityRequest>,
        ) -> Result<Response<crate::CheckMirrorAuthorityResponse>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn publish_direct_sync(
            &self,
            _request: Request<crate::PublishDirectSyncRequest>,
        ) -> Result<Response<crate::PublishDirectSyncResponse>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn read_direct_sync(
            &self,
            _request: Request<crate::ReadDirectSyncRequest>,
        ) -> Result<Response<crate::ReadDirectSyncResponse>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn publish_room_sync(
            &self,
            _request: Request<crate::PublishRoomSyncRequest>,
        ) -> Result<Response<crate::PublishRoomSyncResponse>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn read_room_sync(
            &self,
            _request: Request<crate::ReadRoomSyncRequest>,
        ) -> Result<Response<crate::ReadRoomSyncResponse>, Status> {
            Err(Status::unimplemented("fake"))
        }
    }

    /// A v1 id whose embedded time is `millis` (+ `extra_100ns`), so ordering
    /// is explicit rather than clock-dependent.
    fn v1_at(millis: i64, extra_100ns: u32) -> Uuid {
        let context = uuid::ContextV1::new(0);
        let seconds = (millis / 1_000) as u64;
        let nanos = ((millis % 1_000) * 1_000_000) as u32 + extra_100ns;
        Uuid::new_v1(
            uuid::v1::Timestamp::from_unix(&context, seconds, nanos),
            &[9, 8, 7, 6, 5, 4],
        )
    }

    /// The smallest id this helper can mint that sorts above `cursor`.
    fn id_after(cursor: Uuid) -> Uuid {
        let (seconds, nanos) = cursor
            .get_timestamp()
            .expect("server ids are v1 timeuuids")
            .to_unix();
        let millis = seconds * 1_000 + u64::from(nanos / 1_000_000);
        v1_at(millis as i64 + 1, 0)
    }

    fn fake_sync_row(
        index: usize,
        message_id: Uuid,
        client_message_id: Option<Uuid>,
    ) -> crate::DirectMessage {
        crate::DirectMessage {
            conversation_id: "conversation".to_string(),
            message_id: message_id.to_string(),
            sender_id: "alice".to_string(),
            recipient_id: "bob".to_string(),
            message_text: format!("message {index}"),
            created_at: 1_700_000_000_000 + index as i64,
            client_message_id: client_message_id
                .map(|id| id.to_string())
                .unwrap_or_default(),
        }
    }

    /// `pages` pages of two rows each, each page saying whether more follow.
    /// The ids are strictly increasing so the gateway can page through them.
    fn fake_sync_page(page: usize, pages: usize) -> FakeSyncPage {
        let base = 1_700_000_000_000_i64;
        let messages = (0..2)
            .map(|offset| {
                let index = page * 2 + offset;
                fake_sync_row(
                    index,
                    v1_at(base + index as i64, 0),
                    // Page 0 carries a key on its first row; page 1's rows do
                    // not, which also covers the "legacy row" mapping.
                    (page == 0 && offset == 0).then(Uuid::new_v4),
                )
            })
            .collect();

        FakeSyncPage {
            messages,
            has_more: page + 1 < pages,
        }
    }

    async fn spawn_fake_server(
        mode: FakeMode,
    ) -> (
        std::net::SocketAddr,
        Arc<AtomicUsize>,
        Arc<Mutex<Vec<(String, i64, String)>>>,
        Arc<Mutex<Vec<String>>>,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake chat service");
        let address = listener.local_addr().expect("fake address");
        let attempts = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sync_cursors = Arc::new(Mutex::new(Vec::new()));
        let service = FakeChatService {
            attempts: Arc::clone(&attempts),
            seen: Arc::clone(&seen),
            sync_cursors: Arc::clone(&sync_cursors),
            mode,
        };

        let incoming = futures::stream::unfold(listener, |listener| async move {
            match listener.accept().await {
                Ok((stream, _)) => Some((Ok::<_, std::io::Error>(stream), listener)),
                Err(error) => Some((Err(error), listener)),
            }
        });

        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(crate::chat_service_server::ChatServiceServer::new(service))
                .serve_with_incoming_shutdown(incoming, async {
                    let _ = shutdown_rx.await;
                })
                .await
                .expect("fake chat service");
        });

        (address, attempts, seen, sync_cursors, shutdown_tx, handle)
    }

    #[tokio::test]
    async fn unavailable_transport_error_retries_and_persists_with_the_same_identity() {
        let (address, attempts, seen, _sync_cursors, shutdown, server) =
            spawn_fake_server(FakeMode::TransientThenSuccess).await;

        let channel = tonic::transport::Channel::from_shared(format!("http://{address}"))
            .expect("channel")
            .connect()
            .await
            .expect("connect");
        let client = crate::chat_service_client::ChatServiceClient::new(
            tonic::service::interceptor::InterceptedService::new(
                channel,
                crate::grpc_auth::ServiceAuth::new(""),
            ),
        );
        let service = PersistenceService::new(client);

        let sender = TenantUserId::new("project".to_string(), "alice".to_string());
        let receiver = TenantUserId::new("project".to_string(), "bob".to_string());
        let message_id = Uuid::now_v1(&[1, 2, 3, 4, 5, 6]);
        let client_message_id = Uuid::new_v4();
        let timestamp = 1_700_000_000_000;

        let (respond_to, response) = oneshot::channel();
        service.submit_persist_direct_message(DirectMessageWrite {
            sender,
            receiver,
            content: "hello".to_string(),
            message_id,
            client_message_id,
            created_at: timestamp,
            delivery_outcome: None,
            respond_to: Some(respond_to),
        });

        let ack = tokio::time::timeout(std::time::Duration::from_secs(5), response)
            .await
            .expect("ack timeout")
            .expect("ack channel");
        assert!(matches!(ack.status, MessageStatus::Persisted));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(ack.timestamp, timestamp);

        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 2);
            assert!(seen.iter().all(|entry| {
                entry.0 == message_id.to_string()
                    && entry.1 == timestamp
                    && entry.2 == client_message_id.to_string()
            }));
        }

        let _ = shutdown.send(());
        server.await.expect("server");
    }
    async fn service_for(address: std::net::SocketAddr) -> PersistenceService {
        let channel = tonic::transport::Channel::from_shared(format!("http://{address}"))
            .expect("channel")
            .connect()
            .await
            .expect("connect");
        let client = crate::chat_service_client::ChatServiceClient::new(
            tonic::service::interceptor::InterceptedService::new(
                channel,
                crate::grpc_auth::ServiceAuth::new(""),
            ),
        );
        PersistenceService::new(client)
    }

    fn dm_write(
        message_id: Uuid,
        client_message_id: Uuid,
        timestamp: i64,
        respond_to: oneshot::Sender<MessageAckResponse>,
    ) -> DirectMessageWrite {
        DirectMessageWrite {
            sender: TenantUserId::new("project".to_string(), "alice".to_string()),
            receiver: TenantUserId::new("project".to_string(), "bob".to_string()),
            content: "hello".to_string(),
            message_id,
            client_message_id,
            created_at: timestamp,
            delivery_outcome: None,
            respond_to: Some(respond_to),
        }
    }

    #[tokio::test]
    async fn permanent_failure_ack_is_not_retryable() {
        let (address, attempts, _seen, _sync_cursors, shutdown, server) =
            spawn_fake_server(FakeMode::Permanent).await;
        let service = service_for(address).await;

        let message_id = Uuid::now_v1(&[1, 2, 3, 4, 5, 6]);
        let client_message_id = Uuid::new_v4();
        let timestamp = 1_700_000_000_000;
        let (respond_to, response) = oneshot::channel();
        service.submit_persist_direct_message(dm_write(
            message_id,
            client_message_id,
            timestamp,
            respond_to,
        ));

        let ack = tokio::time::timeout(std::time::Duration::from_secs(5), response)
            .await
            .expect("ack timeout")
            .expect("ack channel");
        assert!(matches!(ack.status, MessageStatus::Failed(_)));
        assert!(!ack.retryable, "permanent rejection must not be retryable");
        assert_eq!(ack.message_id, message_id);
        assert_eq!(ack.timestamp, timestamp);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        let _ = shutdown.send(());
        server.await.expect("server");
    }

    #[tokio::test]
    async fn exhausted_transient_failure_ack_is_retryable() {
        let (address, attempts, _seen, _sync_cursors, shutdown, server) =
            spawn_fake_server(FakeMode::AlwaysUnavailable).await;
        let service = service_for(address).await;

        let message_id = Uuid::now_v1(&[1, 2, 3, 4, 5, 6]);
        let client_message_id = Uuid::new_v4();
        let timestamp = 1_700_000_000_000;
        let (respond_to, response) = oneshot::channel();
        service.submit_persist_direct_message(dm_write(
            message_id,
            client_message_id,
            timestamp,
            respond_to,
        ));

        let ack = tokio::time::timeout(std::time::Duration::from_secs(5), response)
            .await
            .expect("ack timeout")
            .expect("ack channel");
        assert!(matches!(ack.status, MessageStatus::Failed(_)));
        assert!(ack.retryable, "exhausted transient failure is retryable");
        assert_eq!(ack.message_id, message_id);
        assert_eq!(ack.timestamp, timestamp);
        assert_eq!(attempts.load(Ordering::SeqCst), 3);

        let _ = shutdown.send(());
        server.await.expect("server");
    }

    #[tokio::test]
    async fn malformed_server_message_id_is_permanent_and_returns_no_rows() {
        let (address, _attempts, _seen, _sync_cursors, shutdown, server) =
            spawn_fake_server(FakeMode::InvalidHistory).await;
        let service = service_for(address).await;

        let (respond_to, response) = oneshot::channel();
        service.submit_get_paginated_messages(
            "project".to_string(),
            "alice".to_string(),
            None,
            "conversation".to_string(),
            respond_to,
        );

        let result = tokio::time::timeout(std::time::Duration::from_secs(5), response)
            .await
            .expect("history timeout")
            .expect("history channel");
        let error = result.expect_err("invalid id must fail the request");
        assert!(
            error.contains("invalid message_id"),
            "unexpected error: {error}"
        );

        let _ = shutdown.send(());
        server.await.expect("server");
    }

    fn response_row(message_id: Uuid) -> ResponseDirectMessage {
        ResponseDirectMessage {
            conversation_id: "conversation".to_string(),
            message_id,
            sender_id: "alice".to_string(),
            recipient_id: "bob".to_string(),
            message_text: "hi".to_string(),
            created_at: 0,
            client_message_id: None,
        }
    }

    /// A pair of v1 ids exactly one 32-bit `time_low` wrap apart: the second is
    /// newer, yet its text sorts *below* the first's.
    fn time_low_wrap_pair() -> (Uuid, Uuid) {
        const TICKS_PER_MS: u64 = 10_000;
        const GREGORIAN_OFFSET_SECS: u64 = 12_219_292_800;
        // Just under one 32-bit `time_low` period (429 496.7296 ms). The
        // later id's `time_low` is then 7 296 lower than the earlier one's, so
        // its text sorts below while its timestamp is newer.
        const WRAP_MS: i64 = 429_496;

        let ticks_at_zero = GREGORIAN_OFFSET_SECS * 10_000_000;
        let base = ticks_at_zero % (u64::from(u32::MAX) + 1);
        let ms_to_wrap = ((u64::from(u32::MAX) + 1) - base).div_ceil(TICKS_PER_MS);

        let early = v1_at(ms_to_wrap as i64 - 1, 0);
        let late = v1_at(ms_to_wrap as i64 - 1 + WRAP_MS, 0);
        (early, late)
    }

    fn timestamp_key(id: Uuid) -> (u64, u32) {
        id.get_timestamp()
            .expect("test ids are v1 timeuuids")
            .to_unix()
    }

    #[test]
    fn sync_cursor_advances_by_time_not_by_text() {
        let (early, late) = time_low_wrap_pair();

        // The premise: `late` is newer by timestamp, but sorts lower as text,
        // because `time_low` wrapped between them.
        assert!(timestamp_key(late) > timestamp_key(early));
        assert!(
            early.to_string() > late.to_string(),
            "text order must invert for this pair, otherwise the test proves nothing"
        );

        // The cursor follows the timestamp.
        assert_eq!(
            advance_sync_cursor(early, &[response_row(late)]),
            Some(late),
            "a text comparison would have refused to advance past a newer id"
        );

        // And it never moves backwards.
        assert_eq!(advance_sync_cursor(late, &[response_row(early)]), None);
        // An empty page cannot advance.
        assert_eq!(advance_sync_cursor(early, &[]), None);
        // A page that repeats the cursor is not progress.
        assert_eq!(advance_sync_cursor(early, &[response_row(early)]), None);
    }

    #[tokio::test]
    async fn sync_pages_until_the_server_reports_no_more() {
        let (address, _attempts, _seen, sync_cursors, shutdown, server) =
            spawn_fake_server(FakeMode::SyncTwoPages).await;
        let service = service_for(address).await;

        let initial_cursor = v1_at(1_699_999_999_000, 0);
        let (respond_to, response) = oneshot::channel();
        service.submit_sync_messages(
            "project".to_string(),
            "alice".to_string(),
            "conversation".to_string(),
            initial_cursor,
            respond_to,
        );

        let payload = tokio::time::timeout(Duration::from_secs(5), response)
            .await
            .expect("sync timeout")
            .expect("sync channel")
            .expect("sync succeeds");

        // Both pages are in the single payload the client will receive; the
        // frame format is unchanged except for the additive `has_more` flag.
        assert_eq!(payload.messages.len(), 4);
        assert!(
            !payload.has_more,
            "the server said the second page was the end"
        );

        // The stored claim key travels through the page loop for the row that
        // has one and stays absent for the rows that do not.
        assert!(payload.messages[0].client_message_id.is_some());
        assert_eq!(payload.messages[1].client_message_id, None);

        let cursors = sync_cursors.lock().unwrap().clone();
        assert_eq!(cursors.len(), 2, "one RPC per page");
        assert_eq!(cursors[0], initial_cursor.to_string());
        assert_eq!(
            cursors[1],
            payload.messages[1].message_id.to_string(),
            "the second page must start at the first page's last id"
        );

        let _ = shutdown.send(());
        server.await.expect("server");
    }

    #[tokio::test]
    async fn sync_stops_at_the_page_budget_and_reports_more() {
        let (address, attempts, _seen, sync_cursors, shutdown, server) =
            spawn_fake_server(FakeMode::SyncAlwaysMore).await;
        let service = service_for(address).await;

        let (respond_to, response) = oneshot::channel();
        service.submit_sync_messages(
            "project".to_string(),
            "alice".to_string(),
            "conversation".to_string(),
            v1_at(1_699_999_999_000, 0),
            respond_to,
        );

        let payload = tokio::time::timeout(Duration::from_secs(5), response)
            .await
            .expect("sync timeout")
            .expect("sync channel")
            .expect("a bounded partial result is still a success");

        assert_eq!(
            attempts.load(Ordering::SeqCst),
            SYNC_MAX_PAGES,
            "the page budget, not the backlog, bounds the job"
        );
        assert_eq!(
            payload.messages.len(),
            SYNC_MAX_PAGES * 2,
            "every fetched page must be in the payload"
        );
        assert!(
            payload.has_more,
            "an endless backlog must be reported to the client, never silently dropped"
        );

        // Every page advanced, so nothing was fetched twice.
        let cursors: Vec<Uuid> = sync_cursors
            .lock()
            .unwrap()
            .iter()
            .map(|cursor| Uuid::parse_str(cursor).expect("cursor is a uuid"))
            .collect();
        assert_eq!(cursors.len(), SYNC_MAX_PAGES);
        for pair in cursors.windows(2) {
            assert!(
                timestamp_key(pair[1]) > timestamp_key(pair[0]),
                "each page must start above the previous page"
            );
        }

        let _ = shutdown.send(());
        server.await.expect("server");
    }

    #[tokio::test]
    async fn sync_returns_the_pages_already_fetched_when_a_later_page_fails() {
        let (address, attempts, _seen, _sync_cursors, shutdown, server) =
            spawn_fake_server(FakeMode::SyncFailsOnSecondPage).await;
        let service = service_for(address).await;

        let (respond_to, response) = oneshot::channel();
        service.submit_sync_messages(
            "project".to_string(),
            "alice".to_string(),
            "conversation".to_string(),
            v1_at(1_699_999_999_000, 0),
            respond_to,
        );

        let payload = tokio::time::timeout(Duration::from_secs(5), response)
            .await
            .expect("sync timeout")
            .expect("sync channel")
            .expect("page one is a usable answer even though page two failed");

        assert_eq!(
            payload.messages.len(),
            2,
            "the rows fetched before the failure must not be thrown away"
        );
        assert!(
            payload.has_more,
            "a truncated catch-up must be reported as incomplete"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        let _ = shutdown.send(());
        server.await.expect("server");
    }
}
