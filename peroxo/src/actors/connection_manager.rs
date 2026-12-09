use crate::{
    actors::{
        message_router::RouterMessage,
        user_session::{
            identity::IdentityClaimer, local_authority::LocalDirectAuthority, session::UserSession,
        },
    },
    metrics::Metrics,
    tenant::TenantUserId,
};
use axum::extract::ws::WebSocket;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{error, info};

#[cfg(feature = "persistence")]
use crate::actors::user_session::identity::ChatServiceIdentityClaimer;

pub struct ConnectionManager {
    router_sender: mpsc::Sender<RouterMessage>,
    drain_tx: tokio::sync::broadcast::Sender<()>,
    identity_claimer: Arc<dyn IdentityClaimer>,
    local_authority: Option<Arc<LocalDirectAuthority>>,
}

impl ConnectionManager {
    /// The identity claimer is required: a session must never be able to send
    /// live messages without a canonical claim. Deployments without the
    /// persistence backend must pass an explicit claimer variant; there is no
    /// silent "send anyway" fallback.
    pub fn new(
        router_sender: mpsc::Sender<RouterMessage>,
        drain_tx: tokio::sync::broadcast::Sender<()>,
        identity_claimer: Arc<dyn IdentityClaimer>,
        local_authority: Option<Arc<LocalDirectAuthority>>,
    ) -> Self {
        Self {
            router_sender,
            drain_tx,
            identity_claimer,
            local_authority,
        }
    }

    /// Convenience constructor for the Scylla persistence build. The state
    /// owner should use this with the already-connected chat-service client.
    #[cfg(feature = "persistence")]
    pub fn with_chat_client(
        router_sender: mpsc::Sender<RouterMessage>,
        drain_tx: tokio::sync::broadcast::Sender<()>,
        chat_client: crate::grpc_auth::ChatClient,
        local_authority: Option<Arc<LocalDirectAuthority>>,
    ) -> Self {
        Self::new(
            router_sender,
            drain_tx,
            Arc::new(ChatServiceIdentityClaimer::new(chat_client)),
            local_authority,
        )
    }

    pub async fn handle_connection(&self, socket: WebSocket, tenant_user_id: TenantUserId) {
        info!("New connection attempt for user: {}", tenant_user_id);

        let drain_rx = self.drain_tx.subscribe();

        match UserSession::new(
            tenant_user_id.clone(),
            socket,
            self.router_sender.clone(),
            drain_rx,
            self.identity_claimer.clone(),
            self.local_authority.clone(),
        )
        .await
        {
            Ok(session) => {
                info!("User session created for: {}", tenant_user_id);
                Metrics::websocket_connected();
                session.run().await;
            }
            Err(e) => {
                error!("Failed to create session for {}: {}", tenant_user_id, e);
            }
        }
    }
}
