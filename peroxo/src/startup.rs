use crate::{
    actors::user_session::local_authority::LocalAuthorityStartup,
    config::Config,
    peroxo_route,
    state::{PerOxoState, PerOxoStateBuilder},
};
use std::sync::Arc;
use std::time::Duration;
use tokio::signal;

const SHUTDOWN_GRACE: Duration = Duration::from_secs(15);

async fn await_shutdown<F, S>(
    server: F,
    shutdown_started: S,
    grace: Duration,
) -> Result<F::Output, tokio::time::error::Elapsed>
where
    F: std::future::Future,
    S: std::future::Future,
{
    tokio::pin!(server);
    tokio::select! {
        result = &mut server => Ok(result),
        // Losing the notifier also starts a bounded drain: do not leave a
        // server running indefinitely if its shutdown-signalling task fails.
        _ = shutdown_started => tokio::time::timeout(grace, server).await,
    }
}

async fn notify_shutdown<S: std::future::Future>(
    signal: S,
    started: tokio::sync::oneshot::Sender<()>,
    drain: tokio::sync::broadcast::Sender<()>,
) {
    signal.await;
    tracing::info!("Shutting down, draining WebSocket sessions");
    let _ = started.send(());
    let _ = drain.send(());
}

pub async fn build_state(
    config: &Config,
    local_authority_startup: Option<LocalAuthorityStartup>,
) -> Result<PerOxoState, Box<dyn std::error::Error>> {
    let mut builder = PerOxoStateBuilder::new()
        .with_persistence_connection_url(&config.chat_service_addr)
        .with_auth_url(&config.auth_service_addr);
    if let Some(startup) = local_authority_startup {
        builder = builder.with_local_authority_startup(startup);
    }
    builder.build().await
}

async fn shutdown_signal() {
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
        tracing::info!("Ctrl+C received");
    };

    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
        tracing::info!("SIGTERM received");
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

pub async fn run(
    config: &Config,
    state: Arc<PerOxoState>,
) -> Result<(), Box<dyn std::error::Error>> {
    let app = peroxo_route(state.clone());
    let listener = tokio::net::TcpListener::bind(&config.service_addr).await?;
    tracing::info!("Per-OXO service listening on {}", config.service_addr);

    // Metrics are served on a separate, internal listener so that the public
    // chat port exposes only `/ws` and `/conversations`.
    let metrics_listener = tokio::net::TcpListener::bind(&config.metrics_addr).await?;
    tracing::info!("Per-OXO metrics listening on {}", config.metrics_addr);
    tokio::spawn(async move {
        if let Err(e) = axum::serve(metrics_listener, crate::metrics_route()).await {
            tracing::error!("metrics server error: {e}");
        }
    });

    let drain_tx = state.drain_tx.clone();
    let (shutdown_started_tx, shutdown_started_rx) = tokio::sync::oneshot::channel();

    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(notify_shutdown(
        shutdown_signal(),
        shutdown_started_tx,
        drain_tx,
    ));

    // The deadline starts at shutdown, not when the listener starts serving.
    let server_result =
        match await_shutdown(async { server.await }, shutdown_started_rx, SHUTDOWN_GRACE).await {
            Ok(result) => result,
            Err(_) => {
                tracing::warn!(
                    grace_seconds = SHUTDOWN_GRACE.as_secs(),
                    "Session shutdown timed out; proceeding to bounded persistence drain"
                );
                Ok(())
            }
        };

    // Already-admitted work gets a separate bounded completion budget. This
    // runs even when the server itself failed, so a serve error cannot strand
    // admitted writes. It is process-local draining, not crash recovery.
    // Ingress has stopped. Signal the independent redrive first, give it a
    // bounded stop, then drain admitted legacy persistence, then close the
    // local journal. Any unresolved local rows stay retained on disk.
    #[cfg(feature = "persistence")]
    state.shutdown_local_persistence().await;
    #[cfg(any(feature = "mongo_db", feature = "persistence"))]
    state.shutdown_persistence(SHUTDOWN_GRACE).await;
    state.shutdown_local_authority().await;

    server_result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_budget_does_not_limit_normal_server_lifetime() {
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(await_shutdown(
            finish_rx,
            shutdown_rx,
            Duration::from_millis(10),
        ));
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            !task.is_finished(),
            "shutdown budget started before shutdown"
        );
        finish_tx.send(()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .is_ok()
        );
        drop(shutdown_tx);
    }

    #[tokio::test]
    async fn shutdown_budget_bounds_a_stuck_server_after_signal() {
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(await_shutdown(
            std::future::pending::<()>(),
            shutdown_rx,
            Duration::from_millis(10),
        ));
        shutdown_tx.send(()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
    }

    #[tokio::test]
    async fn notifications_wait_for_the_shutdown_signal() {
        let (signal_tx, signal_rx) = tokio::sync::oneshot::channel::<()>();
        let (started_tx, mut started_rx) = tokio::sync::oneshot::channel::<()>();
        let (drain_tx, mut drain_rx) = tokio::sync::broadcast::channel(1);
        let task = tokio::spawn(notify_shutdown(signal_rx, started_tx, drain_tx));

        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut started_rx)
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(10), drain_rx.recv())
                .await
                .is_err()
        );
        signal_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), started_rx)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), drain_rx.recv())
            .await
            .unwrap()
            .unwrap();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn server_result_is_preserved_when_it_finishes_during_grace() {
        let (signal_tx, signal_rx) = tokio::sync::oneshot::channel::<()>();
        let (observed_tx, observed_rx) = tokio::sync::oneshot::channel::<()>();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel::<u8>();
        let shutdown = async move {
            signal_rx.await.unwrap();
            observed_tx.send(()).unwrap();
        };
        let task = tokio::spawn(await_shutdown(finish_rx, shutdown, Duration::from_secs(1)));
        signal_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), observed_rx)
            .await
            .unwrap()
            .unwrap();
        finish_tx.send(42).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .unwrap(),
            42
        );
    }
}
