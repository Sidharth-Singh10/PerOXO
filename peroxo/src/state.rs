use crate::actors::{
    connection_manager::ConnectionManager,
    message_router::{MessageRouter, RouterMessage},
    user_session::local_authority::{self, LocalAuthorityStartup, LocalDirectAuthority},
};
use std::sync::Arc;
#[cfg(feature = "persistence")]
use std::time::Duration;
use tokio::sync::mpsc;

use crate::grpc_auth::AuthClient;
#[cfg(feature = "persistence")]
use crate::grpc_auth::ChatClient;

#[cfg(feature = "mongo_db")]
use crate::mongo_db::config::MongoDbConfig;

#[cfg(any(feature = "mongo_db", feature = "persistence"))]
use crate::actors::persistance_actor::PersistenceService;
#[cfg(feature = "persistence")]
use crate::local_persistence::{
    LocalPersistenceConfig, LocalPersistenceFatal, LocalPersistenceWorker,
    MirrorAuthorityCredential,
};

pub struct PerOxoState {
    pub connection_manager: Arc<ConnectionManager>,
    pub router_sender: mpsc::Sender<RouterMessage>,
    pub auth_client: AuthClient,
    /// Broadcast that signals active WebSocket sessions to close during
    /// graceful shutdown.
    pub drain_tx: tokio::sync::broadcast::Sender<()>,
    #[cfg(feature = "persistence")]
    pub chat_client: ChatClient,
    /// Shared persistence admission and shutdown handle. Kept here so the
    /// process shutdown path can stop admitting work and drain admitted jobs
    /// after the WebSocket server has closed.
    #[cfg(any(feature = "mongo_db", feature = "persistence"))]
    pub persistence: Arc<PersistenceService>,
    /// Process/project-scoped local DIRECT authority. `None` keeps the legacy
    /// remote-claim path unchanged for every project.
    pub local_authority: Option<Arc<LocalDirectAuthority>>,
    /// Independent redrive worker for the same project. Present exactly when
    /// `local_authority` is present.
    #[cfg(feature = "persistence")]
    local_persistence: Option<LocalPersistenceLifecycle>,
}

#[cfg(feature = "persistence")]
struct LocalPersistenceLifecycle {
    shutdown: tokio::sync::watch::Sender<bool>,
    handle: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

#[cfg(feature = "persistence")]
struct WorkerFenceGuard {
    authority: Arc<LocalDirectAuthority>,
    shutdown: tokio::sync::watch::Sender<bool>,
}

#[cfg(feature = "persistence")]
impl Drop for WorkerFenceGuard {
    fn drop(&mut self) {
        if !*self.shutdown.borrow() {
            self.authority
                .fail_closed("local persistence worker terminated");
        }
    }
}

impl PerOxoState {
    async fn new(
        #[cfg(feature = "persistence")] chat_service_client: ChatClient,
        #[cfg(any(feature = "mongo_db", feature = "persistence"))] persistence: Arc<
            PersistenceService,
        >,
        auth_client: AuthClient,
        local_authority: Option<Arc<LocalDirectAuthority>>,
        #[cfg(feature = "persistence")] local_persistence: Option<LocalPersistenceLifecycle>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let (router, router_sender) = MessageRouter::new(
            #[cfg(any(feature = "mongo_db", feature = "persistence"))]
            persistence.clone(),
        );

        // Supervisor: if the router task panics, the in-process user registry
        // (the only authoritative presence/routing state) is unrecoverable.
        // Log it, record a metric, and exit so the container restarts with a
        // fresh instance — without this, a single panic silently kills all
        // routing while sessions keep queueing into a dead mailbox.
        tokio::spawn(async move {
            if let Err(join_error) = tokio::spawn(router.run()).await {
                if join_error.is_panic() {
                    crate::metrics::Metrics::router_panicked();
                    tracing::error!("MessageRouter panicked: {}", join_error);
                } else {
                    tracing::error!("MessageRouter task cancelled: {}", join_error);
                }
                std::process::exit(1);
            }
        });

        let (drain_tx, _) = tokio::sync::broadcast::channel(1);
        #[cfg(feature = "persistence")]
        let connection_manager = Arc::new(ConnectionManager::with_chat_client(
            router_sender.clone(),
            drain_tx.clone(),
            chat_service_client.clone(),
            local_authority.clone(),
        ));
        #[cfg(not(feature = "persistence"))]
        let connection_manager = Arc::new(ConnectionManager::new(
            router_sender.clone(),
            drain_tx.clone(),
            Arc::new(crate::actors::user_session::identity::UnavailableClaimer),
            local_authority.clone(),
        ));

        Ok(Self {
            connection_manager,
            router_sender,
            auth_client,
            drain_tx,
            #[cfg(feature = "persistence")]
            chat_client: chat_service_client,
            #[cfg(any(feature = "mongo_db", feature = "persistence"))]
            persistence,
            local_authority,
            #[cfg(feature = "persistence")]
            local_persistence,
        })
    }

    /// Stops admitting new persistence work and waits up to `grace` for
    /// already-admitted jobs to finish. Called after the WebSocket server has
    /// drained, so admitted writes get their bounded attempt.
    ///
    /// This is a process-local drain, not crash recovery. Work still sitting in
    /// the router mailbox when admission closes is rejected rather than
    /// persisted; the router is not given an idle barrier before this call.
    #[cfg(any(feature = "mongo_db", feature = "persistence"))]
    pub async fn shutdown_persistence(&self, grace: std::time::Duration) {
        self.persistence.shutdown(grace).await;
    }

    /// Stop the redrive worker after ingress has stopped, then let the journal
    /// close. Unresolved rows stay on disk.
    #[cfg(feature = "persistence")]
    pub async fn shutdown_local_persistence(&self) {
        const LOCAL_REDRIVE_SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

        let Some(lifecycle) = &self.local_persistence else {
            return;
        };
        let _ = lifecycle.shutdown.send(true);

        let handle = lifecycle
            .handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let Some(mut handle) = handle else {
            return;
        };

        match tokio::time::timeout(LOCAL_REDRIVE_SHUTDOWN_GRACE, &mut handle).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) if error.is_cancelled() => {}
            Ok(Err(error)) => {
                tracing::error!("local persistence worker task failed: {error}");
            }
            Err(_) => {
                tracing::warn!("local persistence worker did not stop within budget; aborting");
                handle.abort();
                let _ = handle.await;
            }
        }
    }

    /// Stop the local journal only after WebSocket ingress, the existing
    /// persistence drain and the redrive shutdown have completed. Unresolved
    /// rows remain retained on disk.
    pub async fn shutdown_local_authority(&self) {
        if let Some(local_authority) = &self.local_authority {
            if let Err(error) = local_authority.shutdown().await {
                tracing::error!(
                    reason = error.as_str(),
                    "local authority journal shutdown failed"
                );
            }
        }
    }
}

pub struct PerOxoStateBuilder {
    #[cfg(feature = "persistence")]
    connection_url: Option<String>,
    #[cfg(feature = "mongo_db")]
    mongo_config: Option<MongoDbConfig>,
    auth_url: Option<String>,
    local_authority_startup: Option<LocalAuthorityStartup>,
}

impl Default for PerOxoStateBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl PerOxoStateBuilder {
    pub fn new() -> Self {
        Self {
            #[cfg(feature = "persistence")]
            connection_url: None,
            #[cfg(feature = "mongo_db")]
            mongo_config: None,
            auth_url: None,
            local_authority_startup: None,
        }
    }

    #[cfg(feature = "persistence")]
    pub fn with_persistence_connection_url(mut self, url: impl Into<String>) -> Self {
        self.connection_url = Some(url.into());
        self
    }

    #[cfg(feature = "mongo_db")]
    pub fn with_mongo_config(mut self, config: MongoDbConfig) -> Self {
        self.mongo_config = Some(config);
        self
    }

    #[cfg(feature = "mongo_db")]
    pub fn with_mango_db_connection_url(mut self, url: impl Into<String>) -> Self {
        self.mongo_config = Some(MongoDbConfig::new(url));
        self
    }

    pub fn with_auth_url(mut self, url: impl Into<String>) -> Self {
        self.auth_url = Some(url.into());
        self
    }

    /// Request activation of the project-scoped local DIRECT authority.
    /// Activation still requires the authenticated readiness probe and an
    /// existing validated journal; passing this does not bypass either.
    pub fn with_local_authority_startup(mut self, startup: LocalAuthorityStartup) -> Self {
        self.local_authority_startup = Some(startup);
        self
    }

    pub async fn build(self) -> Result<PerOxoState, Box<dyn std::error::Error>> {
        #[cfg(feature = "persistence")]
        let chat_service_client = if let Some(url) = self.connection_url {
            use crate::connections::connect_chat_service_client;
            connect_chat_service_client(url).await?
        } else {
            return Err("connection_url required when persistence is enabled".into());
        };

        #[cfg(feature = "mongo_db")]
        let (mango_db_client, mongo_config) = if let Some(config) = self.mongo_config {
            use crate::connections::connect_mongo_db_client;
            let client = connect_mongo_db_client(&config.connection_url).await?;
            (client, config)
        } else {
            return Err("mongo_config required when mongo_db is enabled".into());
        };

        let auth_service_client = if let Some(url) = self.auth_url {
            use crate::connections::connect_auth_service_client;
            connect_auth_service_client(url).await?
        } else {
            return Err("auth_url is required".into());
        };

        #[cfg(any(feature = "mongo_db", feature = "persistence"))]
        let persistence = Arc::new(PersistenceService::new(
            #[cfg(feature = "persistence")]
            chat_service_client.clone(),
            #[cfg(feature = "mongo_db")]
            mango_db_client,
            #[cfg(feature = "mongo_db")]
            mongo_config,
        ));

        // Readiness is checked before the journal is opened. A configured
        // local authority that the server does not confirm fails startup;
        // it never proceeds with the legacy remote minter for that project.
        #[cfg(feature = "persistence")]
        let (local_authority, local_persistence) = match self.local_authority_startup {
            Some(startup) => {
                let authority =
                    Arc::new(local_authority::activate(&startup, &chat_service_client).await?);

                let credential = match MirrorAuthorityCredential::new(
                    authority.mirror_authority().credential().to_string(),
                ) {
                    Ok(credential) => credential,
                    Err(error) => {
                        let _ = authority.shutdown().await;
                        return Err(Box::new(error));
                    }
                };
                let worker = match LocalPersistenceWorker::new(
                    LocalPersistenceConfig {
                        project_id: authority.project_id().to_string(),
                        dataset_epoch: authority.dataset_epoch(),
                        ..Default::default()
                    },
                    authority.journal().clone(),
                    chat_service_client.clone(),
                    credential,
                ) {
                    Ok(worker) => worker,
                    Err(error) => {
                        let _ = authority.shutdown().await;
                        return Err(Box::new(error));
                    }
                };

                let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
                let fence_guard = WorkerFenceGuard {
                    authority: authority.clone(),
                    shutdown: shutdown_tx.clone(),
                };
                let worker_authority = authority.clone();
                let worker_shutdown = shutdown_tx.clone();
                let handle = tokio::spawn(async move {
                    let result = worker.run(shutdown_rx).await;
                    if !*worker_shutdown.borrow() {
                        if let Err(fatal) = &result {
                            let diagnostic = match fatal {
                                LocalPersistenceFatal::AuthorityFenced { diagnostic } => {
                                    *diagnostic
                                }
                                _ => "local persistence worker terminated",
                            };
                            worker_authority.fail_closed(diagnostic);
                            tracing::error!(diagnostic, "local persistence worker stopped");
                        }
                    }
                    // The guard also covers a panic: any worker exit before a
                    // requested shutdown fences further local admissions.
                    drop(fence_guard);
                });

                // Give the task one scheduler turn. If it already terminated,
                // do not expose a partially active authority to sessions.
                tokio::task::yield_now().await;
                if handle.is_finished() {
                    let _ = handle.await;
                    let diagnostic = authority
                        .fence_diagnostic()
                        .unwrap_or("local persistence worker terminated");
                    let _ = authority.shutdown().await;
                    return Err(Box::<dyn std::error::Error>::from(format!(
                        "local persistence worker failed at startup: {diagnostic}"
                    )));
                }

                tracing::info!(
                    "LOCAL DIRECT authority activated after mirror readiness, journal open and redrive start"
                );
                (
                    Some(authority),
                    Some(LocalPersistenceLifecycle {
                        shutdown: shutdown_tx,
                        handle: std::sync::Mutex::new(Some(handle)),
                    }),
                )
            }
            None => (None, None),
        };
        #[cfg(not(feature = "persistence"))]
        let local_authority = if self.local_authority_startup.is_some() {
            return Err("local authority requires the persistence feature".into());
        } else {
            None
        };

        PerOxoState::new(
            #[cfg(feature = "persistence")]
            chat_service_client,
            #[cfg(any(feature = "mongo_db", feature = "persistence"))]
            persistence,
            auth_service_client,
            local_authority,
            #[cfg(feature = "persistence")]
            local_persistence,
        )
        .await
    }
}
