use crate::actors::message_router::RouterMessage;
use crate::actors::user_session::acceptance::{
    AcceptanceCapability, SessionCapabilities, WAL_EVENTS_V1,
};
use crate::actors::user_session::handlers;
use crate::actors::user_session::identity::{ClaimKey, IdentityClaimer};
use crate::actors::user_session::local_authority::LocalDirectAuthority;
use crate::chat::{ChatMessage, LocallyAcceptedSemantics};
use crate::metrics::Metrics;
use crate::tenant::TenantUserId;
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures::{SinkExt, StreamExt};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Semaphore, broadcast, mpsc, oneshot};
use tracing::{debug, error};

const QUERY_TIMEOUT: Duration = Duration::from_secs(10);
const DIRECT_SYNC_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_DIRECT_SYNC_CURSOR_BYTES: usize = 1024;
const MAX_DIRECT_SYNC_LIMIT: i32 = 200;
const ROOM_SYNC_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ROOM_SYNC_CURSOR_BYTES: usize = 1024;
const MAX_ROOM_SYNC_LIMIT: i32 = 200;
const LOCAL_ROOM_AUTH_TIMEOUT: Duration = Duration::from_secs(5);
const WS_PING_INTERVAL: Duration = Duration::from_secs(30);
const WS_READ_TIMEOUT: Duration = Duration::from_secs(90);

/// Reject a direct message that can never be delivered (self or cross-tenant)
/// before the identity claim. No canonical id exists yet, so the rejection ack
/// uses nil/0 rather than inventing a server id.
async fn reject_invalid_direct_recipient(
    ack_sender: &mpsc::Sender<ChatMessage>,
    client_message_id: uuid::Uuid,
    to: &TenantUserId,
    authenticated: &TenantUserId,
) -> bool {
    let reason = if to.user_id == authenticated.user_id {
        "Cannot message self"
    } else if to.project_id != authenticated.project_id {
        "Cross-tenant recipient rejected"
    } else {
        return false;
    };

    let _ = ack_sender
        .send(ChatMessage::failed_message_ack(
            client_message_id,
            uuid::Uuid::nil(),
            0,
            reason,
            false,
            None,
        ))
        .await;
    true
}

/// Reject a room frame whose client-supplied `from` is not the authenticated
/// session user. This runs before the identity claim and before any router
/// send, so a forged sender cannot allocate a claim or reach a room.
async fn reject_room_sender_mismatch(
    ack_sender: &mpsc::Sender<ChatMessage>,
    client_message_id: uuid::Uuid,
    from: &TenantUserId,
    authenticated: &TenantUserId,
) -> bool {
    if from == authenticated {
        return false;
    }

    let _ = ack_sender
        .send(ChatMessage::failed_message_ack(
            client_message_id,
            uuid::Uuid::nil(),
            0,
            "User ID mismatch",
            false,
            None,
        ))
        .await;
    true
}

fn direct_sync_error(code: &'static str) -> ChatMessage {
    ChatMessage::DirectSyncV1Response {
        messages: Vec::new(),
        next_cursor: Vec::new(),
        has_more: false,
        error: Some(code.to_string()),
    }
}

fn map_direct_sync_response(
    response: crate::ReadDirectSyncResponse,
) -> Result<ChatMessage, &'static str> {
    let mut messages = Vec::with_capacity(response.messages.len());
    for message in response.messages {
        let message_id = uuid::Uuid::parse_str(&message.message_id)
            .map_err(|_| "direct_sync_invalid_response")?;
        let client_message_id = if message.client_message_id.is_empty() {
            None
        } else {
            Some(
                uuid::Uuid::parse_str(&message.client_message_id)
                    .map_err(|_| "direct_sync_invalid_response")?,
            )
        };
        messages.push(crate::chat::ResponseDirectMessage {
            conversation_id: message.conversation_id,
            message_id,
            sender_id: message.sender_id,
            recipient_id: message.recipient_id,
            message_text: message.message_text,
            created_at: message.created_at,
            client_message_id,
        });
    }

    Ok(ChatMessage::DirectSyncV1Response {
        messages,
        next_cursor: response.next_cursor,
        has_more: response.has_more,
        error: None,
    })
}

fn room_sync_error(code: &'static str) -> ChatMessage {
    ChatMessage::RoomSyncV1Response {
        messages: Vec::new(),
        next_cursor: Vec::new(),
        has_more: false,
        error: Some(code.to_string()),
    }
}

fn map_room_sync_response(
    response: crate::ReadRoomSyncResponse,
) -> Result<ChatMessage, &'static str> {
    let mut messages = Vec::with_capacity(response.messages.len());
    for message in response.messages {
        let message_id =
            uuid::Uuid::parse_str(&message.message_id).map_err(|_| "room_sync_invalid_response")?;
        let client_message_id = if message.client_message_id.is_empty() {
            None
        } else {
            Some(
                uuid::Uuid::parse_str(&message.client_message_id)
                    .map_err(|_| "room_sync_invalid_response")?,
            )
        };
        messages.push(crate::chat::ResponseRoomMessage {
            room_id: message.room_id,
            message_id,
            sender_id: message.sender_id,
            content: message.content,
            created_at: message.created_at,
            client_message_id,
        });
    }

    Ok(ChatMessage::RoomSyncV1Response {
        messages,
        next_cursor: response.next_cursor,
        has_more: response.has_more,
        error: None,
    })
}

pub struct UserSession {
    tenant_user_id: TenantUserId,
    socket: WebSocket,
    router_sender: mpsc::Sender<RouterMessage>,
    session_receiver: mpsc::Receiver<ChatMessage>,
    session_sender: mpsc::Sender<ChatMessage>,
    drain_rx: broadcast::Receiver<()>,
    identity_claimer: Arc<dyn IdentityClaimer>,
    local_authority: Option<Arc<LocalDirectAuthority>>,
}

impl UserSession {
    pub async fn new(
        tenant_user_id: TenantUserId,
        socket: WebSocket,
        router_sender: mpsc::Sender<RouterMessage>,
        drain_rx: broadcast::Receiver<()>,
        identity_claimer: Arc<dyn IdentityClaimer>,
        local_authority: Option<Arc<LocalDirectAuthority>>,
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
            identity_claimer,
            local_authority,
        })
    }

    pub async fn run(self) {
        let (mut ws_sender, mut ws_receiver) = self.socket.split();

        let identity_claimer = self.identity_claimer;
        let local_authority = self.local_authority;
        // One permit per potentially outstanding persistence ack. The session
        // never spawns more than this many ack waiters; if the budget is full,
        // the ack is completed immediately as retryable and the client retry
        // resolves to the same claimed identity.
        let ack_gate = Arc::new(Semaphore::new(handlers::MAX_PENDING_ACKS_PER_SESSION));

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
        let identity_claimer = identity_claimer.clone();
        let ack_gate = ack_gate.clone();
        let local_authority = local_authority.clone();

        let mut recv_task = tokio::spawn(async move {
            let mut capabilities = SessionCapabilities::legacy();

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

                // Capabilities are session-scoped and re-read for every frame,
                // so a successful negotiation affects subsequent sends only.
                let context = handlers::SessionMessagingContext::with_capabilities(
                    &tenant_user_id_clone,
                    &router_sender_clone,
                    &ack_sender,
                    &identity_claimer,
                    &ack_gate,
                    local_authority.as_ref(),
                    capabilities,
                );

                match serde_json::from_str::<ChatMessage>(&text) {
                    Ok(ChatMessage::NegotiateCapabilities {
                        protocol_version,
                        capabilities: requested,
                    }) => {
                        let local_project = local_authority.as_ref().is_some_and(|authority| {
                            authority.project_id() == tenant_user_id_clone.project_id.as_str()
                        });
                        let accepted_wal = protocol_version == 1
                            && local_project
                            && requested
                                .iter()
                                .any(|capability| capability.as_str() == WAL_EVENTS_V1);

                        let accepted = if accepted_wal {
                            vec![WAL_EVENTS_V1.to_string()]
                        } else {
                            Vec::new()
                        };
                        let rejected: Vec<String> = requested
                            .iter()
                            .filter(|capability| !accepted.iter().any(|a| a == *capability))
                            .cloned()
                            .collect();

                        capabilities = if accepted_wal {
                            SessionCapabilities::negotiated(AcceptanceCapability::WalEventsV1)
                        } else {
                            SessionCapabilities::legacy()
                        };

                        let response = ChatMessage::CapabilitiesNegotiated {
                            protocol_version: 1,
                            accepted,
                            rejected,
                            locally_accepted: accepted_wal
                                .then_some(LocallyAcceptedSemantics::LocalJournalCommitted),
                        };
                        let _ = ack_sender.try_send(response);
                    }
                    Ok(ChatMessage::DirectSyncV1 {
                        peer_user_id,
                        cursor,
                        limit,
                    }) => {
                        let Some(local) =
                            context.local_authority_for_project(&tenant_user_id_clone.project_id)
                        else {
                            let _ =
                                ack_sender.try_send(direct_sync_error("direct_sync_not_enabled"));
                            continue;
                        };

                        if crate::validate::validate_id(&peer_user_id).is_err()
                            || peer_user_id == tenant_user_id_clone.user_id
                        {
                            let _ =
                                ack_sender.try_send(direct_sync_error("direct_sync_peer_invalid"));
                            continue;
                        }
                        if cursor.len() > MAX_DIRECT_SYNC_CURSOR_BYTES {
                            let _ = ack_sender
                                .try_send(direct_sync_error("direct_sync_cursor_too_large"));
                            continue;
                        }
                        if limit < 0 {
                            let _ =
                                ack_sender.try_send(direct_sync_error("direct_sync_limit_invalid"));
                            continue;
                        }

                        let caller_user_id = tenant_user_id_clone.user_id.clone();
                        let local = local.clone();
                        let ack_sender = ack_sender.clone();
                        tokio::spawn(async move {
                            match local
                                .read_direct_sync(
                                    &caller_user_id,
                                    &peer_user_id,
                                    cursor,
                                    limit.min(MAX_DIRECT_SYNC_LIMIT),
                                    DIRECT_SYNC_TIMEOUT,
                                )
                                .await
                            {
                                Ok(response) => {
                                    let frame = match map_direct_sync_response(response) {
                                        Ok(frame) => frame,
                                        Err(code) => direct_sync_error(code),
                                    };
                                    let _ = ack_sender.send(frame).await;
                                }
                                Err(error) => {
                                    let _ =
                                        ack_sender.send(direct_sync_error(error.as_code())).await;
                                }
                            }
                        });
                    }
                    Ok(ChatMessage::RoomSyncV1 {
                        room_id,
                        cursor,
                        limit,
                    }) => {
                        let Some(local) =
                            context.local_authority_for_project(&tenant_user_id_clone.project_id)
                        else {
                            let _ = ack_sender.try_send(room_sync_error("room_sync_not_enabled"));
                            continue;
                        };

                        if crate::validate::validate_id(&room_id).is_err() {
                            let _ = ack_sender.try_send(room_sync_error("room_sync_room_invalid"));
                            continue;
                        }
                        if cursor.len() > MAX_ROOM_SYNC_CURSOR_BYTES {
                            let _ =
                                ack_sender.try_send(room_sync_error("room_sync_cursor_too_large"));
                            continue;
                        }
                        if limit < 0 {
                            let _ = ack_sender.try_send(room_sync_error("room_sync_limit_invalid"));
                            continue;
                        }

                        // Mandatory point-in-time live membership check via
                        // the existing namespaced router gate. A missing room,
                        // closed member channel or timeout denies the read.
                        let (respond_to, response) = oneshot::channel();
                        let auth_msg = RouterMessage::AuthorizeLocalRoomAdmission {
                            room_id: room_id.clone(),
                            tenant_user_id: tenant_user_id_clone.clone(),
                            respond_to,
                        };
                        let authorized = if router_sender_clone.try_send(auth_msg).is_err() {
                            false
                        } else {
                            matches!(
                                tokio::time::timeout(LOCAL_ROOM_AUTH_TIMEOUT, response).await,
                                Ok(Ok(true))
                            )
                        };
                        if !authorized {
                            let _ = ack_sender.try_send(room_sync_error("room_sync_denied"));
                            continue;
                        }

                        let caller_user_id = tenant_user_id_clone.user_id.clone();
                        let local = local.clone();
                        let ack_sender = ack_sender.clone();
                        tokio::spawn(async move {
                            match local
                                .read_room_sync(
                                    &caller_user_id,
                                    &room_id,
                                    cursor,
                                    limit.min(MAX_ROOM_SYNC_LIMIT),
                                    ROOM_SYNC_TIMEOUT,
                                )
                                .await
                            {
                                Ok(response) => {
                                    let frame = match map_room_sync_response(response) {
                                        Ok(frame) => frame,
                                        Err(code) => room_sync_error(code),
                                    };
                                    let _ = ack_sender.send(frame).await;
                                }
                                Err(error) => {
                                    let _ = ack_sender.send(room_sync_error(error.as_code())).await;
                                }
                            }
                        });
                    }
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
                                .send(ChatMessage::failed_message_ack(
                                    client_message_id,
                                    uuid::Uuid::nil(),
                                    0,
                                    reason,
                                    false,
                                    None,
                                ))
                                .await;
                            continue;
                        }

                        // Reject self-DM and cross-tenant sends before the
                        // claim, so no identity is allocated for a request
                        // that can never be delivered.
                        if reject_invalid_direct_recipient(
                            &ack_sender,
                            client_message_id,
                            &to,
                            &tenant_user_id_clone,
                        )
                        .await
                        {
                            continue;
                        }

                        // Exact-project local DIRECT slice. This branch never
                        // calls the remote minter and never uses the legacy
                        // scheduler persistence path.
                        if let Some(local) =
                            context.local_authority_for_project(&tenant_user_id_clone.project_id)
                        {
                            if let Err(e) = handlers::handle_local_direct_message(
                                local.clone(),
                                to,
                                content,
                                client_message_id,
                                context,
                            )
                            .await
                            {
                                error!("Failed to handle local direct message: {}", e);
                            }
                            continue;
                        }

                        let key = match ClaimKey::direct(
                            tenant_user_id_clone.project_id.clone(),
                            tenant_user_id_clone.user_id.clone(),
                            to.user_id.clone(),
                            client_message_id,
                        ) {
                            Ok(key) => key,
                            Err(e) => {
                                let _ = ack_sender
                                    .send(ChatMessage::failed_message_ack(
                                        client_message_id,
                                        uuid::Uuid::nil(),
                                        0,
                                        e.message(),
                                        e.retryable(),
                                        e.is_conflict().then(|| e.message().to_string()),
                                    ))
                                    .await;
                                continue;
                            }
                        };

                        // Claim-before-live. No live frame and no router work
                        // until the canonical id/timestamp exist.
                        let outcome = match context.claim(key, content.clone()).await {
                            Ok(outcome) => outcome,
                            Err(e) => {
                                Metrics::websocket_message_dropped("identity_claim_failed");
                                let _ = ack_sender
                                    .send(ChatMessage::failed_message_ack(
                                        client_message_id,
                                        uuid::Uuid::nil(),
                                        0,
                                        e.message(),
                                        e.retryable(),
                                        e.is_conflict().then(|| e.message().to_string()),
                                    ))
                                    .await;
                                continue;
                            }
                        };

                        let identity = outcome.identity();
                        let deduplicated = outcome.deduplicated();

                        if let Err(e) = handlers::handle_direct_message(
                            to,
                            content,
                            client_message_id,
                            identity,
                            deduplicated,
                            context,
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
                        client_message_id,
                        timestamp: _,
                    }) => {
                        // Legacy clients used `message_id` as the client id;
                        // new clients send `client_message_id`. The canonical
                        // server id is never accepted from the client.
                        let client_message_id = client_message_id.unwrap_or(message_id);

                        if let Err(reason) =
                            crate::validate::validate_room_message(&room_id, &content)
                        {
                            Metrics::websocket_message_dropped("invalid_input");
                            let _ = ack_sender
                                .send(ChatMessage::failed_message_ack(
                                    client_message_id,
                                    uuid::Uuid::nil(),
                                    0,
                                    reason,
                                    false,
                                    None,
                                ))
                                .await;
                            continue;
                        }

                        if reject_room_sender_mismatch(
                            &ack_sender,
                            client_message_id,
                            &from,
                            &tenant_user_id_clone,
                        )
                        .await
                        {
                            continue;
                        }

                        let key = match ClaimKey::room(
                            tenant_user_id_clone.project_id.clone(),
                            tenant_user_id_clone.user_id.clone(),
                            room_id.clone(),
                            client_message_id,
                        ) {
                            Ok(key) => key,
                            Err(e) => {
                                let _ = ack_sender
                                    .send(ChatMessage::failed_message_ack(
                                        client_message_id,
                                        uuid::Uuid::nil(),
                                        0,
                                        e.message(),
                                        e.retryable(),
                                        e.is_conflict().then(|| e.message().to_string()),
                                    ))
                                    .await;
                                continue;
                            }
                        };

                        // Local room admission requires point-in-time live,
                        // open-channel membership of this exact authenticated
                        // tenant identity in the namespaced room actor. The
                        // authorization round trip is bounded and fails closed;
                        // it never falls back to the remote minter.
                        if let Some(local) =
                            context.local_authority_for_project(&tenant_user_id_clone.project_id)
                        {
                            let (respond_to, response) = oneshot::channel();
                            let auth_msg = RouterMessage::AuthorizeLocalRoomAdmission {
                                room_id: room_id.clone(),
                                tenant_user_id: tenant_user_id_clone.clone(),
                                respond_to,
                            };

                            let authorized = if router_sender_clone.try_send(auth_msg).is_err() {
                                false
                            } else {
                                matches!(
                                    tokio::time::timeout(LOCAL_ROOM_AUTH_TIMEOUT, response).await,
                                    Ok(Ok(true))
                                )
                            };

                            if !authorized {
                                let _ = ack_sender
                                    .send(ChatMessage::failed_message_ack(
                                        client_message_id,
                                        uuid::Uuid::nil(),
                                        0,
                                        "Local room admission denied: not a live member",
                                        false,
                                        None,
                                    ))
                                    .await;
                                continue;
                            }

                            if let Err(e) = handlers::handle_local_room_message(
                                local.clone(),
                                room_id,
                                from,
                                content,
                                client_message_id,
                                context,
                            )
                            .await
                            {
                                error!("Failed to handle local room message: {}", e);
                            }
                            continue;
                        }

                        let outcome = match context.claim(key, content.clone()).await {
                            Ok(outcome) => outcome,
                            Err(e) => {
                                Metrics::websocket_message_dropped("identity_claim_failed");
                                let _ = ack_sender
                                    .send(ChatMessage::failed_message_ack(
                                        client_message_id,
                                        uuid::Uuid::nil(),
                                        0,
                                        e.message(),
                                        e.retryable(),
                                        e.is_conflict().then(|| e.message().to_string()),
                                    ))
                                    .await;
                                continue;
                            }
                        };

                        let identity = outcome.identity();
                        let deduplicated = outcome.deduplicated();

                        if let Err(e) = handlers::handle_room_message(
                            room_id,
                            from,
                            content,
                            client_message_id,
                            identity,
                            deduplicated,
                            context,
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
                                    has_more: false,
                                    error: None,
                                })
                                .await;
                            continue;
                        }

                        // An enrolled local direct project must use the
                        // versioned direct catch-up; never fall back to the
                        // legacy TimeUUID sync path for this epoch.
                        if context
                            .local_authority_for_project(&tenant_user_id_clone.project_id)
                            .is_some()
                        {
                            let _ = ack_sender
                                .send(ChatMessage::SyncMessagesResponse {
                                    messages: Vec::new(),
                                    read_state: Vec::new(),
                                    has_more: false,
                                    error: Some("direct_sync_v1_required".to_string()),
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
                                    // One frame, whatever the gateway paged
                                    // internally. `has_more` is the only signal
                                    // that the catch-up is incomplete.
                                    Ok(Ok(Ok(payload))) => {
                                        let response_msg = ChatMessage::SyncMessagesResponse {
                                            messages: payload.messages,
                                            read_state: payload.read_state,
                                            has_more: payload.has_more,
                                            error: None,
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
                                                has_more: false,
                                                error: None,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn invalid_direct_recipient_acks_nil_before_claim() {
        let (ack_tx, mut ack_rx) = mpsc::channel(4);
        let authenticated = TenantUserId::new("p".to_string(), "alice".to_string());
        let client_message_id = uuid::Uuid::new_v4();

        assert!(
            reject_invalid_direct_recipient(
                &ack_tx,
                client_message_id,
                &authenticated,
                &authenticated
            )
            .await
        );
        match ack_rx.recv().await.expect("self rejection ack") {
            ChatMessage::MessageAck {
                message_id,
                timestamp,
                status: crate::chat::MessageStatus::Failed(reason),
                ..
            } => {
                assert_eq!(message_id, uuid::Uuid::nil());
                assert_eq!(timestamp, 0);
                assert_eq!(reason, "Cannot message self");
            }
            other => panic!("unexpected ack: {other:?}"),
        }

        let other_tenant = TenantUserId::new("other".to_string(), "bob".to_string());
        assert!(
            reject_invalid_direct_recipient(
                &ack_tx,
                client_message_id,
                &other_tenant,
                &authenticated
            )
            .await
        );
        match ack_rx.recv().await.expect("cross-tenant rejection ack") {
            ChatMessage::MessageAck {
                message_id,
                timestamp,
                status: crate::chat::MessageStatus::Failed(reason),
                ..
            } => {
                assert_eq!(message_id, uuid::Uuid::nil());
                assert_eq!(timestamp, 0);
                assert_eq!(reason, "Cross-tenant recipient rejected");
            }
            other => panic!("unexpected ack: {other:?}"),
        }

        let valid = TenantUserId::new("p".to_string(), "bob".to_string());
        assert!(
            !reject_invalid_direct_recipient(&ack_tx, client_message_id, &valid, &authenticated)
                .await
        );
        assert!(ack_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn room_sender_mismatch_acks_before_claim_and_does_not_route() {
        let (ack_tx, mut ack_rx) = mpsc::channel(1);
        let authenticated = TenantUserId::new("p".to_string(), "alice".to_string());
        let forged = TenantUserId::new("p".to_string(), "bob".to_string());
        let client_message_id = uuid::Uuid::new_v4();

        assert!(
            reject_room_sender_mismatch(&ack_tx, client_message_id, &forged, &authenticated).await
        );

        match ack_rx.recv().await.expect("rejection ack") {
            ChatMessage::MessageAck {
                client_message_id: ack_client_id,
                message_id,
                timestamp,
                status: crate::chat::MessageStatus::Failed(reason),
                retryable,
                ..
            } => {
                assert_eq!(ack_client_id, client_message_id);
                assert_eq!(message_id, uuid::Uuid::nil());
                assert_eq!(timestamp, 0);
                assert_eq!(reason, "User ID mismatch");
                assert!(!retryable);
            }
            other => panic!("unexpected ack: {other:?}"),
        }

        // The matching sender is allowed through; no rejection ack is queued.
        assert!(
            !reject_room_sender_mismatch(
                &ack_tx,
                client_message_id,
                &authenticated,
                &authenticated
            )
            .await
        );
        assert!(ack_rx.try_recv().is_err());
    }
}
