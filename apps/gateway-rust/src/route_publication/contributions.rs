//! Typed, Node-bound observations from Gateway extension site sources.
use std::{net::Ipv4Addr, process::Stdio, time::Duration};

use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt as _;

use super::{CaddyListener, CaddySite};
use crate::route_engine::invalid;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Contributions {
    node_id: i64,
    sites: Vec<Site>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Site {
    source: String,
    name: String,
    listener: Listener,
    hosts: Vec<String>,
    port: u16,
    body: String,
    bind_placeholder: Option<String>,
    unix_sockets: Vec<String>,
    client: Option<Ipv4Addr>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Listener {
    Public,
    Wildcard,
    Wireguard,
    Shared,
    Bridge,
}

pub(crate) const MAX_BYTES: usize = 1_048_576;

impl Contributions {
    pub fn from_provider(node: i64, data: &[u8]) -> laravel::Result<Self> {
        let unavailable = || invalid("caddy.contributions_unavailable");
        if data.len() > MAX_BYTES {
            return Err(unavailable());
        }
        let reply: Self = serde_json::from_slice(data).map_err(|_| unavailable())?;
        reply.check_node(node)?;
        Ok(reply)
    }

    pub(super) fn check_node(&self, node: i64) -> laravel::Result<()> {
        if node < 1
            || self.node_id != node
            || self.sites.iter().any(|site| {
                site.source.is_empty()
                    || site.source.contains(['\n', '\r', '\0'])
                    || site.name.is_empty()
                    || site.name.contains(['\n', '\r', '\0'])
                    || site.port == 0
                    || matches!(site.listener, Listener::Bridge) != site.client.is_some()
            })
        {
            return Err(invalid("caddy.contributions_unavailable"));
        }
        Ok(())
    }

    /// The provider reads the Node's extension facts from the committed Gateway store.
    pub async fn read(node: i64) -> laravel::Result<Self> {
        let reply = provider(
            "caddy-contributions",
            Some(node),
            "caddy.contributions_unavailable",
        )
        .await?;
        Self::from_provider(node, &reply)
    }

    /// Borrow the qualified descriptors for the duration of a render.
    pub fn with_sites<T>(&self, render: impl FnOnce(&[CaddySite<'_>]) -> T) -> T {
        let hosts: Vec<_> = self
            .sites
            .iter()
            .map(|site| site.hosts.iter().map(String::as_str).collect::<Vec<_>>())
            .collect();
        let sockets: Vec<_> = self
            .sites
            .iter()
            .map(|site| {
                site.unix_sockets
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
            })
            .collect();
        let sites: Vec<_> = self
            .sites
            .iter()
            .zip(hosts.iter().zip(&sockets))
            .filter_map(|(site, (hosts, sockets))| {
                let listener = match site.listener {
                    Listener::Public => CaddyListener::Public,
                    Listener::Wildcard => CaddyListener::Private,
                    Listener::Wireguard | Listener::Shared => CaddyListener::WireGuard,
                    Listener::Bridge => CaddyListener::Bridge {
                        client: site.client?,
                    },
                };
                Some(CaddySite {
                    source: &site.source,
                    name: &site.name,
                    hosts,
                    port: site.port,
                    body: &site.body,
                    bind_placeholder: site.bind_placeholder.as_deref(),
                    unix_sockets: sockets,
                    listener,
                })
            })
            .collect();
        render(&sites)
    }
}

pub(super) async fn provider(
    command: &str,
    node: Option<i64>,
    error: &'static str,
) -> laravel::Result<Vec<u8>> {
    let unavailable = || invalid(error);
    let path = std::env::var_os("ORBIT_RUST_CADDY_PROVIDER").ok_or_else(unavailable)?;
    let php = std::env::var_os("ORBIT_RUST_CADDY_PHP").ok_or_else(unavailable)?;
    let mut child = tokio::process::Command::new(php)
        .arg(path)
        .arg(command)
        .args(node.map(|node| node.to_string()))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| unavailable())?;
    let stdout = child.stdout.take().ok_or_else(unavailable)?;
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut reply = Vec::new();
        stdout
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut reply)
            .await?;
        if reply.len() > MAX_BYTES || !child.wait().await?.success() {
            return Err(std::io::Error::other(
                "Extension contribution provider unavailable",
            ));
        }
        Ok(reply)
    })
    .await
    .map_err(|_| unavailable())?
    .map_err(|_| unavailable())
}
