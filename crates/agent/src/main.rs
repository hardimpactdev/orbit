//! The Orbit Omega node agent: one binary. `observer` reports node state and events; `executor` carries out actions.

mod executor;
mod observer;

use anyhow::Context;
use chrono::{DateTime, Utc};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct Config {
    pub nats_url: String,
    pub node: String,
}

impl Config {
    fn from_env() -> anyhow::Result<Self> {
        Ok(Self {
            nats_url: std::env::var("OMEGA_NATS_URL")
                .unwrap_or_else(|_| "nats://127.0.0.1:4222".into()),
            node: std::env::var("OMEGA_NODE").context("OMEGA_NODE is required")?,
        })
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let config = Config::from_env()?;
    anyhow::ensure!(
        !config.node.is_empty() && !config.node.contains(['.', '*', '>', ' ']),
        "OMEGA_NODE must be a single NATS subject token"
    );
    let started_at: DateTime<Utc> = Utc::now();
    let client = async_nats::connect(&config.nats_url)
        .await
        .with_context(|| format!("connect to NATS at {}", config.nats_url))?;
    tracing::info!(node = %config.node, nats = %config.nats_url, "orbit-omega-agent started");

    let observer = tokio::spawn(observer::run(
        client.clone(),
        config.node.clone(),
        started_at,
    ));
    let executor = tokio::spawn(executor::run(client, config.node, started_at));

    tokio::select! {
        res = observer => res??,
        res = executor => res??,
        _ = tokio::signal::ctrl_c() => tracing::info!("shutting down"),
    }
    Ok(())
}
