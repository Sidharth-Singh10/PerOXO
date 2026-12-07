use per_oxo::{config::Config, startup, telemetry};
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

    let state = match startup::build_state(&config).await {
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
