//! The Orbit Gateway: HTTP API, MCP, SQLite state and auth. Runs on the gateway node's host.

mod api;
mod app;
mod db;
mod heartbeats;
#[cfg(test)]
mod laravel_base;
mod operations;
mod redact;
mod secret;

use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use anyhow::Context;

#[derive(Clone)]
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
        app::listen_address(&self.listen)?;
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

impl AppState {
    /// Opens the database and connects to NATS.
    pub async fn connect(config: &Config) -> anyhow::Result<Self> {
        let conn = db::open(&config.db_path)
            .with_context(|| format!("open database {}", config.db_path))?;
        let nats = async_nats::connect(&config.nats_url)
            .await
            .with_context(|| format!("connect to NATS at {}", config.nats_url))?;
        Ok(Self {
            db: Arc::new(Mutex::new(conn)),
            nats,
            subject_prefix: config.subject_prefix.as_str().into(),
            token: config.token.as_str().into(),
            started_at: chrono::Utc::now(),
            node_add_timeout: chrono::TimeDelta::seconds(config.node_add_timeout_secs),
            domain_suffix: config.domain_suffix.as_str().into(),
        })
    }
}

fn main() -> ExitCode {
    let config = match Config::from_env().and_then(|c| c.validate().map(|()| c)) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("orbit-gateway: {err:#}");
            return ExitCode::FAILURE;
        }
    };
    app::serve(config).run()
}
