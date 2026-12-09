//! The native, read-only capture and upload for a one-time VPN import.

use std::{
    path::PathBuf,
    process::{ExitCode, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use clap::Parser;
use reqwest::{Method, StatusCode};
use tokio::{process::Command, time::timeout};

use crate::vpn::import::{self, Body, Hub, OldNode};
use crate::{
    api::vpn::ImportReport,
    project_import::http::{self, Data, Http},
};

#[derive(Parser)]
#[command(
    bin_name = "orbit-gateway vpn:import",
    about = "Stage WireGuard peers and private DNS on the destination Gateway"
)]
struct Args {
    /// Base URL of the source Gateway.
    #[arg(long, required_unless_present = "snapshot", conflicts_with = "snapshot", requires_all = ["hub_ssh", "peer_ssh"])]
    source: Option<String>,
    /// File containing the source Gateway's bearer token.
    #[arg(long, requires = "source")]
    source_token_file: Option<PathBuf>,
    /// SSH destination (user@host or a configured alias) for the source hub.
    #[arg(long, conflicts_with = "snapshot")]
    hub_ssh: Option<String>,
    /// SSH destination for a source WireGuard peer.
    #[arg(long, conflicts_with = "snapshot")]
    peer_ssh: Option<String>,
    /// Read an existing JSON capture containing only public VPN facts.
    #[arg(long)]
    snapshot: Option<PathBuf>,
    /// Base URL of the destination Gateway. The caller needs Gateway access.
    #[arg(long, required_unless_present = "dry_run", conflicts_with = "dry_run")]
    destination: Option<String>,
    /// Validate the capture and print counts without writing to a Gateway.
    #[arg(long)]
    dry_run: bool,
}

pub(crate) fn run() -> ExitCode {
    let args = Args::parse_from(
        std::iter::once("orbit-gateway vpn:import".into()).chain(std::env::args_os().skip(2)),
    );
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("start the import runtime")
        .and_then(|runtime| runtime.block_on(run_import(args)));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("orbit-gateway vpn:import: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run_import(args: Args) -> Result<()> {
    let body = if let Some(path) = args.snapshot {
        let bytes = tokio::fs::read(path).await.context("read VPN snapshot")?;
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid VPN snapshot"))?
    } else {
        capture(
            &Http::new(
                args.source.as_deref().context("missing source")?,
                args.source_token_file.as_deref(),
            )?,
            args.hub_ssh
                .as_deref()
                .context("missing source hub SSH destination")?,
            args.peer_ssh
                .as_deref()
                .context("missing source peer SSH destination")?,
        )
        .await?
    };
    let plan = import::plan(&body).map_err(anyhow::Error::msg)?;
    if args.dry_run {
        println!(
            "{}",
            serde_json::json!({
                "hub_node": plan.hub_node,
                "source_peers": plan.peers.len(),
                "private_dns_records": plan.records.len(),
                "skipped": plan.skipped,
            })
        );
        return Ok(());
    }
    let destination = Http::new(
        args.destination.as_deref().context("missing destination")?,
        None,
    )?;
    let path = ["api", "v1", "vpn", "import"];
    let response = http::send(destination.request(Method::POST, &path).json(&body), &path).await?;
    let report: Data<ImportReport> = http::decode(response, StatusCode::OK, &path).await?;
    println!("{}", serde_json::to_string(&report.data)?);
    Ok(())
}

async fn capture(source: &Http, hub: &str, peer: &str) -> Result<Body> {
    const HUB_CONFIG: &str =
        "grep -E '^[[:space:]]*(Address|ListenPort)[[:space:]]*=' /etc/wireguard/orbit.conf";
    const PEER_CONFIG: &str =
        "grep -E '^[[:space:]]*Endpoint[[:space:]]*=' /etc/wireguard/orbit.conf";
    let (nodes, hub_config, peer_config, domains, catalog, live_peers) = tokio::try_join!(
        source.get::<Data<Vec<OldNode>>>(&["api", "nodes"]),
        read_ssh(hub, HUB_CONFIG, "hub address and port"),
        read_ssh(peer, PEER_CONFIG, "peer endpoint"),
        read_ssh(
            peer,
            "tail -n +3 /etc/wireguard/orbit.dns-link",
            "split DNS domains"
        ),
        read_ssh(
            hub,
            "cat /var/lib/orbit/private-dns/catalog.json",
            "private DNS catalog"
        ),
        read_ssh(hub, "wg show orbit peers", "hub peer inventory"),
    )?;
    let keys: std::collections::BTreeSet<_> = nodes
        .data
        .iter()
        .filter_map(|node| node.wireguard_public_key.as_deref())
        .collect();
    ensure!(
        live_peers.split_whitespace().all(|key| keys.contains(key)),
        "the source Gateway response omitted peers present on the hub; use a caller with fleet access"
    );
    Ok(Body {
        hub: Hub {
            address: field(&hub_config, "Address")?.into(),
            listen_port: field(&hub_config, "ListenPort")?
                .parse()
                .context("invalid source listen port")?,
            endpoint: field(&peer_config, "Endpoint")?.into(),
        },
        nodes: nodes.data,
        domains: domains
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect(),
        catalog: serde_json::from_str(&catalog)
            .map_err(|_| anyhow::anyhow!("invalid source private DNS catalog"))?,
    })
}

fn field<'a>(config: &'a str, key: &str) -> Result<&'a str> {
    config
        .lines()
        .filter_map(|line| line.split_once('='))
        .find_map(|(name, value)| (name.trim() == key).then(|| value.trim()))
        .with_context(|| format!("source configuration is missing {key}"))
}

async fn read_ssh(host: &str, command: &str, description: &str) -> Result<String> {
    ensure!(
        !host.starts_with('-')
            && !host.is_empty()
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-@:%[]".contains(&b)),
        "invalid source SSH destination"
    );
    let mut child = Command::new("ssh");
    child
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "--",
            host,
            command,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let output = timeout(Duration::from_secs(60), child.output())
        .await
        .with_context(|| format!("timed out reading source {description}"))?
        .with_context(|| format!("could not read source {description} over SSH"))?;
    ensure!(
        output.status.success(),
        "SSH failed reading source {description}"
    );
    String::from_utf8(output.stdout).with_context(|| format!("source {description} is not UTF-8"))
}

#[test]
fn config_fields_read_only_selected_values() {
    let config = "Address = 10.44.0.1/24\nListenPort=51820\n";
    assert_eq!(field(config, "Address").unwrap(), "10.44.0.1/24");
    assert_eq!(field(config, "ListenPort").unwrap(), "51820");
    assert!(field(config, "Endpoint").is_err());
}
