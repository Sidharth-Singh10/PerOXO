use super::messages::{DirectMessageEnvelope, RoomMessageEnvelope, RouterMessage};
#[cfg(any(feature = "mongo_db", feature = "persistence"))]
use crate::actors::persistance_actor::PersistenceService;
use crate::actors::room_actor::RoomMessage;
use crate::chat::ChatMessage;
use crate::tenant::TenantUserId;
use std::collections::HashMap;
#[cfg(any(feature = "mongo_db", feature = "persistence"))]
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::info;

const ROUTER_MAILBOX_CAPACITY: usize = 16_384;

pub struct MessageRouter {
    pub receiver: mpsc::Receiver<RouterMessage>,
    pub users: HashMap<TenantUserId, mpsc::Sender<ChatMessage>>,
    pub online_users: Vec<TenantUserId>,
    #[cfg(any(feature = "mongo_db", feature = "persistence"))]
    pub persistence: Option<Arc<PersistenceService>>,
    pub rooms: HashMap<String, mpsc::Sender<RoomMessage>>,
}

impl MessageRouter {
    pub fn new(
        #[cfg(any(feature = "mongo_db", feature = "persistence"))] persistence: Arc<
            PersistenceService,
        >,
    ) -> (Self, mpsc::Sender<RouterMessage>) {
        let (sender, receiver) = mpsc::channel(ROUTER_MAILBOX_CAPACITY);

        let router = Self {
            receiver,
            users: HashMap::new(),
            online_users: Vec::new(),
            #[cfg(any(feature = "mongo_db", feature = "persistence"))]
            persistence: Some(persistence),
            rooms: HashMap::new(),
        };

        (router, sender)
    }

    pub async fn run(mut self) {
        info!("Message router started");

        let mut stale_cleanup = tokio::time::interval(std::time::Duration::from_secs(60));
        stale_cleanup.tick().await;

        loop {
            tokio::select! {
                message = self.receiver.recv() => {
                    match message {
                        Some(message) => {
                            if let Some((kind, queued_at)) = message.queue_wait() {
                                crate::metrics::Metrics::observe_router_wait(
                                    kind,
                                    queued_at.elapsed(),
                                );
                            }
                            match message {
                RouterMessage::RegisterUser {
                    tenant_user_id,
                    sender,
                    respond_to,
                } => {
                    self.handle_register_user(tenant_user_id, sender, respond_to)
                        .await;
                }
                RouterMessage::UnregisterUser { tenant_user_id } => {
                    self.handle_unregister_user(tenant_user_id).await;
                }
                RouterMessage::SendDirectMessage {
                    from,
                    to,
                    content,
                    message_id,
                    client_message_id,
                    created_at,
                    is_new_identity: _,
                    queued_at: _,
                    respond_to,
                } => {
                    self.handle_direct_message(DirectMessageEnvelope {
                        from,
                        to,
                        content,
                        message_id,
                        client_message_id,
                        created_at,
                        respond_to,
                    })
                    .await;
                }
                RouterMessage::SendDirectMessageLive {
                    from,
                    to,
                    content,
                    message_id,
                    created_at,
                    queued_at: _,
                } => {
                    self.handle_direct_message_live(from, to, content, message_id, created_at)
                        .await;
                }
                RouterMessage::AuthorizeLocalRoomAdmission {
                    room_id,
                    tenant_user_id,
                    respond_to,
                } => {
                    self.handle_authorize_local_room_admission(
                        room_id,
                        tenant_user_id,
                        respond_to,
                    )
                    .await;
                }
                RouterMessage::SendCommittedLocalMessage {
                    room_id,
                    from,
                    content,
                    message_id,
                    created_at,
                } => {
                    self.handle_send_committed_local_message(
                        room_id,
                        from,
                        content,
                        message_id,
                        created_at,
                    )
                    .await;
                }
                RouterMessage::GetOnlineUsers { respond_to } => {
                    let _ = respond_to.send(self.online_users.clone());
                }
                #[cfg(any(feature = "mongo_db", feature = "persistence"))]
                RouterMessage::GetPaginatedMessages {
                    project_id,
                    caller_user_id,
                    message_id,
                    conversation_id,
                    respond_to,
                } => {
                    self.handle_get_paginated_chat_history(
                        project_id,
                        caller_user_id,
                        message_id,
                        conversation_id,
                        respond_to,
                    )
                    .await;
                }
                RouterMessage::JoinRoom {
                    tenant_user_id,
                    room_id,
                    sender,
                    respond_to,
                } => {
                    self.handle_join_room(tenant_user_id, room_id, sender, respond_to)
                        .await;
                }
                RouterMessage::LeaveRoom {
                    tenant_user_id,
                    room_id,
                } => {
                    self.handle_leave_room(tenant_user_id, room_id).await;
                }
                RouterMessage::SendRoomMessage {
                    room_id,
                    from,
                    content,
                    message_id,
                    client_message_id,
                    created_at,
                    is_new_identity: _,
                    queued_at: _,
                    respond_to,
                } => {
                    self.handle_room_message(RoomMessageEnvelope {
                        room_id,
                        from,
                        content,
                        message_id,
                        client_message_id,
                        created_at,
                        respond_to,
                    })
                    .await;
                }
                RouterMessage::GetRoomMembers {
                    room_id,
                    respond_to,
                } => {
                    self.handle_get_room_members(room_id, respond_to).await;
                }
                #[cfg(feature = "persistence")]
                RouterMessage::SyncMessages {
                    project_id,
                    caller_user_id,
                    conversation_id,
                    message_id,
                    respond_to,
                } => {
                    self.handle_sync_messages(
                        project_id,
                        caller_user_id,
                        conversation_id,
                        message_id,
                        respond_to,
                    )
                    .await;
                }
                #[cfg(feature = "persistence")]
                RouterMessage::ValidateReadReceipt {
                    project_id,
                    conversation_id,
                    reader_user_id,
                    through_message_id,
                    respond_to,
                } => {
                    self.handle_validate_read_receipt(
                        project_id,
                        conversation_id,
                        reader_user_id,
                        through_message_id,
                        respond_to,
                    )
                    .await;
                }
                #[cfg(feature = "persistence")]
                RouterMessage::CommitReadReceipt {
                    notify_user,
                    conversation_id,
                    reader,
                    through_message_id,
                    through_timestamp,
                    respond_to,
                } => {
                    self.handle_commit_read_receipt(
                        notify_user,
                        conversation_id,
                        reader,
                        through_message_id,
                        through_timestamp,
                        respond_to,
                    )
                    .await;
                }
                            }
                        }
                        None => break,
                    }
                }
                _ = stale_cleanup.tick() => {
                    self.remove_stale_sessions();
                    self.remove_stale_rooms();
                }
            }
        }

        info!("Message router stopped");
    }
}
