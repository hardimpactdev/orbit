//! `orbit-bus`: runs [`orbit_bus::Bus`]. `orbit-bus inspect <endpoint>` prints the state of the server that runs at that
//! endpoint, such as `quic://10.6.0.1:4470`, as JSON.
//! `orbit-bus --version` prints the build, which a node checks before it runs one.
//!
//! `ORBIT_BUS_CONFIG` names the private file with the [`orbit_bus::Config`]. `inspect` reads it too: it shows the server
//! its own certificate.

use std::io::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context as _;
use orbit_bus::{Bus, Config, Limits};
use orbit_bus_client::link::Tuning;
use orbit_bus_client::{Client, Credentials};
use tokio::signal::unix::{SignalKind, signal};

/// The build commit CI embeds (`ORBIT_BUS_BUILD_COMMIT`), else the package version.
const VERSION: &str = match option_env!("ORBIT_BUS_BUILD_COMMIT") {
    Some(commit) => commit,
    None => env!("CARGO_PKG_VERSION"),
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if arguments == ["--version"] {
        writeln!(std::io::stdout(), "orbit-bus {VERSION}")?;
        return Ok(());
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let path = std::env::var_os("ORBIT_BUS_CONFIG")
        .map(PathBuf::from)
        .context("ORBIT_BUS_CONFIG must name the server's config file")?;
    let config = orbit_bus::read_config(&path)?;
    match arguments.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => serve(config).await,
        ["inspect", endpoint] => inspect(config, endpoint).await,
        _ => anyhow::bail!("usage: orbit-bus [inspect <endpoint> | --version]"),
    }
}

async fn serve(config: Config) -> anyhow::Result<()> {
    let mut bus = Bus::start(&config, Limits::default())?;
    tracing::info!(address = %bus.address, "orbit-bus started");
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        () = bus.ended() => anyhow::bail!("the listener ended"),
        _ = terminate.recv() => {
            bus.stop().await;
            Ok(())
        }
    }
}

async fn inspect(config: Config, endpoint: &str) -> anyhow::Result<()> {
    let client = Client::start(orbit_bus_client::Config {
        endpoints: vec![endpoint.parse().map_err(anyhow::Error::msg)?],
        root: config.root,
        credentials: Credentials::Certificate {
            certificate: config.certificate,
            key: config.key,
        },
        tuning: Tuning::default(),
    })
    .map_err(anyhow::Error::msg)?;
    let asked = tokio::time::timeout(Duration::from_secs(10), client.inspect()).await;
    let last_error = client.status().borrow().last_error.clone();
    client.close().await;
    let report = asked.map_err(|_| match last_error {
        Some(error) => anyhow::anyhow!("{endpoint} did not answer: {error}"),
        None => anyhow::anyhow!("{endpoint} did not answer"),
    })??;
    let mut out = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, &report)?;
    writeln!(out)?;
    Ok(())
}
