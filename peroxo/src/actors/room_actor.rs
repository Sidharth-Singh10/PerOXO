use crate::chat::{ChatMessage, MessageAckResponse};
use crate::metrics::{EnqueueOutcome, Metrics, RoutingKind};
use crate::tenant::TenantUserId;
#[cfg(any(feature = "mongo_db", feature = "persistence"))]
use crate::{
    actors::persistance_actor::{PersistenceService, RoomMessageWrite},
    chat::PaginatedMessagesResponse,
};

#[cfg(any(feature = "mongo_db", feature = "persistence"))]
use crate::chat::MessageStatus;

use std::collections::HashMap;
#[cfg(any(feature = "mongo_db", feature = "persistence"))]
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info};
use uuid::Uuid;

#[derive(Debug)]
pub enum RoomMessage {
    AddMember {
        tenant_user_id: TenantUserId,
        sender: mpsc::Sender<ChatMessage>,
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    RemoveMember {
        tenant_user_id: TenantUserId,
    },
    SendMessage {
        from: TenantUserId,
        content: String,
        message_id: Uuid,
        client_message_id: Uuid,
        created_at: i64,
        respond_to: Option<oneshot::Sender<MessageAckResponse>>,
    },
    /// Read-only authorization gate for a durable LOCAL room admission.
    ///
    /// This is answered from the same live membership map that
    /// [`RoomMessage::SendMessage`] uses, so the caller must reach this actor
    /// through the tenant-namespaced room key and must build `tenant_user_id`
    /// from authenticated identity. Authorization is never by room id alone:
    /// the map is keyed by the full `(project_id, user_id)` identity, and a
    /// user from another project cannot be a member of this actor unless that
    /// exact identity joined it.
    ///
    /// The response is immediate and carries no state. The caller owns the
    /// bound (the router's room reply timeout) and must treat a channel error
    /// or timeout as `false`; a committed authority must fail closed.
    AuthorizeLocalAdmission {
        tenant_user_id: TenantUserId,
        respond_to: oneshot::Sender<bool>,
    },
    /// Best-effort live fanout for a room message already committed by the
    /// local journal. It deliberately submits no legacy persistence work and
    /// produces no acknowledgement: durability and the ack belong to the
    /// journal, exactly as with the direct live-only path. Member validation
    /// and fan-out are the same routines the legacy `SendMessage` path uses.
    SendCommittedLocalMessage {
        from: TenantUserId,
        content: String,
        /// Server canonical id returned by the journal admission.
        message_id: Uuid,
        /// Canonical admission timestamp, used verbatim for the live copy.
        created_at: i64,
    },
    GetMembers {
        respond_to: oneshot::Sender<Vec<TenantUserId>>,
    },
    #[cfg(any(feature = "mongo_db", feature = "persistence"))]
    GetPaginatedMessages {
        project_id: String,
        message_id: Option<Uuid>,
        respond_to: oneshot::Sender<Result<PaginatedMessagesResponse, String>>,
    },
}

pub struct RoomActor {
    room_id: String,
    receiver: mpsc::Receiver<RoomMessage>,
    members: HashMap<TenantUserId, mpsc::Sender<ChatMessage>>,
    #[cfg(any(feature = "mongo_db", feature = "persistence"))]
    persistence: Option<Arc<PersistenceService>>,
}

impl RoomActor {
    pub fn new(
        room_id: String,
        #[cfg(any(feature = "mongo_db", feature = "persistence"))] persistence: Arc<
            PersistenceService,
        >,
    ) -> (Self, mpsc::Sender<RoomMessage>) {
        const ROOM_MAILBOX_CAPACITY: usize = 2_048;

        let (sender, receiver) = mpsc::channel(ROOM_MAILBOX_CAPACITY);

        let actor = Self {
            room_id,
            receiver,
            members: HashMap::new(),
            #[cfg(any(feature = "mongo_db", feature = "persistence"))]
            persistence: Some(persistence),
        };

        (actor, sender)
    }

    pub async fn run(mut self) {
        info!("Room actor started for room: {}", self.room_id);

        let mut cleanup_interval = tokio::time::interval(std::time::Duration::from_secs(60));
        // Consume the immediate first tick so a freshly created empty room
        // is not torn down before its first AddMember arrives.
        cleanup_interval.tick().await;

        loop {
            tokio::select! {
                message = self.receiver.recv() => {
                    match message {
                        Some(msg) => self.handle_message(msg).await,
                        None => break,
                    }
                }
                _ = cleanup_interval.tick() => {
                    let before = self.members.len();
                    self.members.retain(|_, sender| !sender.is_closed());
                    let after = self.members.len();
                    if before != after {
                        debug!(
                            "Cleaned up {} stale users from {}",
                            before - after,
                            self.room_id
                        );
                    }
                    if after == 0 {
                        // No members: retire the actor. Its receiver drops,
                        // which closes the channel from the router's
                        // perspective, and the router's periodic sweep then
                        // removes the room from its registry.
                        info!("Room actor stopped for room: {} (no members)", self.room_id);
                        break;
                    }
                }
            }
        }

        info!("Room actor stopped for room: {}", self.room_id);
    }

    async fn handle_message(&mut self, message: RoomMessage) {
        match message {
            RoomMessage::AddMember {
                tenant_user_id,
                sender,
                respond_to,
            } => {
                self.handle_add_member(tenant_user_id, sender, respond_to);
            }
            RoomMessage::RemoveMember { tenant_user_id } => {
                self.handle_remove_member(tenant_user_id);
            }
            RoomMessage::SendMessage {
                from,
                content,
                message_id,
                client_message_id,
                created_at,
                respond_to,
            } => {
                let _ = &respond_to;
                self.handle_send_message(
                    from,
                    content,
                    message_id,
                    client_message_id,
                    created_at,
                    #[cfg(any(feature = "mongo_db", feature = "persistence"))]
                    respond_to,
                );
            }
            RoomMessage::AuthorizeLocalAdmission {
                tenant_user_id,
                respond_to,
            } => {
                self.handle_authorize_local_admission(tenant_user_id, respond_to);
            }
            RoomMessage::SendCommittedLocalMessage {
                from,
                content,
                message_id,
                created_at,
            } => {
                self.handle_send_committed_local_message(from, content, message_id, created_at);
            }
            RoomMessage::GetMembers { respond_to } => {
                let members: Vec<TenantUserId> = self.members.keys().cloned().collect();
                let _ = respond_to.send(members);
            }
            #[cfg(any(feature = "mongo_db", feature = "persistence"))]
            RoomMessage::GetPaginatedMessages {
                project_id,
                message_id,
                respond_to,
            } => {
                self.handle_get_paginated_messages(project_id, message_id, respond_to);
            }
        }
    }

    fn handle_add_member(
        &mut self,
        tenant_user_id: TenantUserId,
        sender: mpsc::Sender<ChatMessage>,
        respond_to: oneshot::Sender<Result<(), String>>,
    ) {
        if self.members.contains_key(&tenant_user_id) {
            let _ = respond_to.send(Err("User already in room".to_string()));
            return;
        }

        self.members.insert(tenant_user_id.clone(), sender);
        debug!("User {} added to room {}", tenant_user_id, self.room_id);

        let _ = respond_to.send(Ok(()));
    }

    fn handle_remove_member(&mut self, tenant_user_id: TenantUserId) {
        if self.members.remove(&tenant_user_id).is_some() {
            debug!("User {} removed from room {}", tenant_user_id, self.room_id);
        }
    }

    /// The exact live membership predicate used by the legacy send path. It is
    /// lookup by the full tenant identity, never by the raw room id.
    fn is_member(&self, tenant_user_id: &TenantUserId) -> bool {
        self.members.contains_key(tenant_user_id)
    }

    /// The local-only membership gate: the exact live membership check, plus a
    /// closed-sender rejection.
    ///
    /// Legacy `is_member` deliberately stays a plain `contains_key`, preserving
    /// its existing behavior. This stricter predicate exists only for the new
    /// local authorization and committed-live fan-out paths so a member whose
    /// channel has closed but has not yet been swept is not authorized.
    fn is_live_local_member(&self, tenant_user_id: &TenantUserId) -> bool {
        self.members
            .get(tenant_user_id)
            .is_some_and(|sender| !sender.is_closed())
    }

    /// Bounded, side-effect-free answer for the local room admission gate.
    ///
    /// The caller (router/session) bounds the round trip and treats timeout or
    /// channel failure as denial. No acknowledgement, persistence or fan-out
    /// happens here.
    fn handle_authorize_local_admission(
        &self,
        tenant_user_id: TenantUserId,
        respond_to: oneshot::Sender<bool>,
    ) {
        let allowed = self.is_live_local_member(&tenant_user_id);
        if !allowed {
            debug!(
                "User {} is not a live member of room {} (local admission denied)",
                tenant_user_id, self.room_id
            );
        }
        let _ = respond_to.send(allowed);
    }

    fn handle_send_message(
        &self,
        from: TenantUserId,
        content: String,
        message_id: Uuid,
        client_message_id: Uuid,
        created_at: i64,
        #[cfg(any(feature = "mongo_db", feature = "persistence"))] respond_to: Option<
            oneshot::Sender<MessageAckResponse>,
        >,
    ) {
        let _ = client_message_id;
        // Authorization: only an actual member of this room may persist or
        // fan out a message. The router keys rooms by tenant, but it does not
        // prove the sender joined this room, so check the membership map
        // before reserving any persistence capacity.
        if !self.is_member(&from) {
            crate::metrics::Metrics::websocket_message_dropped("room_sender_not_member");
            debug!("User {} is not a member of room {}", from, self.room_id);

            #[cfg(any(feature = "mongo_db", feature = "persistence"))]
            if let Some(responder) = respond_to {
                let _ = responder.send(MessageAckResponse {
                    message_id,
                    timestamp: created_at,
                    status: MessageStatus::Failed(
                        "sender is not a member of this room".to_string(),
                    ),
                    retryable: false,
                });
            }

            return;
        }

        #[cfg(any(feature = "mongo_db", feature = "persistence"))]
        {
            if let Some(persistence) = &self.persistence {
                // The session chose this timestamp once. Persistence and the
                // ack use the same value, never a fresh clock read.
                persistence.submit_persist_room_message(RoomMessageWrite {
                    room_id: self.room_id.clone(),
                    sender: from.clone(),
                    content: content.clone(),
                    message_id,
                    client_message_id,
                    created_at,
                    respond_to,
                });
            } else if let Some(responder) = respond_to {
                let _ = responder.send(MessageAckResponse {
                    message_id,
                    timestamp: created_at,
                    status: MessageStatus::Failed("persistence is not available".to_string()),
                    retryable: true,
                });
            }
        }

        self.fan_out_room_message(from, content, message_id, created_at);
    }

    /// Live-only dispatch for a message the local journal already committed.
    ///
    /// The stricter local gate is applied again at dispatch time so a sender
    /// whose channel closed between authorization and fan-out is not
    /// broadcast to. There is no legacy persistence submission and no
    /// acknowledgement: both belong to the committed local admission owned by
    /// the session.
    fn handle_send_committed_local_message(
        &self,
        from: TenantUserId,
        content: String,
        message_id: Uuid,
        created_at: i64,
    ) {
        if !self.is_live_local_member(&from) {
            crate::metrics::Metrics::websocket_message_dropped("room_sender_not_member");
            debug!(
                "Committed local room message from non-live-member {} dropped for room {}",
                from, self.room_id
            );
            return;
        }

        self.fan_out_room_message(from, content, message_id, created_at);
    }

    /// The single room fan-out shared by the legacy and committed-local paths.
    fn fan_out_room_message(
        &self,
        from: TenantUserId,
        content: String,
        message_id: Uuid,
        created_at: i64,
    ) {
        let message = ChatMessage::RoomMessage {
            room_id: self.room_id.clone(),
            from,
            content,
            message_id,
            // Outbound copy: the client id is already known to the sender's
            // own optimistic row, so it is omitted here.
            client_message_id: None,
            // Same canonical claim timestamp as persistence and the ack.
            timestamp: created_at,
        };

        for (member_id, sender) in self.members.iter() {
            match sender.try_send(message.clone()) {
                Ok(_) => {
                    Metrics::local_enqueue(RoutingKind::Room, EnqueueOutcome::Queued);
                    debug!("Message sent to member {} in {}", member_id, self.room_id);
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    Metrics::local_enqueue(RoutingKind::Room, EnqueueOutcome::Full);
                    Metrics::websocket_message_dropped("room_queue_full");
                    debug!("Member {} queue full in {}", member_id, self.room_id);
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    Metrics::local_enqueue(RoutingKind::Room, EnqueueOutcome::Closed);
                    Metrics::websocket_message_dropped("room_channel_closed");
                    debug!("Member {} channel closed in {}", member_id, self.room_id);
                }
            }
        }
    }

    #[cfg(any(feature = "mongo_db", feature = "persistence"))]
    fn handle_get_paginated_messages(
        &self,
        project_id: String,
        message_id: Option<Uuid>,
        respond_to: oneshot::Sender<Result<PaginatedMessagesResponse, String>>,
    ) {
        if let Some(persistence) = &self.persistence {
            persistence.submit_get_paginated_room_messages(
                project_id,
                message_id,
                self.room_id.clone(),
                respond_to,
            );
        } else {
            let _ = respond_to.send(Err(
                "room history requires the persistence feature".to_string()
            ));
        }
    }
}
