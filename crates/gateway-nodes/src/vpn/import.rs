//! Validate and stage a WireGuard and private DNS snapshot from Orbit.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;

use serde::{Deserialize, Deserializer, Serialize};

use super::address::HubAddress;
use super::zone::{Imported, normalize, valid_name};

/// `POST /vpn/import`.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Body {
    pub hub: Hub,
    /// The old Gateway's `GET /api/nodes` items (other fields are ignored).
    pub nodes: Vec<OldNode>,
    /// `/var/lib/orbit/private-dns/catalog.json` on the vpn node.
    pub catalog: Catalog,
    /// `/etc/wireguard/orbit.dns-link` lines 3 and on, from a peer.
    pub domains: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Hub {
    /// `Address` of the hub's `orbit.conf`, such as `10.44.0.1/24`.
    pub address: String,
    /// `ListenPort` of the hub's `orbit.conf`.
    pub listen_port: u16,
    /// `Endpoint` of a peer's `orbit.conf`.
    pub endpoint: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct OldNode {
    pub id: i64,
    pub name: String,
    pub status: String,
    #[serde(default)]
    pub wireguard_ip: Option<String>,
    #[serde(default)]
    pub wireguard_public_key: Option<String>,
    #[serde(default)]
    pub roles: Vec<String>,
}

/// PHP writes an empty map as `[]`.
fn map_or_empty<'de, D, V>(d: D) -> Result<BTreeMap<String, V>, D::Error>
where
    D: Deserializer<'de>,
    V: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum MapOrList<V> {
        Map(BTreeMap<String, V>),
        List(Vec<serde::de::IgnoredAny>),
    }
    match MapOrList::<V>::deserialize(d)? {
        MapOrList::Map(m) => Ok(m),
        MapOrList::List(l) if l.is_empty() => Ok(BTreeMap::new()),
        MapOrList::List(_) => Err(serde::de::Error::custom("expected a map")),
    }
}

#[derive(Debug, Default, Serialize)]
#[serde(transparent)]
pub struct Answers(pub BTreeMap<String, String>);

impl<'de> Deserialize<'de> for Answers {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        map_or_empty(d).map(Answers)
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Catalog {
    #[serde(default, deserialize_with = "map_or_empty")]
    pub requesters: BTreeMap<String, i64>,
    #[serde(default, deserialize_with = "map_or_empty")]
    pub records: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "map_or_empty")]
    pub suffixes: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "map_or_empty")]
    pub overrides: BTreeMap<String, Answers>,
}

/// A hub peer from the old Gateway.
#[derive(Debug, Clone, PartialEq)]
pub struct Peer {
    pub name: String,
    pub address: Ipv4Addr,
    pub public_key: String,
}

/// What the import writes.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub hub_node: String,
    pub hub_address: HubAddress,
    pub hub_public_key: Option<String>,
    pub listen_port: u16,
    pub endpoint: String,
    pub domains: Vec<String>,
    pub peers: Vec<Peer>,
    pub records: Vec<Imported>,
    /// What was left out and why, without values.
    pub skipped: Vec<String>,
}

/// `host:port`: a hostname, an IPv4 address or a bracketed IPv6 address, and a port of 1 to 65535 (Orbit's
/// `WireGuardEndpoint`).
pub fn valid_endpoint(endpoint: &str) -> bool {
    let Some((host, port)) = endpoint.rsplit_once(':') else {
        return false;
    };
    let port_ok = port.parse::<u16>().is_ok_and(|p| p > 0) && !port.starts_with('0');
    let host_ok = if let Some(v6) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        v6.parse::<std::net::Ipv6Addr>().is_ok()
    } else {
        !host.is_empty()
            && host.len() <= 253
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
    };
    port_ok && host_ok
}

/// Imported names can contain dots. Managed node names are NATS subject tokens.
fn valid_peer_name(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub fn plan(body: &Body) -> Result<Plan, String> {
    let invalid = |what: String| Err(format!("vpn.import_invalid: {what}"));
    let Ok(hub_address) = body.hub.address.parse::<HubAddress>() else {
        return invalid("hub.address must be the hub's IPv4 address with the VPN prefix".into());
    };
    if body.hub.listen_port == 0 {
        return invalid("hub.listen_port must be 1 to 65535".into());
    }
    if !valid_endpoint(&body.hub.endpoint) {
        return invalid("hub.endpoint must be host:port".into());
    }
    // The hub is the vpn node, or the old Gateway node when no node holds vpn (Orbit's private DNS rule).
    let live: Vec<&OldNode> = body
        .nodes
        .iter()
        .filter(|n| n.status != "removing")
        .collect();
    let holders = |role: &str| -> Vec<&OldNode> {
        live.iter()
            .copied()
            .filter(|n| n.roles.iter().any(|r| r == role))
            .collect()
    };
    let hub = match (holders("vpn").as_slice(), holders("gateway").as_slice()) {
        ([hub], _) | ([], [hub]) => *hub,
        _ => return invalid("exactly one old node must hold the vpn role".into()),
    };
    if !valid_peer_name(&hub.name) {
        return invalid("invalid hub name".into());
    }
    let mut ids = BTreeSet::new();
    let mut names = BTreeSet::new();
    if live
        .iter()
        .any(|n| !ids.insert(n.id) || !names.insert(&n.name))
    {
        return invalid("repeated node ID or name".into());
    }
    let mut skipped = Vec::new();
    let mut peers: Vec<Peer> = Vec::new();
    let mut seen_addresses = BTreeSet::from([hub_address.address]);
    let mut seen_keys = BTreeSet::new();
    for n in &live {
        if n.id == hub.id {
            continue;
        }
        let (Some(ip), Some(key)) = (n.wireguard_ip.as_deref(), n.wireguard_public_key.as_deref())
        else {
            skipped.push(format!("node {}: no WireGuard address or key", n.name));
            continue;
        };
        let Ok(address) = ip.parse::<Ipv4Addr>() else {
            return invalid(format!("node {}: WireGuard address", n.name));
        };
        if !hub_address.peer(address) && address != hub_address.address {
            return invalid(format!(
                "node {}: WireGuard address outside {}",
                n.name, hub_address.subnet
            ));
        }
        if !crate::api::canonical_wireguard_key(key) {
            return invalid(format!("node {}: WireGuard public key", n.name));
        }
        if !valid_peer_name(&n.name) {
            return invalid(format!("node name {:?}", n.name));
        }
        if !seen_addresses.insert(address) || !seen_keys.insert(key.to_owned()) {
            return invalid(format!(
                "node {}: WireGuard address or key repeated",
                n.name
            ));
        }
        peers.push(Peer {
            name: n.name.clone(),
            address,
            public_key: key.to_owned(),
        });
    }
    if hub
        .wireguard_public_key
        .as_ref()
        .is_some_and(|k| !crate::api::canonical_wireguard_key(k) || seen_keys.contains(k))
    {
        return invalid("hub public key is invalid or reused".into());
    }
    let hub_public_key = hub.wireguard_public_key.clone();
    if peers.len() > super::MAX_PEERS {
        return invalid("too many peers".into());
    }

    let names_by_id: BTreeMap<i64, &str> = live.iter().map(|n| (n.id, n.name.as_str())).collect();
    let mut records = Vec::new();
    let mut take =
        |kind: &str, name: &str, address: &str, requester: String, skipped: &mut Vec<String>| {
            let name = normalize(name);
            match (valid_name(&name), address.parse::<Ipv4Addr>()) {
                (true, Ok(address)) => records.push(Imported {
                    kind: kind.into(),
                    name,
                    address,
                    requester,
                }),
                _ => skipped.push(format!(
                    "{kind} {name}: not a DNS name with an IPv4 address"
                )),
            }
        };
    for (name, address) in &body.catalog.records {
        take("record", name, address, String::new(), &mut skipped);
    }
    for (name, address) in &body.catalog.suffixes {
        take("suffix", name, address, String::new(), &mut skipped);
    }
    let suffixes: BTreeSet<String> = body.catalog.suffixes.keys().map(|s| normalize(s)).collect();
    for (key, answers) in &body.catalog.overrides {
        let requester = key
            .strip_prefix("node:")
            .and_then(|id| id.parse::<i64>().ok())
            .and_then(|id| names_by_id.get(&id));
        let Some(requester) = requester else {
            skipped.push(format!("overrides of {key}: no such node"));
            continue;
        };
        for (name, address) in &answers.0 {
            // An override answers a name or one of the suffixes, as the old listener read it.
            let kind = if suffixes.contains(&normalize(name)) {
                "suffix"
            } else {
                "record"
            };
            take(kind, name, address, (*requester).to_owned(), &mut skipped);
        }
    }
    // The requesters map old node ids to addresses; the import takes the names from the nodes instead.
    for (address, id) in &body.catalog.requesters {
        if !names_by_id.contains_key(id) {
            skipped.push(format!("requester {address}: no such node"));
        }
    }

    let mut domains = BTreeSet::new();
    for d in &body.domains {
        let d = normalize(d.trim().trim_start_matches('~'));
        if d.is_empty() {
            continue;
        }
        if !valid_name(&d) {
            return invalid(format!("domain {d:?}"));
        }
        domains.insert(d);
    }
    super::peer_domains(domains.iter().map(String::as_str))?;
    if body.catalog.records.len() > super::MAX_DNS_RECORDS
        || body.catalog.suffixes.len() > super::MAX_DNS_RECORDS
    {
        return invalid("too many DNS entries".into());
    }
    Ok(Plan {
        hub_node: hub.name.clone(),
        hub_address,
        hub_public_key,
        listen_port: body.hub.listen_port,
        endpoint: body.hub.endpoint.clone(),
        domains: domains.into_iter().collect(),
        peers,
        records,
        skipped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../../gateway/tests/fixtures/vpn-import/body.json");

    fn body() -> Body {
        serde_json::from_str(FIXTURE).unwrap()
    }

    #[test]
    fn the_fixture_maps_onto_peers_records_and_overrides() {
        let p = plan(&body()).unwrap();
        assert_eq!(p.hub_node, "vpn");
        assert_eq!(p.hub_address.to_string(), "10.44.0.1/24");
        assert_eq!(p.listen_port, 51820);
        assert_eq!(p.endpoint, "vpn.example.net:51820");
        // Every node but the hub and the one being removed, prod nodes and operator devices included.
        let names: Vec<&str> = p.peers.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["gateway", "beast", "prod-1", "nicks-mac"]);
        assert_eq!(p.peers[2].address, "10.44.0.6".parse::<Ipv4Addr>().unwrap());
        assert!(p.hub_public_key.is_some());
        assert_eq!(p.domains, ["orbit", "test"]);
        let find = |kind: &str, name: &str, requester: &str| {
            p.records
                .iter()
                .find(|r| r.kind == kind && r.name == name && r.requester == requester)
                .map(|r| r.address.to_string())
        };
        assert_eq!(
            find("record", "gateway.orbit", "").as_deref(),
            Some("10.44.0.2")
        );
        assert_eq!(find("suffix", "test", "").as_deref(), Some("10.44.0.5"));
        // `node:5` is beast: its overrides follow its name.
        assert_eq!(
            find("suffix", "test", "beast").as_deref(),
            Some("192.168.6.20")
        );
        assert_eq!(
            find("record", "shop.example.com", "beast").as_deref(),
            Some("192.168.6.20")
        );
        // Left out, by reason only.
        assert!(
            p.skipped
                .iter()
                .any(|s| s.starts_with("overrides of node:99"))
        );
        assert!(p.skipped.iter().any(|s| s.starts_with("record _acme")));
        let text = format!("{p:?}");
        assert!(!text.contains("PrivateKey"));
    }

    #[test]
    fn php_writes_empty_maps_as_lists() {
        let mut v: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
        v["catalog"] = serde_json::json!({"requesters": [], "records": [], "suffixes": [], "overrides": {"node:5": []}});
        let b: Body = serde_json::from_value(v).unwrap();
        let p = plan(&b).unwrap();
        assert!(p.records.is_empty());
        v = serde_json::from_str(FIXTURE).unwrap();
        v["catalog"]["records"] = serde_json::json!(["x"]);
        assert!(serde_json::from_value::<Body>(v).is_err());
    }

    #[test]
    fn bad_input_is_refused_before_anything_is_written() {
        let refuse = |change: fn(&mut serde_json::Value)| {
            let mut v: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
            change(&mut v);
            let b: Body = serde_json::from_value(v).unwrap();
            plan(&b).unwrap_err()
        };
        assert!(
            refuse(|v| v["hub"]["address"] = "10.44.0.0/24".into())
                .starts_with("vpn.import_invalid")
        );
        assert!(refuse(|v| v["hub"]["endpoint"] = "vpn.example.net".into()).contains("endpoint"));
        assert!(refuse(|v| v["nodes"][1]["wireguard_ip"] = "10.45.0.3".into()).contains("outside"));
        assert!(
            refuse(|v| v["nodes"][2]["wireguard_ip"] = "10.44.0.2".into()).contains("repeated")
        );
        assert!(refuse(|v| v["nodes"][1]["wireguard_public_key"] = "short".into()).contains("key"));
        assert!(
            refuse(|v| v["nodes"][1]["roles"] = serde_json::json!(["vpn"])).contains("vpn role")
        );
        // Without a vpn node the old Gateway node was the hub.
        let mut v: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
        v["nodes"][0]["status"] = "removing".into();
        assert_eq!(
            plan(&serde_json::from_value(v).unwrap()).unwrap().hub_node,
            "gateway"
        );
    }

    #[test]
    fn endpoints_are_host_and_port() {
        for ok in [
            "vpn.example.net:51820",
            "192.0.2.10:51820",
            "[2001:db8::10]:51820",
        ] {
            assert!(valid_endpoint(ok), "{ok}");
        }
        for bad in [
            "vpn.example.net",
            "2001:db8::10:51820",
            "a b:1",
            "x:0",
            "x:65536",
            ":51820",
        ] {
            assert!(!valid_endpoint(bad), "{bad}");
        }
    }
}
