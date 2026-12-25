//! What the node's Caddy configuration is built from, kept by the agent in one root-only file so it outlives an agent
//! restart: the Gateway's sites, each production Instance's live release, each sleeping Instance's swapped upstream,
//! and the websocket role's servers.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::Path;

pub use orbit_proto::metrics::{
    CADDY_METRICS_PORT as METRICS_PORT, CaddyMetricsListener as MetricsListener,
};

use serde::{Deserialize, Serialize};

use super::config::KeyPair;
use super::site::{Dial, Site};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// The Gateway's sites, by Route id.
    #[serde(default)]
    pub sites: BTreeMap<i64, Site>,
    /// Cluster proxies and source rules survive ordinary Route convergence and agent restarts.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub clusters: BTreeMap<i64, orbit_proto::cluster::Config>,
    /// The transient public cutover check on each staged ingress Route.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ingress_checks: BTreeMap<i64, uuid::Uuid>,
    /// The live release of each production Instance, by Instance id. A production site without one answers 503.
    #[serde(default)]
    pub releases: BTreeMap<u64, Dial>,
    /// The upstream each sleeping Instance's sites use instead of their own, by Instance id.
    #[serde(default)]
    pub sleeping: BTreeMap<u64, Dial>,
    /// Next Schedule fire for a sleeping live release, in UTC.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub wake_at: BTreeMap<u64, chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    pub websocket: Websocket,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics_listener: Option<MetricsListener>,
}

/// The websocket role's servers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Websocket {
    pub listener: Option<Listener>,
}

/// Reverb's listener for Instances: `hostname` on `port` at `binds`, to Reverb on `127.0.0.1:<upstream>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listener {
    pub hostname: String,
    pub binds: Vec<Ipv4Addr>,
    pub port: u16,
    pub upstream: u16,
}

/// The certificate authority of private sites: a root, and the intermediate that signs. It comes from the node's
/// settings ([`super::Base`]), not from this state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Authority {
    pub root: KeyPair,
    pub intermediate: Option<KeyPair>,
}

/// `stored` with every site's authorization under its current member name. An agent from before the rename stored the
/// Hub's address as `gateway`, and an agent update does not make the Hub send the sites again. Orders carry `hub` only.
fn renamed(mut stored: serde_json::Value) -> serde_json::Value {
    let sites = stored
        .get_mut("sites")
        .and_then(serde_json::Value::as_object_mut);
    for site in sites.into_iter().flat_map(|sites| sites.values_mut()) {
        if let Some(authorization) = site
            .get_mut("authorization")
            .and_then(serde_json::Value::as_object_mut)
            && let Some(address) = authorization.remove("gateway")
        {
            authorization.entry("hub").or_insert(address);
        }
    }
    stored
}

impl State {
    /// The state in `path`; an empty one when the file does not exist yet.
    pub fn read(path: &Path) -> Result<Self, String> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .and_then(|stored| serde_json::from_value(renamed(stored)))
                .map_err(|e| format!("caddy.state_invalid: {}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("read {}: {e}", path.display())),
        }
    }

    /// Replaces `path` whole, readable by root only.
    pub fn write(&self, path: &Path) -> Result<(), String> {
        let mut text = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        text.push(b'\n');
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        orbit_host::file_publish(
            path,
            &text,
            orbit_host::FileMode {
                owner: None,
                mode: 0o600,
            },
        )
        .map_err(|e| format!("write {}: {e}", path.display()))
    }

    /// The ids of the sites whose upstream follows Instance `instance_id`.
    pub fn sites_of(&self, instance_id: u64) -> Vec<i64> {
        self.sites
            .values()
            .filter(|s| s.instance() == Some(instance_id))
            .map(|s| s.id)
            .collect()
    }

    /// The IPv4 upstreams of routed, awake web Instances, keyed by Instance id.
    pub fn metrics_instances(&self) -> BTreeMap<u64, Ipv4Addr> {
        self.sites
            .values()
            .filter_map(|site| {
                let id = site.instance()?;
                if self.sleeping.contains_key(&id) {
                    return None;
                }
                let address = self.idle_address(site)?;
                let ip = if site.release.is_some() {
                    address.rsplit_once(':')?.0
                } else {
                    address
                };
                Some((id, ip.parse().ok()?))
            })
            .collect()
    }

    /// A routed site's current container address, before any sleep swap.
    pub fn idle_address<'a>(&'a self, site: &'a Site) -> Option<&'a str> {
        let id = site.instance()?;
        if site.release.is_some() {
            return self.releases.get(&id).map(|dial| dial.address.as_str());
        }
        // The development address comes from the site and is needed to pin its NIC.
        site.dev_address(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_state_round_trips_through_its_root_only_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent/caddy.json");
        assert_eq!(State::read(&path).unwrap(), State::default());
        let mut state = State::default();
        state.releases.insert(12, Dial::http("10.0.0.5:8080"));
        state.sleeping.insert(7, Dial::unix("/run/orbit/wake.sock"));
        state.metrics_listener = Some(MetricsListener {
            scraper: Ipv4Addr::new(10, 0, 0, 2),
            port: METRICS_PORT,
        });
        state.write(&path).unwrap();
        assert_eq!(State::read(&path).unwrap(), state);
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // A site stored before the rename loads, and is written back under the current name.
        let site = |member: &str| {
            serde_json::json!({"sites": {"3": {"id": 3, "domain": "grafana.orbit", "publication": "private",
                "upstream": "http://127.0.0.1:3000",
                "authorization": {member: "10.44.0.7:8080", "path": "/api/v1/example/authorize"}}}})
        };
        std::fs::write(&path, site("gateway").to_string()).unwrap();
        let loaded = State::read(&path).unwrap();
        assert_eq!(
            loaded.sites[&3].authorization.as_ref().unwrap().hub,
            "10.44.0.7:8080".parse().unwrap()
        );
        loaded.write(&path).unwrap();
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            written["sites"]["3"]["authorization"],
            site("hub")["sites"]["3"]["authorization"]
        );

        std::fs::write(&path, b"{not json").unwrap();
        assert!(
            State::read(&path)
                .unwrap_err()
                .starts_with("caddy.state_invalid")
        );
    }
}
