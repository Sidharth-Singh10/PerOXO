use crate::actors::{message_router::RouterMessage, uuid_util::NODE_ID};
use crate::chat::{ChatMessage, MessageStatus};
use crate::metrics::Metrics;
use crate::tenant::TenantUserId;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error};
use uuid::Uuid;

const PERSIST_ACK_TIMEOUT: Duration = Duration::from_secs(20);

/// A read receipt is only acknowledged after validation and the durable
/// write, so it gets its own budget rather than the message-ack one.
#[cfg(feature = "persistence")]
const READ_RECEIPT_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn handle_direct_message(
    user_token: TenantUserId,
    to: TenantUserId,
    content: String,
    client_message_id: Uuid,
    router_sender: &mpsc::Sender<RouterMessage>,
    ack_sender: &mpsc::Sender<ChatMessage>,
) -> Result<(), Box<dyn std::error::Error>> {
    Metrics::websocket_message_received();

    let server_message_id = Uuid::now_v1(&NODE_ID);

    // Tenant isolation: a sender may only message users inside its own
    // project. Cross-tenant payloads are rejected with an explicit Failed
    // ack instead of being forwarded to the router.
    if to.project_id != user_token.project_id {
        error!(
            "User {} attempted cross-tenant message to {}",
            user_token, to
        );
        let ack_message = ChatMessage::MessageAck {
            client_message_id,
            message_id: server_message_id,
            timestamp: chrono::Utc::now().timestamp_millis(),
            status: MessageStatus::Failed("Cross-tenant recipient rejected".to_string()),
        };
        let _ = ack_sender.send(ack_message).await;
        return Ok(());
    }

    let (respond_to, response) = oneshot::channel();

    let router_msg = RouterMessage::SendDirectMessage {
        from: user_token.clone(),
        to,
        content,
        message_id: server_message_id,
        respond_to: Some(respond_to),
    };

    if router_sender.send(router_msg).await.is_err() {
        error!("Failed to send message to router for user {}", user_token);
        return Err("Router communication failed".into());
    }

    let ack_sender_clone = ack_sender.clone();
    tokio::spawn(async move {
        match tokio::time::timeout(PERSIST_ACK_TIMEOUT, response).await {
            Ok(Ok(ack_response)) => {
                let ack_message = ChatMessage::MessageAck {
                    client_message_id,
                    message_id: ack_response.message_id,
                    timestamp: ack_response.timestamp,
                    status: ack_response.status,
                };

                if let Err(e) = ack_sender_clone.send(ack_message).await {
                    error!("Failed to send acknowledgment message: {}", e);
                }
            }
            Ok(Err(_)) => {
                debug!("Persistence response channel closed before ack");
            }
            Err(_) => {
                error!(
                    "Persistence ack timed out for message {}",
                    server_message_id
                );
                let ack_message = ChatMessage::MessageAck {
                    client_message_id,
                    message_id: server_message_id,
                    timestamp: chrono::Utc::now().timestamp_millis(),
                    status: crate::chat::MessageStatus::Failed("Persistence timeout".to_string()),
                };
                let _ = ack_sender_clone.send(ack_message).await;
            }
        }
    });

    debug!(
        "Direct message handled successfully for user {}",
        user_token
    );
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
    user_id: TenantUserId,
    room_id: String,
    from: TenantUserId,
    content: String,
    client_message_id: uuid::Uuid,
    router_sender: &mpsc::Sender<RouterMessage>,
    ack_sender: &mpsc::Sender<ChatMessage>,
) -> Result<(), String> {
    if from != user_id {
        return Err("User ID mismatch".to_string());
    }

    let server_message_id = Uuid::now_v1(&NODE_ID);

    let (respond_to, response) = oneshot::channel();
    let router_msg = RouterMessage::SendRoomMessage {
        room_id,
        from,
        content,
        message_id: server_message_id,
        respond_to: Some(respond_to),
    };

    router_sender
        .send(router_msg)
        .await
        .map_err(|_| "Failed to send to router".to_string())?;

    let ack_sender = ack_sender.clone();
    tokio::spawn(async move {
        match tokio::time::timeout(PERSIST_ACK_TIMEOUT, response).await {
            Ok(Ok(ack_response)) => {
                let ack_msg = ChatMessage::MessageAck {
                    client_message_id,
                    message_id: ack_response.message_id,
                    timestamp: ack_response.timestamp,
                    status: ack_response.status,
                };
                let _ = ack_sender.send(ack_msg).await;
            }
            Ok(Err(_)) => {
                debug!("Room persistence response channel closed before ack");
            }
            Err(_) => {
                error!(
                    "Room persistence ack timed out for message {}",
                    server_message_id
                );
                let ack_msg = ChatMessage::MessageAck {
                    client_message_id,
                    message_id: server_message_id,
                    timestamp: chrono::Utc::now().timestamp_millis(),
                    status: crate::chat::MessageStatus::Failed("Persistence timeout".to_string()),
                };
                let _ = ack_sender.send(ack_msg).await;
            }
        }
    });

    Ok(())
}
