use crate::actors::{message_router::RouterMessage, user_session::handlers, uuid_util::NODE_ID};
use crate::chat::ChatMessage;
use crate::metrics::Metrics;
use crate::tenant::TenantUserId;
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures::{SinkExt, StreamExt};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot};
use tracing::{debug, error};

const QUERY_TIMEOUT: Duration = Duration::from_secs(10);
const WS_PING_INTERVAL: Duration = Duration::from_secs(30);
const WS_READ_TIMEOUT: Duration = Duration::from_secs(90);

pub struct UserSession {
    tenant_user_id: TenantUserId,
    socket: WebSocket,
    router_sender: mpsc::Sender<RouterMessage>,
    session_receiver: mpsc::Receiver<ChatMessage>,
    session_sender: mpsc::Sender<ChatMessage>,
    drain_rx: broadcast::Receiver<()>,
}

impl UserSession {
    pub async fn new(
        tenant_user_id: TenantUserId,
        socket: WebSocket,
        router_sender: mpsc::Sender<RouterMessage>,
        drain_rx: broadcast::Receiver<()>,
    ) -> Result<Self, String> {
        // get a better number
        const CHANNEL_BUFFER_SIZE: usize = 100;
        let (session_sender, session_receiver) = mpsc::channel(CHANNEL_BUFFER_SIZE);

        // Register with the message router
        let (respond_to, response) = oneshot::channel();
        let register_msg = RouterMessage::RegisterUser {
            tenant_user_id: tenant_user_id.clone(),
            sender: session_sender.clone(),
            respond_to,
        };

        if router_sender.send(register_msg).await.is_err() {
            return Err("Failed to communicate with message router".to_string());
        }

        match response.await {
            Ok(Ok(())) => {
                debug!("User {} registered successfully", tenant_user_id);
            }
            Ok(Err(e)) => {
                return Err(e);
            }
            Err(_) => {
                return Err("Router response channel closed".to_string());
            }
        }

        Ok(Self {
            tenant_user_id,
            socket,
            router_sender,
            session_receiver,
            session_sender,
            drain_rx,
        })
    }

    pub async fn run(self) {
        let (mut ws_sender, mut ws_receiver) = self.socket.split();

        let router_sender = self.router_sender.clone();
        let session_sender_for_rooms = self.session_sender.clone();
        let mut session_receiver = self.session_receiver;
        let mut drain_rx = self.drain_rx;

        let (ack_sender, mut ack_receiver) = mpsc::channel::<ChatMessage>(100);

        // Heartbeat: ping the client periodically so half-open connections
        // (NAT timeouts, network partitions) are eventually detected when the
        // client stops responding with pongs.
        let mut ping_interval = tokio::time::interval(WS_PING_INTERVAL);
        ping_interval.tick().await;

        // Task to handle outgoing messages (from session to WebSocket)
        let tenant_user_id_clone = self.tenant_user_id.clone();
        let mut send_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    // Handle regular messages from session_receiver
                    message = session_receiver.recv() => {
                        match message {
                            Some(msg) => {
                                match serde_json::to_string(&msg) {
                                    Ok(json) => {
                                        if ws_sender.send(Message::Text(json.into())).await.is_err() {
                                            debug!(
                                                "WebSocket send failed for user {}, likely disconnected",
                                                tenant_user_id_clone
                                            );
                                            break;
                                        }
                                        Metrics::websocket_message_sent();
                                    }
                                    Err(e) => {
                                        error!("Failed to serialize message for {}: {}", tenant_user_id_clone, e);
                                    }
                                }
                            }
                            None => break, // Channel closed
                        }
                    }
                    // Handle acknowledgment messages
                    ack_message = ack_receiver.recv() => {
                        match ack_message {
                            Some(msg) => {
                                match serde_json::to_string(&msg) {
                                    Ok(json) => {
                                        if ws_sender.send(Message::Text(json.into())).await.is_err() {
                                            debug!(
                                                "WebSocket send failed for user {}, likely disconnected",
                                                tenant_user_id_clone
                                            );
                                            break;
                                        }
                                    }
                                    Err(e) => {
                                        error!("Failed to serialize ack message for {}: {}", tenant_user_id_clone, e);
                                    }
                                }
                            }
                            None => break, // Channel closed
                        }
                    }
                    _ = ping_interval.tick() => {
                        if ws_sender
                            .send(Message::Ping(Default::default()))
                            .await
                            .is_err()
                        {
                            debug!(
                                "WebSocket ping failed for user {}, likely disconnected",
                                tenant_user_id_clone
                            );
                            break;
                        }
                    }
                    drain = drain_rx.recv() => {
                        match drain {
                            Ok(()) => {
                                // Graceful shutdown: tell the client we are
                                // going away, then close the session so the
                                // connection drains and UnregisterUser runs.
                                debug!(
                                    "Server shutdown, closing session for {}",
                                    tenant_user_id_clone
                                );
                                let _ = ws_sender
                                    .send(Message::Close(Some(CloseFrame {
                                        code: 1001, // going away
                                        reason: "server shutdown".into(),
                                    })))
                                    .await;
                            }
                            Err(_) => {
                                // Sender dropped or lagged; the session is
                                // ending either way.
                                debug!(
                                    "Drain signal lost for {}, closing session",
                                    tenant_user_id_clone
                                );
                            }
                        }
                        break;
                    }
                }
            }
        });

        // Task to handle incoming messages (from WebSocket to router)
        let tenant_user_id_clone = self.tenant_user_id.clone();
        let router_sender_clone = router_sender.clone();

        let mut recv_task = tokio::spawn(async move {
            // One bucket per connection: a client that floods is cut off
            // without affecting other sessions sharing the process.
            let mut bucket = crate::ratelimit::TokenBucket::new();

            loop {
                let frame = tokio::time::timeout(WS_READ_TIMEOUT, ws_receiver.next()).await;

                let text = match frame {
                    Err(_) => {
                        debug!(
                            "WebSocket read timed out for {}, closing session",
                            tenant_user_id_clone
                        );
                        break;
                    }
                    Ok(None) => break,
                    Ok(Some(Err(e))) => {
                        debug!("WebSocket error for {}: {}", tenant_user_id_clone, e);
                        break;
                    }
                    Ok(Some(Ok(Message::Close(_)))) => break,
                    Ok(Some(Ok(Message::Text(text)))) => text,
                    Ok(Some(Ok(_))) => continue, // Ping/Pong/Binary
                };

                if !bucket.try_consume() {
                    Metrics::websocket_message_dropped("rate_limited");
                    debug!(
                        "Rate limit exceeded for {}, closing session",
                        tenant_user_id_clone
                    );
                    break;
                }

                match serde_json::from_str::<ChatMessage>(&text) {
                    Ok(ChatMessage::SendDirectMessage {
                        conversation_id: _,
                        to,
                        content,
                        client_message_id,
                    }) => {
                        if let Err(reason) =
                            crate::validate::validate_direct_message(&to.user_id, &content)
                        {
                            Metrics::websocket_message_dropped("invalid_input");
                            let _ = ack_sender
                                .send(ChatMessage::MessageAck {
                                    client_message_id,
                                    message_id: uuid::Uuid::now_v1(&NODE_ID),
                                    timestamp: chrono::Utc::now().timestamp_millis(),
                                    status: crate::chat::MessageStatus::Failed(reason.to_string()),
                                })
                                .await;
                            continue;
                        }

                        if let Err(e) = handlers::handle_direct_message(
                            tenant_user_id_clone.clone(),
                            to,
                            content,
                            client_message_id,
                            &router_sender_clone,
                            &ack_sender,
                        )
                        .await
                        {
                            error!("Failed to handle direct message: {}", e);
                        }
                    }
                    Ok(ChatMessage::MarkConversationRead {
                        conversation_id,
                        through_message_id,
                    }) => {
                        if crate::validate::validate_conversation_id(&conversation_id).is_err() {
                            Metrics::websocket_message_dropped("invalid_input");
                            let _ = ack_sender
                                .send(ChatMessage::ReadReceiptAck {
                                    conversation_id,
                                    through_message_id,
                                    status: crate::chat::ReadReceiptStatus::Failed(
                                        "invalid conversation_id".to_string(),
                                    ),
                                })
                                .await;
                            continue;
                        }

                        #[cfg(feature = "persistence")]
                        {
                            if let Err(e) = handlers::handle_mark_conversation_read(
                                tenant_user_id_clone.clone(),
                                conversation_id,
                                through_message_id,
                                &router_sender_clone,
                                &ack_sender,
                            )
                            .await
                            {
                                error!("Failed to handle read receipt: {}", e);
                            }
                        }

                        // Read receipts are intentionally Scylla-only; saying
                        // so is better than silently pretending they worked.
                        #[cfg(not(feature = "persistence"))]
                        {
                            let _ = ack_sender
                                .send(ChatMessage::ReadReceiptAck {
                                    conversation_id,
                                    through_message_id,
                                    status: crate::chat::ReadReceiptStatus::Failed(
                                        "read receipts require the persistence backend".to_string(),
                                    ),
                                })
                                .await;
                        }
                    }
                    #[cfg(feature = "persistence")]
                    Ok(ChatMessage::GetPaginatedMessages {
                        project_id: _,
                        message_id,
                        conversation_id,
                    }) => {
                        // Reject malformed ids before they reach the database.
                        if crate::validate::validate_conversation_id(&conversation_id).is_err() {
                            Metrics::websocket_message_dropped("invalid_input");
                            let _ = ack_sender
                                .send(ChatMessage::ChatHistoryResponse {
                                    messages: Vec::new(),
                                    has_more: false,
                                    next_cursor: None,
                                    read_state: Vec::new(),
                                })
                                .await;
                            continue;
                        }

                        // Tenant isolation: never trust the client-supplied
                        // project_id; always query within the authenticated
                        // tenant.
                        let project_id = tenant_user_id_clone.project_id.clone();
                        let caller_user_id = tenant_user_id_clone.user_id.clone();
                        let (respond_to, response) = oneshot::channel();
                        let router_msg = RouterMessage::GetPaginatedMessages {
                            project_id,
                            caller_user_id,
                            message_id,
                            conversation_id,
                            respond_to,
                        };

                        if router_sender_clone.send(router_msg).await.is_err() {
                            error!("Failed to send chat history request to router");
                        } else {
                            let ack_sender_clone = ack_sender.clone();
                            tokio::spawn(async move {
                                match tokio::time::timeout(QUERY_TIMEOUT, response).await {
                                    Ok(Ok(Ok(paginated_response))) => {
                                        let response_msg = ChatMessage::ChatHistoryResponse {
                                            messages: paginated_response.messages,
                                            has_more: paginated_response.has_more,
                                            next_cursor: paginated_response.next_cursor.and_then(
                                                |cursor| uuid::Uuid::parse_str(&cursor).ok(),
                                            ),
                                            read_state: paginated_response.read_state,
                                        };
                                        let _ = ack_sender_clone.send(response_msg).await;
                                    }
                                    Ok(Ok(Err(e))) => {
                                        error!("Failed to get chat history: {}", e);
                                    }
                                    Ok(Err(_)) => {
                                        error!("Chat history request channel closed");
                                    }
                                    Err(_) => {
                                        error!("Chat history request timed out");
                                        let _ = ack_sender_clone
                                            .send(ChatMessage::ChatHistoryResponse {
                                                messages: Vec::new(),
                                                has_more: false,
                                                next_cursor: None,
                                                read_state: Vec::new(),
                                            })
                                            .await;
                                    }
                                }
                            });
                        }
                    }

                    Ok(ChatMessage::RoomMessage {
                        room_id,
                        from,
                        content,
                        message_id,
                    }) => {
                        if let Err(reason) =
                            crate::validate::validate_room_message(&room_id, &content)
                        {
                            Metrics::websocket_message_dropped("invalid_input");
                            let _ = ack_sender
                                .send(ChatMessage::MessageAck {
                                    client_message_id: message_id,
                                    message_id: uuid::Uuid::now_v1(&NODE_ID),
                                    timestamp: chrono::Utc::now().timestamp_millis(),
                                    status: crate::chat::MessageStatus::Failed(reason.to_string()),
                                })
                                .await;
                            continue;
                        }

                        if let Err(e) = handlers::handle_room_message(
                            tenant_user_id_clone.clone(),
                            room_id,
                            from,
                            content,
                            message_id,
                            &router_sender_clone,
                            &ack_sender,
                        )
                        .await
                        {
                            error!("Failed to handle room message: {}", e);
                        }
                    }
                    Ok(ChatMessage::JoinRoom { room_id }) => {
                        if crate::validate::validate_id(&room_id).is_err() {
                            Metrics::websocket_message_dropped("invalid_input");
                            continue;
                        }

                        let (respond_to, _) = oneshot::channel();
                        let router_msg = RouterMessage::JoinRoom {
                            tenant_user_id: tenant_user_id_clone.clone(),
                            room_id,
                            sender: session_sender_for_rooms.clone(),
                            respond_to,
                        };

                        if router_sender_clone.send(router_msg).await.is_err() {
                            error!("Failed to send join room request to router");
                        }
                    }

                    #[cfg(feature = "persistence")]
                    Ok(ChatMessage::SyncMessages {
                        project_id: _,
                        conversation_id,
                        message_id,
                    }) => {
                        if crate::validate::validate_conversation_id(&conversation_id).is_err() {
                            Metrics::websocket_message_dropped("invalid_input");
                            let _ = ack_sender
                                .send(ChatMessage::SyncMessagesResponse {
                                    messages: Vec::new(),
                                    read_state: Vec::new(),
                                })
                                .await;
                            continue;
                        }

                        // Tenant isolation: never trust the client-supplied
                        // project_id; always query within the authenticated
                        // tenant.
                        let project_id = tenant_user_id_clone.project_id.clone();
                        let caller_user_id = tenant_user_id_clone.user_id.clone();
                        let (respond_to, response) = oneshot::channel();
                        let router_msg = RouterMessage::SyncMessages {
                            project_id,
                            caller_user_id,
                            conversation_id,
                            message_id,
                            respond_to,
                        };

                        if router_sender_clone.send(router_msg).await.is_err() {
                            error!("Failed to send sync messages request to router");
                        } else {
                            let ack_sender_clone = ack_sender.clone();
                            tokio::spawn(async move {
                                match tokio::time::timeout(QUERY_TIMEOUT, response).await {
                                    Ok(Ok(Ok((messages, read_state)))) => {
                                        let response_msg = ChatMessage::SyncMessagesResponse {
                                            messages,
                                            read_state,
                                        };
                                        let _ = ack_sender_clone.send(response_msg).await;
                                    }
                                    Ok(Ok(Err(e))) => {
                                        error!("Failed to sync messages: {}", e);
                                    }
                                    Ok(Err(_)) => {
                                        error!("Sync messages request channel closed");
                                    }
                                    Err(_) => {
                                        error!("Sync messages request timed out");
                                        let _ = ack_sender_clone
                                            .send(ChatMessage::SyncMessagesResponse {
                                                messages: Vec::new(),
                                                read_state: Vec::new(),
                                            })
                                            .await;
                                    }
                                }
                            });
                        }
                    }
                    Ok(_) => {
                        // Ignore other message types from clients for now
                    }
                    Err(e) => {
                        error!(
                            "Failed to parse message from {}: {}",
                            tenant_user_id_clone, e
                        );
                    }
                }
            }
        });

        // Wait for either task to complete
        tokio::select! {
            _ = &mut send_task => {
                debug!("Send task completed for user {}", self.tenant_user_id);
                recv_task.abort();
            }
            _ = &mut recv_task => {
                debug!("Receive task completed for user {}", self.tenant_user_id);
                send_task.abort();
            }
        }

        // Unregister from router
        let unregister_msg = RouterMessage::UnregisterUser {
            tenant_user_id: self.tenant_user_id.clone(),
        };
        let _ = router_sender.send(unregister_msg).await;

        Metrics::websocket_disconnected();

        debug!("User session ended for {}", self.tenant_user_id);
    }
}
