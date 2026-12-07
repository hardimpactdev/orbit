//! The Orbit Gateway: HTTP API, MCP, SQLite state and auth. Runs on the gateway node's host.

mod api;
mod db;
mod heartbeats;
#[cfg(test)]
mod laravel_base;
mod operations;
mod redact;
mod secret;

use std::sync::{Arc, Mutex};

use anyhow::Context;

pub struct Config {
    pub nats_url: String,
    pub subject_prefix: String,
    pub db_path: String,
    pub listen: String,
    pub token: String,
    pub node_add_timeout_secs: i64,
    pub domain_suffix: String,
}

impl Config {
    fn from_env() -> anyhow::Result<Self> {
        let var =
            |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.into());
        let token = std::env::var("ORBIT_TOKEN").context("ORBIT_TOKEN is required")?;
        anyhow::ensure!(!token.is_empty(), "ORBIT_TOKEN must not be empty");
        Ok(Self {
            nats_url: var("ORBIT_NATS_URL", "nats://127.0.0.1:4222"),
            subject_prefix: var("ORBIT_SUBJECT_PREFIX", orbit_proto::DEFAULT_SUBJECT_PREFIX),
            db_path: var("ORBIT_DB", "orbit.db"),
            listen: var("ORBIT_LISTEN", "127.0.0.1:8080"),
            token,
            node_add_timeout_secs: var("ORBIT_NODE_ADD_TIMEOUT_SECS", "600")
                .parse()
                .context("ORBIT_NODE_ADD_TIMEOUT_SECS must be a number of seconds")?,
            domain_suffix: var("ORBIT_DOMAIN_SUFFIX", "orbit"),
        })
    }

    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            orbit_proto::is_subject_token(&self.subject_prefix),
            "ORBIT_SUBJECT_PREFIX must be a single NATS subject token"
        );
        anyhow::ensure!(
            api::valid_domain_suffix(&self.domain_suffix),
            "ORBIT_DOMAIN_SUFFIX must be a domain such as orbit or omega"
        );
        Ok(())
    }
}

/// Shared state for HTTP handlers and background loops.
#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Mutex<rusqlite::Connection>>,
    pub nats: async_nats::Client,
    /// The NATS subject prefix shared with every agent.
    pub subject_prefix: Arc<str>,
    pub token: Arc<str>,
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// How long node.add waits for the node's first heartbeat.
    pub node_add_timeout: chrono::TimeDelta,
    /// The domain every private Route ends in (`ORBIT_DOMAIN_SUFFIX`), such as `orbit`.
    pub domain_suffix: Arc<str>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let config = Config::from_env()?;
    config.validate()?;
    let conn =
        db::open(&config.db_path).with_context(|| format!("open database {}", config.db_path))?;
    let nats = async_nats::connect(&config.nats_url)
        .await
        .with_context(|| format!("connect to NATS at {}", config.nats_url))?;
    let state = AppState {
        db: Arc::new(Mutex::new(conn)),
        nats,
        subject_prefix: config.subject_prefix.as_str().into(),
        token: config.token.into(),
        started_at: chrono::Utc::now(),
        node_add_timeout: chrono::TimeDelta::seconds(config.node_add_timeout_secs),
        domain_suffix: config.domain_suffix.as_str().into(),
    };
    operations::resume(&state).context("resume operations")?;

    let heartbeats = tokio::spawn(heartbeats::run(state.clone()));

    let listener = tokio::net::TcpListener::bind(&config.listen)
        .await
        .with_context(|| format!("listen on {}", config.listen))?;
    tracing::info!(listen = %config.listen, db = %config.db_path, nats = %config.nats_url, subjects = %config.subject_prefix, "orbit-gateway started");

    tokio::select! {
        res = axum::serve(listener, api::router(state)).with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        }) => res?,
        res = heartbeats => res??,
    }
    Ok(())
}
