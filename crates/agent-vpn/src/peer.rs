//! A node's own WireGuard tunnel to the hub, restored by node converge. Port of the old agent's
//! `apps/agent/src/commands/wireguard_peer.rs` (`prepare_key`, `validate`, `render`, `activate`).
//!
//! The node keeps its private key. A node whose key file is missing gets a new key pair here and reports only the
//! public key (this replaces Orbit's `node:agent:rekey`); the Gateway then sends the hub the new key. The tunnel is the
//! kernel's WireGuard interface, changed in place over netlink, so neither a converge nor an agent restart drops it.

use std::collections::BTreeSet;
use std::fs;

use orbit_proto::state::WireGuardPeerState;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::host::{self, Host, is_key, remove};
use super::kernel::IpNet;
use super::keys;
use super::live::{self, Desired};
use super::net::Cidr;
use super::peer_dns::{self, Policy};
use super::unit;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Hub {
    pub public_key: String,
    /// `host:port` the node reaches the hub at.
    pub endpoint: String,
    /// The VPN subnet routed through the tunnel, such as `10.6.0.0/24`.
    pub allowed_ips: Cidr,
}

/// Another Cluster member reachable directly over the LAN inside WireGuard.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct LanPeer {
    /// The peer Node's name.
    pub name: String,
    pub public_key: String,
    /// `<lan_ip>:<listen_port>` the node reaches this peer at on the LAN.
    pub endpoint: String,
    /// `<wireguard_ip>/32` routed directly to this peer when active.
    pub allowed_ips: Cidr,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Input {
    /// The node's WireGuard address with the subnet's prefix, such as `10.6.0.5/24`.
    pub address: Cidr,
    /// Fixed UDP listen port for Cluster members with a `lan_ip`, so LAN peers can address them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen_port: Option<u16>,
    pub hub: Hub,
    /// Same-Cluster peers where both nodes have a `lan_ip`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lan_peers: Vec<LanPeer>,
    /// The split DNS policy, or `null` for a node that keeps its own resolver.
    pub dns: Option<Policy>,
}

impl Input {
    pub fn validate(&self) -> Result<(), String> {
        let invalid = |what: &str| Err(format!("wireguard.input_invalid: {what}"));
        if self.listen_port == Some(0) {
            return invalid("listen_port");
        }
        if !is_key(&self.hub.public_key) || keys::decode_public(&self.hub.public_key).is_none() {
            return invalid("hub.public_key");
        }
        if !valid_endpoint(&self.hub.endpoint) {
            return invalid("hub.endpoint");
        }
        if !self.hub.allowed_ips.contains(self.address.ip) {
            return invalid("address is outside hub.allowed_ips");
        }
        let mut seen_keys = BTreeSet::new();
        for peer in &self.lan_peers {
            if !super::net::valid_name(&peer.name) {
                return invalid("lan_peers.name");
            }
            if !is_key(&peer.public_key)
                || keys::decode_public(&peer.public_key).is_none()
                || peer.public_key == self.hub.public_key
                || !seen_keys.insert(peer.public_key.as_str())
            {
                return invalid("lan_peers.public_key");
            }
            if !valid_endpoint(&peer.endpoint) {
                return invalid("lan_peers.endpoint");
            }
            if peer.allowed_ips.prefix != 32
                || !self.hub.allowed_ips.contains(peer.allowed_ips.ip)
                || peer.allowed_ips.ip == self.address.ip
            {
                return invalid("lan_peers.allowed_ips");
            }
        }
        if let Some(dns) = &self.dns {
            dns.validate()?;
        }
        Ok(())
    }
}

/// `host:port` with a hostname, IPv4 address or bracketed IPv6 address. Port of the old peer `validate`.
fn valid_endpoint(endpoint: &str) -> bool {
    let Some((host, port)) = endpoint.rsplit_once(':') else {
        return false;
    };
    port.parse::<u16>().is_ok_and(|p| p > 0)
        && !host.is_empty()
        && host.len() <= 255
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
}

/// The persisted peer file. It holds no key and no hook: the boot unit loads the key from the key file and the DNS
/// policy from the marker.
pub fn render(input: &Input) -> String {
    format!(
        "# Managed by Orbit.\n[Interface]\nAddress = {}\n\n[Peer]\nPublicKey = {}\nEndpoint = {}\nAllowedIPs = {}\nPersistentKeepalive = 25\n",
        input.address,
        input.hub.public_key,
        input.hub.endpoint,
        network(input.hub.allowed_ips)
    )
}

/// The network address of a prefix: `10.6.0.0/24` for `10.6.0.5/24`.
pub(super) fn network(cidr: Cidr) -> Cidr {
    let mask = u32::MAX << (32 - u32::from(cidr.prefix));
    Cidr {
        ip: (u32::from(cidr.ip) & mask).into(),
        prefix: cidr.prefix,
    }
}

/// The interface the peer input wants, with the hub's endpoint resolved.
fn desired(host: &Host, input: &Input) -> Result<Desired, String> {
    let endpoint = host
        .resolve(&input.hub.endpoint, 1)
        .map_err(|error| format!("wireguard.peer_endpoint_unresolved: {error}"))?;
    let hub = keys::decode_public(&input.hub.public_key)
        .ok_or("wireguard.input_invalid: hub.public_key")?;
    Ok(Desired {
        addresses: host::addresses(input.address),
        listen_port: None,
        peers: vec![live::Peer {
            public_key: hub,
            endpoint,
            keepalive: 25,
            allowed_ips: vec![IpNet::from(network(input.hub.allowed_ips))],
        }],
    })
}

/// `node.wireguard_converge`.
pub fn converge(host: &Host, input: &Input, input_digest: String) -> Result<Value, String> {
    input.validate()?;
    if let Some(owner) = host.address_owner(input.address.ip)? {
        return Err(format!(
            "wireguard.address_in_use: {} is already assigned to {owner}",
            input.address.ip,
        ));
    }
    let (private_key, public_key, key_created) = host::ensure_key(host).map_err(String::from)?;
    if public_key == input.hub.public_key {
        return Err("wireguard.input_invalid: hub.public_key is this node's own key".into());
    }
    if let Some(dns) = &input.dns
        && !peer_dns::has_uplink(host, &dns.server.to_string())
    {
        // Without a resolver off the tunnel, every public name would fail while the hub is down.
        return Err("wireguard.peer_dns_uplink_missing".into());
    }
    let desired = desired(host, input)?;

    let config = host.config();
    let previous = fs::read(&config).ok();
    let config_changed = host
        .publish_private(&config, render(input).as_bytes())
        .map_err(|_| "wireguard.peer_config_failed")?;
    let applied = match live::apply(
        host.kernel.as_ref(),
        &host.interface,
        &private_key,
        &desired,
    ) {
        Ok(applied) => applied,
        Err(error) => {
            put_back(host, previous.as_deref());
            if error.step == "key_mismatch" {
                return Err("wireguard.peer_key_mismatch".into());
            }
            return Err(format!("wireguard.peer_start_failed: {error}"));
        }
    };

    let dns = match &input.dns {
        Some(policy) => {
            let changed = !peer_dns::live_matches(host, policy);
            if changed && !peer_dns::apply(host, policy) {
                return Err("wireguard.peer_dns_apply_failed".into());
            }
            let marker = peer_dns::marker(&host.interface, policy);
            let marker_changed = host
                .publish_private(&host.dns_link(), marker.as_bytes())
                .map_err(|_| "wireguard.peer_dns_apply_failed")?;
            if let Some(check) = &policy.check {
                peer_dns::check(host, check)?;
            }
            json!({
                "server": policy.server,
                "domains": policy.sorted_domains(),
                "changed": changed || marker_changed,
                "checked": policy.check.is_some(),
            })
        }
        None => {
            if host.dns_link().exists() {
                if !peer_dns::revert(host) {
                    return Err("wireguard.peer_dns_apply_failed".into());
                }
                remove(&host.dns_link()).map_err(|_| "wireguard.peer_dns_apply_failed")?;
            }
            json!(null)
        }
    };

    let unit =
        unit::ensure(host).map_err(|error| format!("wireguard.peer_start_failed: {error}"))?;
    let apparmor_removed = unit::remove_legacy_apparmor(host).unwrap_or_else(|error| {
        tracing::warn!(%error, "could not remove Orbit's legacy wg-quick AppArmor rules");
        false
    });

    let applied_state = WireGuardPeerState {
        input_digest,
        public_key,
    };
    // The hub still needs the public key if the local state record cannot be saved.
    let saved = serde_json::to_vec(&(&applied_state, input))
        .map_err(std::io::Error::other)
        .and_then(|record| host.publish_private(&host.peer_input(), &record));
    if let Err(error) = saved {
        tracing::warn!(%error, "could not save applied WireGuard peer input");
    }
    Ok(json!({
        "interface": host.interface,
        "public_key": applied_state.public_key,
        "key_created": key_created,
        "config_changed": config_changed,
        "started": applied.created,
        "key_changed": applied.key_changed,
        "address_changed": applied.addresses_changed(),
        "peer_changed": !applied.added.is_empty() || !applied.changed.is_empty() || !applied.removed.is_empty(),
        "unit": {
            "name": host.service(),
            "file_changed": unit.file_changed,
            "enabled": unit.enabled,
            "legacy_disabled": unit.legacy_disabled,
        },
        "legacy_apparmor_removed": apparmor_removed,
        "dns": dns,
    }))
}

/// Reports an applied input while the files, unit, tunnel and resolver still agree with it.
pub(super) fn observe(host: &Host) -> Option<WireGuardPeerState> {
    let record = fs::read(host.peer_input()).ok()?;
    let (applied, input): (WireGuardPeerState, Input) = serde_json::from_slice(&record).ok()?;
    input.validate().ok()?;
    let config = fs::read(host.config()).ok()?;
    if config != render(&input).as_bytes()
        || !host.key().is_file()
        || host.address().ok().flatten() != Some(input.address)
        || !unit::matches(host)
    {
        return None;
    }
    let link = host.kernel.link(&host.interface).ok()??;
    if !link.up {
        return None;
    }
    let device = host.kernel.device(&host.interface).ok()??;
    let hub = keys::decode_public(&input.hub.public_key)?;
    let allowed = vec![IpNet::from(network(input.hub.allowed_ips))];
    if device.public_key.map(|key| keys::encode(&key)).as_deref() != Some(&applied.public_key)
        || device.peers.len() != 1
        || device.peer(&hub).map(|peer| &peer.allowed_ips) != Some(&allowed)
        || input
            .dns
            .as_ref()
            .is_some_and(|dns| !peer_dns::live_matches(host, dns))
    {
        return None;
    }
    Some(applied)
}

/// Puts the previous peer file back after a failed change.
fn put_back(host: &Host, previous: Option<&[u8]>) {
    match previous {
        Some(bytes) => {
            let _ = host.publish_private(&host.config(), bytes);
        }
        None => {
            let _ = remove(&host.config());
        }
    }
}

#[cfg(test)]
#[path = "peer_tests.rs"]
mod tests;
