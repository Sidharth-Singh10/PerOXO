use crate::chat_services::ChatServiceImpl;
use ::chat_service::conversation_isolation;
use scylla::client::session_builder::SessionBuilder;
use scylla::client::{execution_profile::ExecutionProfile, session::Session};
use scylla::policies::retry::FallthroughRetryPolicy;
use scylla::statement::SerialConsistency;
use scylla::statement::prepared::PreparedStatement;
use std::env;
use std::error::Error;
use std::sync::Arc;
use tonic::transport::Server;
use tonic_health::server::health_reporter;
mod chat_services;
mod errors;
mod grpc_auth;
mod queries;
mod sync_projection;
use crate::chat_service::chat_service_server::ChatServiceServer;
use crate::migrations::migration::run_database_migrations;
pub mod chat_service {
    tonic::include_proto!("chat_service");
}
mod migrations;
mod utils;

#[cfg(test)]
mod conversation_isolation_tests;
#[cfg(test)]
mod identity_integration_tests;
#[cfg(test)]
mod tests_scylla;

pub struct Queries {
    pub q_fetch_after_message_id: PreparedStatement,
    pub q_claim_identity: PreparedStatement,
    pub q_lookup_claim: PreparedStatement,
}

pub async fn prepare_queries(
    session: &Session,
) -> Result<Arc<Queries>, Box<dyn std::error::Error>> {
    // One row beyond the page budget, so `fetch_messages_after` can report that
    // the LIMIT was hit instead of silently truncating. The extra row is
    // dropped before the page is returned (`split_sync_page`), so the client
    // still sees at most `SYNC_PAGE_LIMIT` rows, and the ordering is unchanged.
    let query_text = format!(
        "SELECT conversation_id, message_id, sender_id, recipient_id, message_text, created_at,
                client_message_id
         FROM affinity.direct_messages
         WHERE project_id = ? AND conversation_id = ? AND message_id > ?
         LIMIT {}",
        crate::queries::SYNC_PAGE_LIMIT + 1
    );

    let q_fetch_after_message_id = session.prepare(query_text).await?;

    // Claim writes a single immutable row per exact scope tuple. The `IF NOT
    // EXISTS` makes it a lightweight transaction, so serial consistency is set
    // explicitly ("local" is correct for a single-datacenter deployment)
    // instead of relying on a driver default.
    let claim_text = r#"
        INSERT INTO affinity.message_identity
            (project_id, sender_id, kind, destination_id, client_message_id,
             message_id, created_at, payload_fingerprint)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?)
        IF NOT EXISTS
    "#;
    let mut q_claim_identity = session.prepare(claim_text).await?;
    q_claim_identity.set_serial_consistency(Some(SerialConsistency::LocalSerial));
    q_claim_identity.set_consistency(crate::utils::write_consistency());

    let q_lookup_claim = session
        .prepare(
            "SELECT message_id, created_at, payload_fingerprint \
             FROM affinity.message_identity \
             WHERE project_id = ? AND sender_id = ? AND kind = ? \
             AND destination_id = ? AND client_message_id = ?",
        )
        .await?;

    Ok(Arc::new(Queries {
        q_fetch_after_message_id,
        q_claim_identity,
        q_lookup_claim,
    }))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let scylla_host = env::var("SCYLLA_HOST").unwrap_or_else(|_| "127.0.0.1:9042".to_string());

    let grpc_addr = env::var("GRPC_ADDR")?;

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("error".parse().unwrap()), // deepest log level
        )
        .with_target(true)
        .with_line_number(true)
        .init();

    // Scylla session
    println!("Running database migrations...");
    run_database_migrations(&scylla_host).await?;

    let profile = ExecutionProfile::builder()
        .consistency(crate::utils::write_consistency())
        // Business traffic owns its retries (the gateway's bounded loop).
        // The driver's default policy would retry some classes underneath us
        // even for non-idempotent statements (Unavailable at most once,
        // ReadTimeout shapes, WriteTimeout(BatchLog) at most once), which
        // would nest retries and make the gateway's budget inaccurate.
        // Migration keeps its own profile and the default policy.
        .retry_policy(Arc::new(FallthroughRetryPolicy::new()))
        .build();

    let session: Session = SessionBuilder::new()
        .known_node(&scylla_host)
        .default_execution_profile_handle(profile.into_handle())
        .build()
        .await?;
    let session_arc = Arc::new(session);
    let queries = prepare_queries(&session_arc).await?;

    let chat_service = ChatServiceImpl::new(Arc::clone(&session_arc), Arc::clone(&queries));

    // The direct P2 projection is part of the same explicitly provisioned
    // authority namespace as the supplied-canonical mirror. A disabled mirror
    // starts without running projection CQL or preparing its statements.
    let sync_projection = if chat_service.sync_projection_configured() {
        crate::sync_projection::run_sync_projection_migration(&session_arc).await?;
        Some(Arc::new(
            crate::sync_projection::SyncProjection::new(Arc::clone(&session_arc)).await?,
        ))
    } else {
        None
    };
    let chat_service = chat_service.with_sync_projection(sync_projection);

    // Every business RPC must present the shared service secret. Health checks
    // stay unauthenticated so the container probe keeps working.
    let grpc_secret = grpc_auth::require_shared_secret("chat-service")?;
    let service = ChatServiceServer::with_interceptor(chat_service, move |request| {
        grpc_auth::authorize(&grpc_secret, request)
    });
    let addr = grpc_addr.parse()?;

    let (health_reporter, health_service) = health_reporter();
    health_reporter
        .set_serving::<ChatServiceServer<ChatServiceImpl>>()
        .await;

    println!("ChatService gRPC server listening on {}", addr);

    // Start the gRPC server
    Server::builder()
        .add_service(health_service)
        .add_service(service)
        .serve(addr)
        .await?;

    Ok(())
}
