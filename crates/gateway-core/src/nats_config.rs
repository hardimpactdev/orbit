//! Renders the `nats-config` include and issues the NATS WebSocket server's Fleet Root CA leaf, for the Hub's own
//! broker and, as an [`orbit_proto::nats::BrokerConfig`] in a sealed order, for the node that holds the `nats` role.

use std::{
    io::Write,
    net::{IpAddr, SocketAddr},
    os::unix::fs::PermissionsExt,
    path::Path,
};

use anyhow::Context as _;
use orbit_proto::nats;
use reqwest::Url;

use crate::{AppState, access::WireGuardNetwork, app, db, nats_auth::Keys, pki};

#[cfg(test)]
#[path = "nats_config_tests.rs"]
pub(crate) mod tests;

pub fn realtime_url() -> anyhow::Result<Option<Url>> {
    match std::env::var("ORBIT_REALTIME_URL") {
        Ok(value) => parse_url(&value),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error).context("read ORBIT_REALTIME_URL"),
    }
}

fn parse_url(value: &str) -> anyhow::Result<Option<Url>> {
    if value.is_empty() {
        return Ok(None);
    }
    let invalid = "ORBIT_REALTIME_URL must be a wss:// URL with a host and no credentials, query, or fragment";
    let url = Url::parse(value).context(invalid)?;
    anyhow::ensure!(
        value.starts_with("wss://")
            && !value.contains(|c: char| c.is_whitespace() || c.is_control())
            && url.host().is_some()
            && url.port() != Some(0)
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "{invalid}"
    );
    Ok(Some(url))
}

pub fn from_env(
    tool: fn(&str, Option<WireGuardNetwork>) -> laravel::Application,
) -> anyhow::Result<String> {
    let keys = Keys::from_seed(&crate::state::nats_seed()?)?;
    let Some(url) = realtime_url()? else {
        return Ok(keys.server_config());
    };
    let network = WireGuardNetwork::from_env()?;
    let address = std::env::var("ORBIT_SERVING_ADDRESS")
        .ok()
        .and_then(|value| network.address(&value))
        .context("WSS requires ORBIT_SERVING_ADDRESS inside ORBIT_WIREGUARD_CIDR")?;
    let port = url.port_or_known_default().expect("validated wss URL");
    let listen = SocketAddr::new(address, port);
    let pem = std::env::var("ORBIT_NATS_WS_PEM").context("WSS requires ORBIT_NATS_WS_PEM")?;
    let path = Path::new(&pem);
    anyhow::ensure!(
        path.is_absolute(),
        "ORBIT_NATS_WS_PEM must be an absolute path"
    );

    let db_path = std::env::var("ORBIT_DB").unwrap_or_else(|_| "orbit.db".into());
    let app = tool(&db_path, Some(network));
    let root = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(app.scope(async || {
            app::check_key()?;
            app::migrate().await?;
            pki::root()
                .await
                .map_err(|error| laravel::Error::msg(error.to_string()))
        }))
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    render(&keys, &root, &url, &listen.to_string(), &pem)
}

fn render(
    keys: &Keys,
    root: &pki::Authority,
    url: &Url,
    listen: &str,
    pem: &str,
) -> anyhow::Result<String> {
    let host = url.host_str().context("missing NATS WebSocket host")?;
    let (certificate, key) =
        pki::issue_server(root, host.trim_matches(['[', ']']), chrono::Utc::now())?;

    // Both paths in nats.conf point at one PEM so the certificate and key are replaced together.
    let path = Path::new(pem);
    let parent = path
        .parent()
        .context("missing NATS WebSocket PEM directory")?;
    let mut file = tempfile::NamedTempFile::new_in(parent).context("create NATS WebSocket PEM")?;
    file.write_all(certificate.as_bytes())?;
    file.write_all(key.as_bytes())?;
    // A setgid directory can grant nats-server group access when it runs under another user.
    file.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o640))?;
    file.as_file().sync_all()?;
    file.persist(path).context("install NATS WebSocket PEM")?;

    Ok(nats::with_websocket(&keys.authorization(), listen, pem))
}

/// The broker configuration the Hub prepares for `node`, the node that holds the `nats` role: the public keys from
/// `ORBIT_NATS_SEED`, the client listener on the node's WireGuard address, and, with a realtime URL, a WebSocket leaf
/// the Fleet Root CA signs here. The seed and the CA key stay on the Hub; the leaf's key travels only in the sealed
/// order. `None` when the node has no WireGuard address yet, so it has nowhere to listen.
pub async fn broker_config(
    state: &AppState,
    node: &db::Node,
) -> Result<Option<nats::BrokerConfig>, String> {
    let Some(address) = node
        .wireguard_ip
        .as_deref()
        .and_then(|ip| ip.parse::<IpAddr>().ok())
    else {
        tracing::warn!(node = %node.name, "the nats role's broker config waits for a WireGuard address");
        return Ok(None);
    };
    let transport = state.firewall_ports.transport();
    let websocket = match state.realtime_url.as_deref() {
        None => None,
        Some(url) => {
            let url = parse_url(url)
                .map_err(|e| e.to_string())?
                .ok_or("ORBIT_REALTIME_URL is empty")?;
            let host = url.host_str().ok_or("missing NATS WebSocket host")?;
            let port = url.port_or_known_default().expect("validated wss URL");
            let root = pki::root().await.map_err(|e| e.to_string())?;
            let (certificate, key) =
                pki::issue_server(&root, host.trim_matches(['[', ']']), chrono::Utc::now())
                    .map_err(|e| format!("issue the NATS WebSocket leaf: {e}"))?;
            Some(nats::Websocket {
                listen: SocketAddr::new(address, port),
                certificate,
                key: key.into(),
            })
        }
    };
    Ok(Some(nats::BrokerConfig {
        listen: SocketAddr::new(address, transport.nats.get()),
        store_dir: nats::STORE_DIR.to_owned(),
        authorization: state.nats_keys.authorization(),
        websocket,
        server: nats::ServerBinary::pinned(),
    }))
}

#[cfg(any(test, feature = "test-fixtures"))]
pub mod testing {
    use super::*;
    pub fn render(
        keys: &Keys,
        root: &pki::Authority,
        url: &Url,
        listen: &str,
        pem: &str,
    ) -> anyhow::Result<String> {
        super::render(keys, root, url, listen, pem)
    }
}
