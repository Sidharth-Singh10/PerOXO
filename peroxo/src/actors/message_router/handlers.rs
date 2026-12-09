use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, info};

use super::messages::{DirectMessageEnvelope, RoomMessageEnvelope};
use super::router::MessageRouter;
#[cfg(any(feature = "mongo_db", feature = "persistence"))]
use crate::actors::persistance_actor::DirectMessageWrite;
#[cfg(any(feature = "mongo_db", feature = "persistence"))]
use crate::actors::room_actor::RoomActor;
use crate::actors::room_actor::RoomMessage;
use crate::chat::{ChatMessage, MessageAckResponse, MessageStatus};
use crate::metrics::{EnqueueOutcome, RoutingKind};
use std::time::Duration;

const ROOM_REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// Room registry keys are namespaced by tenant so that two projects using
/// the same room name can never share a RoomActor (cross-tenant broadcast
/// leak). The RoomActor itself keeps the raw room_id so persistence stays
/// tenant-scoped via the sender's project_id.
fn ns_room(project_id: &str, room_id: &str) -> String {
    format!("{}:{room_id}", project_id)
}

fn deny_local_room_authorization(returned: RoomMessage) {
    if let RoomMessage::AuthorizeLocalAdmission { respond_to, .. } = returned {
        let _ = respond_to.send(false);
    }
}

#[cfg(any(feature = "mongo_db", feature = "persistence"))]
use crate::chat::PaginatedMessagesResponse;

use crate::tenant::TenantUserId;

impl MessageRouter {
    fn remove_user(&mut self, tenant_user_id: &TenantUserId) {
        if self.users.remove(tenant_user_id).is_some() {
            self.online_users.retain(|u| u != tenant_user_id);
        }
    }

    pub(crate) fn remove_stale_sessions(&mut self) {
        let before = self.users.len();
        if before == 0 {
            return;
        }

        self.users.retain(|_, sender| !sender.is_closed());

        if self.users.len() != before {
            let alive: std::collections::HashSet<&TenantUserId> = self.users.keys().collect();
            self.online_users.retain(|u| alive.contains(u));
            info!(
                "Removed {} stale sessions whose channels were closed",
                before - self.users.len()
            );
        }
    }

    pub(crate) fn remove_stale_rooms(&mut self) {
        let before = self.rooms.len();
        if before == 0 {
            return;
        }

        // A room actor that retired (no members / receiver dropped) closes
        // its channel; drop the stale handle so the room can be recreated
        // and the map cannot grow unboundedly with never-rejoined rooms.
        self.rooms.retain(|_, sender| !sender.is_closed());

        if self.rooms.len() != before {
            info!(
                "Removed {} stale rooms whose actors shut down",
                before - self.rooms.len()
            );
        }
    }

    pub async fn handle_register_user(
        &mut self,
        tenant_user_id: TenantUserId,
        sender: mpsc::Sender<ChatMessage>,
        respond_to: oneshot::Sender<Result<(), String>>,
    ) {
        if let Some(existing) = self.users.get(&tenant_user_id) {
            if existing.is_closed() {
                // The previous session died without unregistering; replace it
                // instead of blocking reconnects forever with "User already online".
                self.remove_user(&tenant_user_id);
            } else {
                let _ = respond_to.send(Err("User already online".to_string()));
                return;
            }
        }
        // clone?????
        self.users.insert(tenant_user_id.clone(), sender);
        self.online_users.push(tenant_user_id.clone());

        debug!("User {} registered successfully", tenant_user_id);

        let _ = respond_to.send(Ok(()));
    }
    // must be a better way
    pub async fn handle_unregister_user(&mut self, tenant_user_id: TenantUserId) {
        self.remove_user(&tenant_user_id);
    }

    pub(crate) async fn handle_direct_message(&mut self, envelope: DirectMessageEnvelope) {
        let DirectMessageEnvelope {
            from,
            to,
            content,
            message_id,
            client_message_id,
            created_at,
            respond_to,
        } = envelope;
        let _ = client_message_id;
        let _ = &respond_to;
        // The claim owns the canonical timestamp. The live copy, the stored
        // row, and the ack all use this exact value.
        #[cfg(any(feature = "mongo_db", feature = "persistence"))]
        let (from_clone, to_clone, content_clone) = (from.clone(), to.clone(), content.clone());

        let delivery_outcome = self.deliver_direct_live(from, to, content, message_id, created_at);

        #[cfg(any(feature = "mongo_db", feature = "persistence"))]
        {
            if let Some(persistence) = &self.persistence {
                // Non-blocking: the scheduler reserves capacity before it
                // spawns. A full class completes the ack immediately.
                persistence.submit_persist_direct_message(DirectMessageWrite {
                    sender: from_clone,
                    receiver: to_clone,
                    content: content_clone,
                    message_id,
                    client_message_id,
                    created_at,
                    delivery_outcome,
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
        #[cfg(not(any(feature = "mongo_db", feature = "persistence")))]
        let _ = delivery_outcome;
    }

    /// Live-only DIRECT fanout for a record already committed by the local
    /// journal. This method deliberately has no persistence submission and no
    /// acknowledgement waiter.
    pub(crate) async fn handle_direct_message_live(
        &mut self,
        from: TenantUserId,
        to: TenantUserId,
        content: String,
        message_id: uuid::Uuid,
        created_at: i64,
    ) {
        let _ = self.deliver_direct_live(from, to, content, message_id, created_at);
    }

    fn deliver_direct_live(
        &mut self,
        from: TenantUserId,
        to: TenantUserId,
        content: String,
        message_id: uuid::Uuid,
        created_at: i64,
    ) -> Option<&'static str> {
        let delivery_outcome: Option<&'static str> = match self.users.get(&to).cloned() {
            Some(recipient_sender) => {
                let message = ChatMessage::DirectMessage {
                    from,
                    content,
                    server_message_id: message_id,
                    timestamp: created_at,
                };

                match recipient_sender.try_send(message) {
                    Ok(()) => {
                        crate::metrics::Metrics::local_enqueue(
                            RoutingKind::Direct,
                            EnqueueOutcome::Queued,
                        );
                        debug!("Message sent successfully to {}", to);
                        None
                    }
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        crate::metrics::Metrics::local_enqueue(
                            RoutingKind::Direct,
                            EnqueueOutcome::Full,
                        );
                        debug!("Recipient {} message queue is full, dropping message", to);
                        Some("queue_full")
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        crate::metrics::Metrics::local_enqueue(
                            RoutingKind::Direct,
                            EnqueueOutcome::Closed,
                        );
                        debug!("Recipient {} channel is closed", to);
                        Some("channel_closed")
                    }
                }
            }
            None => {
                crate::metrics::Metrics::local_enqueue(
                    RoutingKind::Direct,
                    EnqueueOutcome::Offline,
                );
                debug!("User {} not found or offline", to);
                Some("offline")
            }
        };

        if let Some(reason) = delivery_outcome {
            crate::metrics::Metrics::websocket_message_dropped(reason);
        }

        if delivery_outcome == Some("channel_closed") {
            self.remove_user(&to);
        }

        delivery_outcome
    }

    /// Read-only local room authorization. The router is the only holder of
    /// the tenant-namespaced room registry, so the caller sends one bounded
    /// oneshot here; this method forwards with `try_send` and denies on a
    /// missing/full/closed room mailbox. It never creates a room.
    pub(crate) async fn handle_authorize_local_room_admission(
        &self,
        room_id: String,
        tenant_user_id: TenantUserId,
        respond_to: oneshot::Sender<bool>,
    ) {
        let room_key = ns_room(&tenant_user_id.project_id, &room_id);
        let Some(room_sender) = self.rooms.get(&room_key) else {
            let _ = respond_to.send(false);
            return;
        };

        let message = RoomMessage::AuthorizeLocalAdmission {
            tenant_user_id,
            respond_to,
        };
        match room_sender.try_send(message) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(returned))
            | Err(mpsc::error::TrySendError::Closed(returned)) => {
                deny_local_room_authorization(returned);
            }
        }
    }

    /// Best-effort live fanout for a locally committed room message. It never
    /// creates a room, never submits legacy persistence and never waits.
    pub(crate) async fn handle_send_committed_local_message(
        &self,
        room_id: String,
        from: TenantUserId,
        content: String,
        message_id: uuid::Uuid,
        created_at: i64,
    ) {
        let room_key = ns_room(&from.project_id, &room_id);
        let Some(room_sender) = self.rooms.get(&room_key) else {
            debug!("Room {} not found for committed local fanout", room_key);
            return;
        };

        let message = RoomMessage::SendCommittedLocalMessage {
            from,
            content,
            message_id,
            created_at,
        };
        match room_sender.try_send(message) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                crate::metrics::Metrics::websocket_message_dropped("room_mailbox_full");
                debug!("Room {} mailbox full; dropping local live fanout", room_key);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                crate::metrics::Metrics::websocket_message_dropped("room_mailbox_closed");
                debug!(
                    "Room {} mailbox closed; dropping local live fanout",
                    room_key
                );
            }
        }
    }

    #[cfg(any(feature = "mongo_db", feature = "persistence"))]
    pub async fn handle_get_paginated_chat_history(
        &self,
        project_id: String,
        caller_user_id: String,
        message_id: Option<uuid::Uuid>,
        conversation_id: String,
        respond_to: oneshot::Sender<Result<PaginatedMessagesResponse, String>>,
    ) {
        if let Some(persistence) = &self.persistence {
            persistence.submit_get_paginated_messages(
                project_id,
                caller_user_id,
                message_id,
                conversation_id,
                respond_to,
            );
        } else {
            let _ = respond_to.send(Err("Persistence not available".to_string()));
        }
    }

    pub async fn handle_join_room(
        &mut self,
        tenant_user_id: TenantUserId,
        room_id: String,
        sender: mpsc::Sender<ChatMessage>,
        respond_to: oneshot::Sender<Result<(), String>>,
    ) {
        let room_key = ns_room(&tenant_user_id.project_id, &room_id);

        // If the previous actor for this room died (receiver dropped) before
        // the periodic sweep removed it, drop the stale handle and recreate.
        if self
            .rooms
            .get(&room_key)
            .is_some_and(|room_sender| room_sender.is_closed())
        {
            self.rooms.remove(&room_key);
        }

        let room_sender = if let Some(sender) = self.rooms.get(&room_key) {
            sender.clone()
        } else {
            #[cfg(any(feature = "mongo_db", feature = "persistence"))]
            let (room_actor, room_sender) =
                RoomActor::new(room_id.clone(), self.persistence.as_ref().unwrap().clone());

            #[cfg(not(any(feature = "mongo_db", feature = "persistence")))]
            let (room_actor, room_sender) = {
                use crate::actors::room_actor::RoomActor;
                RoomActor::new(room_id.clone())
            };

            tokio::spawn(room_actor.run());
            self.rooms.insert(room_key.clone(), room_sender.clone());
            info!("Created new room actor for room {}", room_id);
            room_sender
        };

        let (room_respond_to, room_response) = oneshot::channel();
        let room_msg = RoomMessage::AddMember {
            tenant_user_id,
            sender,
            respond_to: room_respond_to,
        };

        if room_sender.send(room_msg).await.is_err() {
            let _ = respond_to.send(Err("Failed to communicate with room".to_string()));
            return;
        }

        tokio::spawn(async move {
            match tokio::time::timeout(ROOM_REPLY_TIMEOUT, room_response).await {
                Ok(Ok(result)) => {
                    let _ = respond_to.send(result);
                }
                Ok(Err(_)) => {
                    let _ = respond_to.send(Err("Room response channel closed".to_string()));
                }
                Err(_) => {
                    let _ = respond_to.send(Err("Room response timeout".to_string()));
                }
            }
        });
    }

    pub async fn handle_leave_room(&mut self, tenant_user_id: TenantUserId, room_id: String) {
        let room_key = ns_room(&tenant_user_id.project_id, &room_id);
        if let Some(room_sender) = self.rooms.get(&room_key) {
            let room_msg = RoomMessage::RemoveMember { tenant_user_id };
            let _ = room_sender.send(room_msg).await;
        }
    }

    pub(crate) async fn handle_room_message(&self, envelope: RoomMessageEnvelope) {
        let RoomMessageEnvelope {
            room_id,
            from,
            content,
            message_id,
            client_message_id,
            created_at,
            respond_to,
        } = envelope;
        let _ = client_message_id;
        let room_key = ns_room(&from.project_id, &room_id);
        if let Some(room_sender) = self.rooms.get(&room_key) {
            let room_msg = RoomMessage::SendMessage {
                from,
                content,
                message_id,
                client_message_id,
                created_at,
                respond_to,
            };
            // Never block the global router on a full room mailbox. The
            // sender gets an immediate, canonical-id failure it can retry.
            match room_sender.try_send(room_msg) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(returned)) => {
                    error!("Room {} mailbox full; rejecting message", room_key);
                    crate::metrics::Metrics::websocket_message_dropped("room_mailbox_full");
                    let respond_to = match returned {
                        RoomMessage::SendMessage { respond_to, .. } => respond_to,
                        _ => None,
                    };
                    if let Some(responder) = respond_to {
                        let _ = responder.send(MessageAckResponse {
                            message_id,
                            timestamp: created_at,
                            status: MessageStatus::Failed(
                                "Room queue full; retry the same message".to_string(),
                            ),
                            retryable: true,
                        });
                    }
                }
                Err(mpsc::error::TrySendError::Closed(returned)) => {
                    error!("Room {} mailbox closed; rejecting message", room_key);
                    crate::metrics::Metrics::websocket_message_dropped("room_mailbox_closed");
                    let respond_to = match returned {
                        RoomMessage::SendMessage { respond_to, .. } => respond_to,
                        _ => None,
                    };
                    if let Some(responder) = respond_to {
                        let _ = responder.send(MessageAckResponse {
                            message_id,
                            timestamp: created_at,
                            status: MessageStatus::Failed("Room unavailable".to_string()),
                            retryable: true,
                        });
                    }
                }
            }
        } else {
            debug!("Room {} not found", room_id);
            if let Some(responder) = respond_to {
                let _ = responder.send(MessageAckResponse {
                    message_id,
                    timestamp: created_at,
                    status: MessageStatus::Failed("Room not found".to_string()),
                    retryable: false,
                });
            }
        }
    }

    pub async fn handle_get_room_members(
        &self,
        room_id: String,
        respond_to: oneshot::Sender<Option<Vec<TenantUserId>>>,
    ) {
        if let Some(room_sender) = self.rooms.get(&room_id) {
            let (room_respond_to, room_response) = oneshot::channel();
            let room_msg = RoomMessage::GetMembers {
                respond_to: room_respond_to,
            };

            if room_sender.send(room_msg).await.is_err() {
                let _ = respond_to.send(None);
                return;
            }

            tokio::spawn(async move {
                match tokio::time::timeout(ROOM_REPLY_TIMEOUT, room_response).await {
                    Ok(Ok(members)) => {
                        let _ = respond_to.send(Some(members));
                    }
                    Ok(Err(_)) | Err(_) => {
                        let _ = respond_to.send(None);
                    }
                }
            });
        } else {
            let _ = respond_to.send(None);
        }
    }

    #[cfg(feature = "persistence")]
    pub async fn handle_sync_messages(
        &self,
        project_id: String,
        caller_user_id: String,
        conversation_id: String,
        message_id: uuid::Uuid,
        respond_to: oneshot::Sender<super::SyncMessagesResult>,
    ) {
        if let Some(persistence) = &self.persistence {
            persistence.submit_sync_messages(
                project_id,
                caller_user_id,
                conversation_id,
                message_id,
                respond_to,
            );
        } else {
            let _ = respond_to.send(Err("Persistence not available".to_string()));
        }
    }

    /// Runs the read-only receipt check off the router loop.
    #[cfg(feature = "persistence")]
    pub async fn handle_validate_read_receipt(
        &self,
        project_id: String,
        conversation_id: String,
        reader_user_id: String,
        through_message_id: uuid::Uuid,
        respond_to: oneshot::Sender<super::ReadReceiptResult<crate::chat::ValidatedReadReceipt>>,
    ) {
        if let Some(persistence) = &self.persistence {
            persistence.submit_validate_read_receipt(
                project_id,
                conversation_id,
                reader_user_id,
                through_message_id,
                respond_to,
            );
        } else {
            let _ = respond_to.send(Err(crate::chat::ReadReceiptError::rejected(
                "Persistence not available",
            )));
        }
    }

    /// Notifies the peer and persists the cursor concurrently.
    ///
    /// The notification is queued before the persistence task is spawned, so
    /// the peer never waits on the database. Persistence still runs after
    /// validation, and its result is what acknowledges the reader, so a
    /// receipt the reader believes is durable really is.
    #[cfg(feature = "persistence")]
    pub async fn handle_commit_read_receipt(
        &mut self,
        notify_user: TenantUserId,
        conversation_id: String,
        reader: TenantUserId,
        through_message_id: uuid::Uuid,
        through_timestamp: i64,
        respond_to: oneshot::Sender<super::ReadReceiptResult<uuid::Uuid>>,
    ) {
        let notification = ChatMessage::ConversationRead {
            conversation_id: conversation_id.clone(),
            reader: reader.clone(),
            through_message_id,
            through_timestamp,
        };

        match self.users.get(&notify_user).cloned() {
            Some(sender) => match sender.try_send(notification) {
                Ok(()) => {
                    crate::metrics::Metrics::local_enqueue(
                        RoutingKind::Direct,
                        EnqueueOutcome::Queued,
                    );
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    crate::metrics::Metrics::local_enqueue(
                        RoutingKind::Direct,
                        EnqueueOutcome::Full,
                    );
                    debug!(
                        "Read receipt recipient {} queue is full, dropping notification",
                        notify_user
                    );
                    crate::metrics::Metrics::websocket_message_dropped("read_receipt_queue_full");
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    crate::metrics::Metrics::local_enqueue(
                        RoutingKind::Direct,
                        EnqueueOutcome::Closed,
                    );
                    debug!("Read receipt recipient {} channel is closed", notify_user);
                    crate::metrics::Metrics::websocket_message_dropped(
                        "read_receipt_channel_closed",
                    );
                    self.remove_user(&notify_user);
                }
            },
            None => {
                crate::metrics::Metrics::local_enqueue(
                    RoutingKind::Direct,
                    EnqueueOutcome::Offline,
                );
                debug!("Read receipt recipient {} is offline", notify_user);
                crate::metrics::Metrics::websocket_message_dropped(
                    "read_receipt_recipient_offline",
                );
            }
        }

        if let Some(persistence) = &self.persistence {
            persistence.submit_mark_conversation_read(
                reader.project_id.clone(),
                conversation_id,
                reader.user_id.clone(),
                through_message_id,
                respond_to,
            );
        } else {
            let _ = respond_to.send(Err(crate::chat::ReadReceiptError::rejected(
                "Persistence not available",
            )));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[tokio::test]
    async fn full_room_mailbox_rejects_immediately_with_the_canonical_ack() {
        let (_router_sender, receiver) = mpsc::channel(1);
        let mut router = MessageRouter {
            receiver,
            users: HashMap::new(),
            online_users: Vec::new(),
            #[cfg(any(feature = "mongo_db", feature = "persistence"))]
            persistence: None,
            rooms: HashMap::new(),
        };

        let from = TenantUserId::new("project".to_string(), "alice".to_string());
        let room_key = ns_room("project", "room");
        let (room_sender, _room_receiver) = mpsc::channel::<RoomMessage>(1);
        room_sender
            .try_send(RoomMessage::RemoveMember {
                tenant_user_id: from.clone(),
            })
            .expect("fill room mailbox");
        router.rooms.insert(room_key, room_sender);

        let message_id = uuid::Uuid::now_v1(&[1, 2, 3, 4, 5, 6]);
        let client_message_id = uuid::Uuid::new_v4();
        let created_at = 1_700_000_000_000;
        let (respond_to, response) = oneshot::channel();

        let started = std::time::Instant::now();
        let call = router.handle_room_message(RoomMessageEnvelope {
            room_id: "room".to_string(),
            from,
            content: "hello".to_string(),
            message_id,
            client_message_id,
            created_at,
            respond_to: Some(respond_to),
        });
        tokio::time::timeout(Duration::from_millis(100), call)
            .await
            .expect("router must not block on a full room mailbox");

        let ack = response.await.expect("ack");
        assert!(started.elapsed() < Duration::from_millis(100));
        assert_eq!(ack.message_id, message_id);
        assert_eq!(ack.timestamp, created_at);
        assert!(
            matches!(ack.status, MessageStatus::Failed(ref reason) if reason.contains("queue full"))
        );
    }
}
