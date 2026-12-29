use std::net::SocketAddr;
use std::path::PathBuf;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use orest::config::AppConfig;
use orest::server::{AppState, router};

#[derive(Debug, Parser)]
#[command(
    name = "orest",
    version,
    about = "PostgREST-compatible REST API server for Oracle Database"
)]
struct Cli {
    /// Path to the configuration file (PostgREST-style `key = value`).
    config: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let config = AppConfig::load(cli.config.as_deref())?;
    init_tracing(&config.log_level);

    tracing::info!(
        schemas = ?config.db.schemas,
        connect_string = %config.db.connect_string,
        "starting orest"
    );

    // The file path travels with the state so `POST /_reload` re-reads the same
    // file (and the environment on top of it).
    let state = AppState::start(config, cli.config.clone()).await;
    let (host, port) = {
        let generation = state.generation().await;
        (
            generation.config.server.host.clone(),
            generation.config.server.port,
        )
    };

    let address: SocketAddr = format!("{host}:{port}")
        .parse()
        .map_err(|error| format!("invalid server address: {error}"))?;
    let listener = tokio::net::TcpListener::bind(address).await?;
    tracing::info!(%address, "listening");

    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

/// With the `oracle` feature the server owns a connection pool and loads the
fn init_tracing(level: &str) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("orest={level},tower_http={level}")));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    ctrl_c.await;
    tracing::info!("shutting down");
}
