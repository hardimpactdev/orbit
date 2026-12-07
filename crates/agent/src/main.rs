//! The Orbit node agent: one binary. `observer` reports node state and events; `executor` carries out actions.

mod executor;
mod observer;

use anyhow::Context;
use chrono::{DateTime, Utc};
use orbit_proto::{DEFAULT_AGENT_UNIT, DEFAULT_SUBJECT_PREFIX, is_subject_token, subject};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct Config {
    pub nats_url: String,
    pub node: String,
    pub subject_prefix: String,
    pub agent_unit: String,
}

impl Config {
    fn from_env() -> anyhow::Result<Self> {
        let var =
            |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.into());
        Ok(Self {
            nats_url: var("ORBIT_NATS_URL", "nats://127.0.0.1:4222"),
            node: std::env::var("ORBIT_NODE").context("ORBIT_NODE is required")?,
            subject_prefix: var("ORBIT_SUBJECT_PREFIX", DEFAULT_SUBJECT_PREFIX),
            agent_unit: var("ORBIT_AGENT_UNIT", DEFAULT_AGENT_UNIT),
        })
    }

    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            is_subject_token(&self.node),
            "ORBIT_NODE must be a single NATS subject token"
        );
        anyhow::ensure!(
            is_subject_token(&self.subject_prefix),
            "ORBIT_SUBJECT_PREFIX must be a single NATS subject token"
        );
        anyhow::ensure!(
            !self.agent_unit.is_empty(),
            "ORBIT_AGENT_UNIT must not be empty"
        );
        Ok(())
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
    config.validate()?;
    let started_at: DateTime<Utc> = Utc::now();
    let client = async_nats::connect(&config.nats_url)
        .await
        .with_context(|| format!("connect to NATS at {}", config.nats_url))?;
    tracing::info!(
        node = %config.node,
        nats = %config.nats_url,
        subjects = %config.subject_prefix,
        unit = %config.agent_unit,
        "orbit-agent started"
    );

    let observer = tokio::spawn(observer::run(
        client.clone(),
        subject::heartbeat(&config.subject_prefix, &config.node),
        config.node.clone(),
        started_at,
    ));
    let executor = tokio::spawn(executor::run(
        client,
        subject::action(&config.subject_prefix, &config.node),
        executor::Context {
            started_at,
            agent_unit: config.agent_unit,
        },
    ));

    tokio::select! {
        res = observer => res??,
        res = executor => res??,
        _ = tokio::signal::ctrl_c() => tracing::info!("shutting down"),
    }
    Ok(())
}
