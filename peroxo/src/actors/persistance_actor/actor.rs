#[cfg(feature = "persistence")]
use crate::grpc_auth::ChatClient;

#[cfg(feature = "mongo_db")]
use crate::mongo_db::config::MongoDbConfig;
use std::sync::Arc;
use std::time::Duration;

use super::scheduler::{PersistenceScheduler, SchedulerConfig};

pub struct PersistenceService {
    #[cfg(feature = "persistence")]
    pub chat_service_client: ChatClient,
    #[cfg(feature = "mongo_db")]
    pub mango_db_client: mongodb::Client,
    #[cfg(feature = "mongo_db")]
    pub mongo_config: MongoDbConfig,
    /// Bounded, per-class admission. A work permit is reserved before a task
    /// is spawned, so a slow or failed backend can only ever leave a fixed
    /// number of persistence tasks alive.
    pub(crate) scheduler: Arc<PersistenceScheduler>,
}

impl PersistenceService {
    pub fn new(
        #[cfg(feature = "persistence")] chat_service_client: ChatClient,
        #[cfg(feature = "mongo_db")] mango_db_client: mongodb::Client,
        #[cfg(feature = "mongo_db")] mongo_config: MongoDbConfig,
    ) -> Self {
        Self {
            #[cfg(feature = "persistence")]
            chat_service_client,
            #[cfg(feature = "mongo_db")]
            mango_db_client,
            #[cfg(feature = "mongo_db")]
            mongo_config,
            scheduler: Arc::new(PersistenceScheduler::new(SchedulerConfig::default())),
        }
    }

    /// Stops admitting new persistence work and waits up to `grace` for
    /// admitted jobs to finish. Idempotent; safe to call from shutdown.
    pub async fn shutdown(&self, grace: Duration) {
        self.scheduler.shutdown(grace).await;
    }
}
