use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use clap::Parser;
use tokio::sync::RwLock;
use tracing_subscriber::EnvFilter;

use orest::auth::JwtAuthenticator;
use orest::config::AppConfig;
use orest::db::{Database, UnavailableDatabase};
use orest::schema::SchemaCache;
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

    let schema_cache = Arc::new(RwLock::new(SchemaCache::new(
        config.db.schemas.clone(),
        config.db.identifier_case,
    )));
    let schema_loaded = Arc::new(AtomicBool::new(false));
    let database = init_database(&config, schema_cache.clone(), schema_loaded.clone()).await;

    let state = Arc::new(AppState {
        auth: Arc::new(JwtAuthenticator::from_config(&config.auth)),
        schema: schema_cache,
        schema_loaded,
        db: database,
        config: Arc::new(config),
    });

    let address: SocketAddr = format!("{}:{}", state.config.server.host, state.config.server.port)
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
/// schema cache at startup, retrying in the background if the database is not
/// reachable yet (request handling reports PGRST002/503 until then).
#[cfg(feature = "oracle")]
async fn init_database(
    config: &AppConfig,
    schema: Arc<RwLock<SchemaCache>>,
    schema_loaded: Arc<AtomicBool>,
) -> Arc<dyn Database> {
    match orest::db::oracle::start(config, schema, schema_loaded).await {
        Ok(database) => database,
        Err(error) => {
            tracing::error!(
                %error,
                "the database is unavailable; serving PGRST002 until it can be reached"
            );
            Arc::new(UnavailableDatabase)
        }
    }
}

/// Without the `oracle` feature there is no driver. The cache is treated as
/// loaded but stays empty, which keeps the HTTP layer usable offline (the
/// OpenAPI document is served, unknown resources report PGRST205) and every
/// actual query reports PGRST002/503.
#[cfg(not(feature = "oracle"))]
async fn init_database(
    _config: &AppConfig,
    _schema: Arc<RwLock<SchemaCache>>,
    schema_loaded: Arc<AtomicBool>,
) -> Arc<dyn Database> {
    schema_loaded.store(true, std::sync::atomic::Ordering::Relaxed);
    Arc::new(UnavailableDatabase)
}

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
