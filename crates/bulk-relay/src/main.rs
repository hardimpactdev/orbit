//! `orbit-bulk-relay`: runs [`orbit_bulk_relay::Relay`] as its own service, apart from the Hub.
//!
//! `ORBIT_BULK_RELAY_CONFIG` names the private file `orbit-hub bulk-relay-config` wrote, read once at the start;
//! `ORBIT_BULK_RELAY_LISTEN` is the address to listen on.

use anyhow::Context as _;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let path = std::env::var("ORBIT_BULK_RELAY_CONFIG")
        .context("ORBIT_BULK_RELAY_CONFIG must name the relay's config file")?;
    let body = std::fs::read(&path).with_context(|| format!("read {path}"))?;
    let config = serde_json::from_slice(&body).with_context(|| format!("decode {path}"))?;
    let (identity, hub_key) = orbit_bulk_relay::load(&config)?;
    let address = std::env::var("ORBIT_BULK_RELAY_LISTEN")
        .unwrap_or_else(|_| format!("0.0.0.0:{}", orbit_bulk::RELAY_PORT));
    let rules = orbit_bulk_relay::Rules {
        hub_keys: [hub_key].into(),
        ..Default::default()
    };
    let listener = TcpListener::bind(&address)
        .await
        .with_context(|| format!("listen on {address}"))?;
    tracing::info!(%address, "orbit-bulk-relay started");
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        () = orbit_bulk_relay::Relay::new(rules).listen(listener, identity) => {
            anyhow::bail!("the relay listener ended")
        }
        _ = terminate.recv() => Ok(()),
    }
}
