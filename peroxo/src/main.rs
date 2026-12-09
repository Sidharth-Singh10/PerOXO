use per_oxo::{
    actors::user_session::local_authority::{LocalAuthorityMode, LocalAuthorityStartup},
    config::Config,
    startup, telemetry,
};
use std::sync::Arc;

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();

    let config = match Config::from_env() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("invalid configuration: {e}");
            std::process::exit(1);
        }
    };

    telemetry::init_tracing(&config.rust_log);

    // With the default `sqlite-journal` feature, an absent mode selects the
    // synthetic/disposable authority and requires its full configuration;
    // other builds keep the legacy disabled default. Explicit `disabled`
    // always uses the unchanged legacy claim/persistence path. A synthetic
    // mode is activated inside state construction only after the authenticated
    // chat-service readiness probe and the existing-journal open both succeed.
    let local_authority = match LocalAuthorityStartup::from_env() {
        Ok(startup) => startup,
        Err(e) => {
            tracing::error!("invalid local authority startup configuration: {e}");
            std::process::exit(1);
        }
    };
    local_authority.log_startup_status();
    let local_authority_startup = (local_authority.mode()
        == LocalAuthorityMode::SyntheticDisposable)
        .then_some(local_authority);

    let state = match startup::build_state(&config, local_authority_startup).await {
        Ok(s) => Arc::new(s),
        Err(e) => {
            tracing::error!("Failed to build PerOxoState: {:?}", e);
            std::process::exit(1);
        }
    };

    if let Err(e) = startup::run(&config, state).await {
        tracing::error!("Server error: {:?}", e);
        // A container that exits 0 is treated as a clean completion by the
        // runtime, so a fatal serve error must be visible in the exit status.
        std::process::exit(1);
    }
}
