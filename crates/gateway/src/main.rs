//! The Orbit Omega Gateway: HTTP API, MCP, SQLite state and auth. Runs on the gateway node's host.

mod api;
mod db;
mod heartbeats;
mod operations;

use std::sync::{Arc, Mutex};

use anyhow::Context;

pub struct Config {
    pub nats_url: String,
    pub db_path: String,
    pub listen: String,
    pub token: String,
    pub node_add_timeout_secs: i64,
}

impl Config {
    fn from_env() -> anyhow::Result<Self> {
        let var =
            |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.into());
        let token = std::env::var("OMEGA_TOKEN").context("OMEGA_TOKEN is required")?;
        anyhow::ensure!(!token.is_empty(), "OMEGA_TOKEN must not be empty");
        Ok(Self {
            nats_url: var("OMEGA_NATS_URL", "nats://127.0.0.1:4222"),
            db_path: var("OMEGA_DB", "orbit-omega.db"),
            listen: var("OMEGA_LISTEN", "127.0.0.1:8080"),
            token,
            node_add_timeout_secs: var("OMEGA_NODE_ADD_TIMEOUT_SECS", "600")
                .parse()
                .context("OMEGA_NODE_ADD_TIMEOUT_SECS must be a number of seconds")?,
        })
    }
}

/// Shared state for HTTP handlers and background loops.
#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Mutex<rusqlite::Connection>>,
    pub nats: async_nats::Client,
    pub token: Arc<str>,
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// How long node.add waits for the node's first heartbeat.
    pub node_add_timeout: chrono::TimeDelta,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let config = Config::from_env()?;
    let conn =
        db::open(&config.db_path).with_context(|| format!("open database {}", config.db_path))?;
    let nats = async_nats::connect(&config.nats_url)
        .await
        .with_context(|| format!("connect to NATS at {}", config.nats_url))?;
    let state = AppState {
        db: Arc::new(Mutex::new(conn)),
        nats,
        token: config.token.into(),
        started_at: chrono::Utc::now(),
        node_add_timeout: chrono::TimeDelta::seconds(config.node_add_timeout_secs),
    };
    operations::resume(&state).context("resume operations")?;

    let heartbeats = tokio::spawn(heartbeats::run(state.clone()));

    let listener = tokio::net::TcpListener::bind(&config.listen)
        .await
        .with_context(|| format!("listen on {}", config.listen))?;
    tracing::info!(listen = %config.listen, db = %config.db_path, nats = %config.nats_url, "orbit-omega-gateway started");

    tokio::select! {
        res = axum::serve(listener, api::router(state)).with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        }) => res?,
        res = heartbeats => res??,
    }
    Ok(())
}
