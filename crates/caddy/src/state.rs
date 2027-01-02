//! What the node's Caddy configuration is built from, kept by the agent in one root-only file so it outlives an agent
//! restart: the Hub's sites, each production Instance's live release, each sleeping Instance's swapped upstream,
//! and the websocket role's servers.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::path::Path;

pub use orbit_proto::metrics::{
    CADDY_METRICS_PORT as METRICS_PORT, CaddyMetricsListener as MetricsListener,
};

use serde::{Deserialize, Serialize};

use super::build::{EDGE_CACHE_ORIGIN, LOOPBACK_HTTP, SITES};
use super::config::KeyPair;
use super::site::{Dial, Publication, Site};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// The Hub's sites, by Route id.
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

/// A place where Caddy counts requests to a Route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Visited<'a> {
    pub route: i64,
    /// The servers whose counts add up.
    pub servers: &'static [&'static str],
    pub host: &'a str,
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

impl State {
    /// The state in `path`; an empty one when the file does not exist yet.
    pub fn read(path: &Path) -> Result<Self, String> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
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

    /// The names for which Caddy presents a certificate that the Hub sent.
    pub(crate) fn presented(&self) -> BTreeSet<&str> {
        let sites = self.sites.values();
        let sites = sites.filter_map(|site| site.certificate.as_ref().map(|_| &*site.domain));
        let proxies = self.clusters.values().flat_map(|one| &one.proxies);
        let proxies = proxies.filter_map(|one| one.certificate.as_ref().map(|_| &*one.domain));
        sites.chain(proxies).collect()
    }

    /// The ids of the sites whose upstream follows Instance `instance_id`.
    pub fn sites_of(&self, instance_id: u64) -> Vec<i64> {
        self.sites
            .values()
            .filter(|s| s.instance() == Some(instance_id))
            .map(|s| s.id)
            .collect()
    }

    /// Where Caddy counts what visitors ask of each Route here first. A Route can be in it more than once, and two Routes can have the
    /// same place.
    ///
    /// - A site of this node, unless a Cluster's Router brings its visitors: the node admits only that to a private site then.
    /// - What this node proxies as a Router, for the Route that the Hub names with it.
    /// - A site here that forwards to one of those names. Caddy dials the member itself then, so no other count has the request. It
    ///   counts for both, as it does when it goes over another machine.
    pub fn visited(&self) -> Vec<Visited<'_>> {
        const OWN: &[&str] = &[SITES, LOOPBACK_HTTP];
        let routed = |site: &Site| {
            let rules = self.clusters.values();
            let mut rules = rules.filter(|rule| !rule.member_sources.is_empty());
            site.publication == Publication::Private
                && rules.any(|rule| {
                    rule.direct_clients
                        .iter()
                        .all(|one| one.domain != site.domain)
                })
        };
        let sites = self.sites.values().filter(|site| !routed(site));
        let mut visited: Vec<_> = sites
            .map(|site| Visited {
                route: site.id,
                servers: OWN,
                host: &site.domain,
            })
            .collect();
        let local = |domain: &str| self.sites.values().any(|site| site.domain == domain);
        let proxies = self.clusters.values().flat_map(|cluster| &cluster.proxies);
        for proxy in proxies.filter(|proxy| !local(&proxy.domain)) {
            let Some(route) = proxy.route else { continue };
            let host = &proxy.domain;
            visited.push(Visited {
                route,
                servers: &[SITES],
                host,
            });
            let fronts = self.sites.values().filter(|site| {
                let to = site
                    .upstream
                    .as_deref()
                    .and_then(|url| Dial::from_url(url).ok());
                site.restricted_proxy.is_none()
                    && to.is_some_and(|to| to.production_host() == Some(host))
            });
            visited.extend(fronts.map(|site| Visited {
                route,
                // The edge cache answers some requests itself.
                servers: if site.edge_cache.is_some() {
                    &[EDGE_CACHE_ORIGIN]
                } else {
                    OWN
                },
                host: &site.domain,
            }));
        }
        visited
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
    use serde_json::json;

    use super::*;
    use crate::{Base, Caddy};

    /// The saved state of one private site behind `authorization`.
    fn protected(authorization: serde_json::Value) -> serde_json::Value {
        json!({"sites": {"3": {"id": 3, "domain": "grafana.orbit", "publication": "private",
            "upstream": "http://127.0.0.1:3000", "authorization": authorization}}})
    }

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

        // A protected site is written back with the same Hub.
        let saved =
            protected(json!({"hub": "10.44.0.7:8080", "path": "/api/v1/example/authorize"}));
        std::fs::write(&path, saved.to_string()).unwrap();
        let loaded = State::read(&path).unwrap();
        assert_eq!(
            loaded.sites[&3].authorization.as_ref().unwrap().hub,
            "10.44.0.7:8080".parse().unwrap()
        );
        loaded.write(&path).unwrap();
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(written["sites"], saved["sites"]);

        std::fs::write(&path, b"{not json").unwrap();
        assert!(
            State::read(&path)
                .unwrap_err()
                .starts_with("caddy.state_invalid")
        );
    }

    /// An agent that starts on a state it cannot read changes neither Caddy nor the file, whatever it is asked to do.
    #[tokio::test]
    async fn a_saved_site_without_a_valid_hub_is_refused_before_any_write() {
        let dir = tempfile::tempdir().unwrap();
        let (socket, path) = (dir.path().join("admin.sock"), dir.path().join("caddy.json"));
        let admin = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        admin.set_nonblocking(true).unwrap();
        // A new agent: nothing of the state is in memory yet.
        let start = || {
            let base = Base {
                admin_socket: socket.display().to_string(),
                storage: dir.path().join("storage").display().to_string(),
                http_port: 80,
                https_port: 443,
                varnish_port: orbit_proto::role_settings::DEFAULT_VARNISH_PORT,
                varnish_origin_port: orbit_proto::role_settings::DEFAULT_VARNISH_ORIGIN_PORT,
                authority: None,
                root_sha256: None,
            };
            Caddy::new(&socket, base, &path)
        };
        let authorize = "/api/v1/example/authorize";
        for (authorization, reason) in [
            (json!({"path": authorize}), "missing field `hub`"),
            (json!({"hub": null, "path": authorize}), "invalid type"),
            (json!({"hub": 8080, "path": authorize}), "invalid type"),
            (
                json!({"hub": "10.44.0.7", "path": authorize}),
                "invalid socket address",
            ),
            (json!({"hub": "10.44.0.7:8080"}), "missing field `path`"),
        ] {
            let saved = protected(authorization).to_string();
            std::fs::write(&path, &saved).unwrap();
            let caddy = start();
            for refused in [
                caddy.bootstrap(false).await,
                caddy.reconcile(Vec::new(), &[]).await,
                caddy.change_sites(Vec::new(), &[3], None).await,
                caddy.switch_proxy(3, "http://127.0.0.1:3001".into()).await,
            ] {
                let error = refused.unwrap_err();
                assert!(error.starts_with("caddy.state_invalid"), "{error}");
                assert!(error.contains(reason), "{error}");
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
            let request = admin.accept().unwrap_err();
            assert_eq!(request.kind(), std::io::ErrorKind::WouldBlock);
        }
        let mut files: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        files.sort();
        assert_eq!(files, ["admin.sock", "caddy.json"]);

        // The current format does reach Caddy on that socket after a restart.
        let saved = protected(json!({"hub": "10.44.0.7:8080", "path": authorize}));
        std::fs::write(&path, saved.to_string()).unwrap();
        let caddy = start();
        let admin = tokio::net::UnixListener::from_std(admin).unwrap();
        tokio::select! {
            answer = caddy.bootstrap(false) => panic!("nothing answers the load: {answer:?}"),
            request = admin.accept() => { request.unwrap(); }
        }
    }
}
