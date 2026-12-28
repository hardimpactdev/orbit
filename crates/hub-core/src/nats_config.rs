//! Renders the `nats-config` include and issues the NATS WebSocket server's Fleet Root CA leaf, for the Hub's own
//! broker and, as an [`orbit_proto::nats::BrokerConfig`] in a sealed order, for the node that holds the `nats` role.

use std::{
    io::Write,
    net::{IpAddr, SocketAddr},
    os::unix::fs::{MetadataExt as _, PermissionsExt as _, fchown},
    path::Path,
    time::Duration,
};

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use orbit_proto::nats;
use reqwest::Url;
use zeroize::Zeroizing;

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
    offline_tool: fn(&Path, bool) -> laravel::Application,
) -> anyhow::Result<String> {
    let db_path = std::env::var("ORBIT_DB").unwrap_or_else(|_| "orbit.db".into());
    let phase = db::nats_user::read_stored(Path::new(&db_path))?;
    let keys = Keys::from_seed(&crate::state::nats_seed()?)?.in_phase(phase);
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

    let host = url.host_str().context("missing NATS WebSocket host")?;
    let now = Utc::now();
    let stored_root = read_stored_root_certificate(Path::new(&db_path));
    if stored_root
        .as_deref()
        .is_some_and(|root_cert| existing_pem_valid(root_cert, path, host, now))
    {
        return Ok(nats::with_websocket(
            &keys.authorization(),
            &listen.to_string(),
            &pem,
        ));
    }

    let db_path = Path::new(&db_path);
    let app = if stored_root.is_some() {
        offline_tool(db_path, true)
    } else {
        tool(db_path.to_str().context("invalid ORBIT_DB")?, Some(network))
    };
    let root = root_of(&app, db_path)?;
    render_at(&keys, &root, &url, &listen.to_string(), &pem, now)
}

/// The Fleet Root CA in the database, made when there is none. A release renders the broker's config with the new Hub's
/// binary while the previous Hub still serves from this database, so only one that cannot hold a root yet is migrated.
fn root_of(app: &laravel::Application, db_path: &Path) -> anyhow::Result<pki::Authority> {
    let ready = holds_roots(db_path);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(app.scope(async move || {
            app::check_key()?;
            if !ready {
                app::migrate().await?;
            }
            pki::root()
                .await
                .map_err(|error| laravel::Error::msg(error.to_string()))
        }))
        .map_err(|error| anyhow::anyhow!("{error}"))
}

/// Whether the database can hold a Fleet Root CA. A command that only needs the root leaves the upgrade of such a database
/// to the Hub that serves from it: that one knows the Hub's settings, and a previous Hub may still need the database.
pub fn holds_roots(db_path: &Path) -> bool {
    rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .and_then(|conn| {
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'fleet_ca')",
            [],
            |row| row.get(0),
        )
    })
    .unwrap_or(false)
}

fn read_stored_root_certificate(db_path: &Path) -> Option<String> {
    let conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_secs(5));
    conn.query_row("SELECT certificate FROM fleet_ca WHERE id = 1", [], |row| {
        row.get(0)
    })
    .ok()
}

fn existing_pem_valid(root_certificate: &str, path: &Path, host: &str, now: DateTime<Utc>) -> bool {
    let Ok(existing) = std::fs::read_to_string(path).map(Zeroizing::new) else {
        return false;
    };
    pki::server_pem_valid(root_certificate, &existing, host, now)
}

#[cfg(any(test, feature = "test-fixtures"))]
fn render(
    keys: &Keys,
    root: &pki::Authority,
    url: &Url,
    listen: &str,
    pem: &str,
) -> anyhow::Result<String> {
    render_at(keys, root, url, listen, pem, Utc::now())
}

fn render_at(
    keys: &Keys,
    root: &pki::Authority,
    url: &Url,
    listen: &str,
    pem: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let host = url.host_str().context("missing NATS WebSocket host")?;
    let path = Path::new(pem);
    if !existing_pem_valid(&root.certificate, path, host, now) {
        let (certificate, key) = pki::issue_server(root, host.trim_matches(['[', ']']), now)?;

        // Both paths in nats.conf point at one PEM so the certificate and key are replaced together.
        let parent = path
            .parent()
            .context("missing NATS WebSocket PEM directory")?;
        let existing_meta = std::fs::metadata(path).ok();
        let mut file =
            tempfile::NamedTempFile::new_in(parent).context("create NATS WebSocket PEM")?;
        file.write_all(certificate.as_bytes())?;
        file.write_all(key.as_bytes())?;
        let mode = existing_meta
            .as_ref()
            .map_or(0o640, |meta| meta.mode() & 0o7777);
        if let Some(meta) = existing_meta {
            let current = file.as_file().metadata()?;
            if (current.uid(), current.gid()) != (meta.uid(), meta.gid()) {
                fchown(file.as_file(), Some(meta.uid()), Some(meta.gid()))
                    .context("preserve NATS WebSocket PEM owner")?;
            }
        }
        // A setgid directory can grant nats-server group access when it runs under another user.
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(mode))?;
        file.as_file().sync_all()?;
        file.persist(path).context("install NATS WebSocket PEM")?;
        std::fs::File::open(parent)?.sync_all()?;
    }

    Ok(nats::with_websocket(&keys.authorization(), listen, pem))
}

/// The broker configuration the Hub prepares for `node`, the node that holds the `nats` role: the public keys from
/// `ORBIT_NATS_SEED` that the stored rotation phase admits ([`db::nats_user`]), the client listener on the node's
/// WireGuard address, and, with a realtime URL, a WebSocket leaf the Fleet Root CA signs here. The seed and the CA key
/// stay on the Hub; the leaf's key travels only in the sealed order. `None` when the node has no WireGuard address yet,
/// so it has nowhere to listen.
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
    let phase = db::nats_user::get().await.map_err(|e| e.to_string())?;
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
        authorization: state.nats_keys.authorization_in(phase),
        websocket,
        server: nats::ServerBinary::pinned(),
    }))
}

#[cfg(any(test, feature = "test-fixtures"))]
pub mod testing {
    use super::*;
    pub fn root_of(app: &laravel::Application, db_path: &Path) -> anyhow::Result<pki::Authority> {
        super::root_of(app, db_path)
    }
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
