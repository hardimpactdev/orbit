//! A node's own WireGuard tunnel to the hub, restored by node converge. Port of the old agent's
//! `apps/agent/src/commands/wireguard_peer.rs` (`prepare_key`, `validate`, `render`, `activate`) with the restore of
//! `wireguard.rs` (`activate`).
//!
//! The node keeps its private key. A node whose key file is missing gets a new key pair here and reports only the
//! public key (this replaces Orbit's `node:agent:rekey`); the Gateway then sends the hub the new key.

use std::fs;

use orbit_proto::state::WireGuardPeerState;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::host::{self, Host, is_key, remove};
use super::net::Cidr;
use super::peer_dns::{self, Policy};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Hub {
    pub public_key: String,
    /// `host:port` the node reaches the hub at.
    pub endpoint: String,
    /// The VPN subnet routed through the tunnel, such as `10.6.0.0/24`.
    pub allowed_ips: Cidr,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Input {
    /// The node's WireGuard address with the subnet's prefix, such as `10.6.0.5/24`.
    pub address: Cidr,
    pub hub: Hub,
    /// The split DNS policy, or `null` for a node that keeps its own resolver.
    pub dns: Option<Policy>,
}

impl Input {
    pub fn validate(&self) -> Result<(), String> {
        let invalid = |what: &str| Err(format!("wireguard.input_invalid: {what}"));
        if !is_key(&self.hub.public_key) {
            return invalid("hub.public_key");
        }
        if !valid_endpoint(&self.hub.endpoint) {
            return invalid("hub.endpoint");
        }
        if !self.hub.allowed_ips.contains(self.address.ip) {
            return invalid("address is outside hub.allowed_ips");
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

/// The persisted peer file. It holds no key: `PostUp` loads it from the key file.
pub fn render(host: &Host, input: &Input) -> String {
    let mut out = format!(
        "# Managed by Orbit.\n[Interface]\nAddress = {}\n{}\n",
        input.address,
        host::key_hook(host)
    );
    if let Some(dns) = &input.dns {
        out.push_str(&peer_dns::post_up(dns));
        out.push('\n');
    }
    out.push_str(&format!(
        "\n[Peer]\nPublicKey = {}\nEndpoint = {}\nAllowedIPs = {}\nPersistentKeepalive = 25\n",
        input.hub.public_key,
        input.hub.endpoint,
        network(input.hub.allowed_ips)
    ));
    out
}

/// The network address of a prefix: `10.6.0.0/24` for `10.6.0.5/24`.
fn network(cidr: Cidr) -> Cidr {
    let mask = u32::MAX << (32 - u32::from(cidr.prefix));
    Cidr {
        ip: (u32::from(cidr.ip) & mask).into(),
        prefix: cidr.prefix,
    }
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
    let (public_key, key_created) = host::ensure_key(host).map_err(String::from)?;
    if public_key == input.hub.public_key {
        return Err("wireguard.input_invalid: hub.public_key is this node's own key".into());
    }
    if let Some(dns) = &input.dns
        && !peer_dns::has_uplink(host, &dns.server.to_string())
    {
        // Without a resolver off the tunnel, every public name would fail while the hub is down.
        return Err("wireguard.peer_dns_uplink_missing".into());
    }

    peer_dns::ensure_apparmor(host)
        .map_err(|error| format!("wireguard.peer_apparmor_failed: {error}"))?;
    let config = host.config();
    let previous = fs::read(&config).ok();
    let rendered = render(host, input);
    let config_changed = host
        .publish_private(&config, rendered.as_bytes())
        .map_err(|_| "wireguard.peer_config_failed")?;
    if config_changed && !host.succeeds("wg-quick", &["strip", &config.to_string_lossy()]) {
        put_back(host, previous.as_deref());
        return Err("wireguard.peer_config_invalid".into());
    }

    let service = host.service();
    let was_active = host::active(host);
    let mut restarted = false;
    if config_changed || !was_active {
        let same_address = was_active && host.address().ok().flatten() == Some(input.address);
        let reloaded = same_address
            && host.succeeds("systemctl", &["enable", &service])
            && host.succeeds("systemctl", &["reload", &service])
            && host::active(host);
        let started = reloaded
            || (host.succeeds("systemctl", &["enable", &service])
                && host.succeeds(
                    "systemctl",
                    &[if was_active { "restart" } else { "start" }, &service],
                )
                && host::active(host));
        if !started {
            put_back(host, previous.as_deref());
            if was_active {
                host.succeeds("systemctl", &["restart", &service]);
            } else {
                host.succeeds("systemctl", &["stop", &service]);
            }
            return Err("wireguard.peer_start_failed".into());
        }
        restarted = !reloaded;
    }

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
            let had = host.dns_link().exists();
            if had {
                host.succeeds("resolvectl", &["revert", &host.interface]);
                remove(&host.dns_link()).map_err(|_| "wireguard.peer_dns_apply_failed")?;
            }
            json!(null)
        }
    };

    // A new key reaches the running tunnel without a restart, as the hub loads its key.
    let live_key = |host: &Host| host.device().and_then(|d| d.public_key);
    if live_key(host).as_deref() != Some(public_key.as_str())
        && (!host.succeeds(
            "wg",
            &[
                "set",
                &host.interface,
                "private-key",
                &host.key().to_string_lossy(),
            ],
        ) || live_key(host).as_deref() != Some(public_key.as_str()))
    {
        return Err("wireguard.peer_key_mismatch".into());
    }
    let applied = WireGuardPeerState {
        input_digest,
        public_key,
    };
    // The hub still needs the public key if the local state record cannot be saved.
    let saved = serde_json::to_vec(&(&applied, input))
        .map_err(std::io::Error::other)
        .and_then(|record| host.publish_private(&host.peer_input(), &record));
    if let Err(error) = saved {
        tracing::warn!(%error, "could not save applied WireGuard peer input");
    }
    Ok(json!({
        "interface": host.interface,
        "public_key": applied.public_key,
        "key_created": key_created,
        "config_changed": config_changed,
        "restarted": restarted,
        "dns": dns,
    }))
}

/// Reports an applied input while the files, tunnel and resolver still agree with it.
pub(super) fn observe(host: &Host) -> Option<WireGuardPeerState> {
    let record = fs::read(host.peer_input()).ok()?;
    let (applied, input): (WireGuardPeerState, Input) = serde_json::from_slice(&record).ok()?;
    input.validate().ok()?;
    let config = fs::read(host.config()).ok()?;
    if config != render(host, &input).as_bytes()
        || !host.key().is_file()
        || !peer_dns::apparmor_matches(host)
        || host.address().ok().flatten() != Some(input.address)
    {
        return None;
    }
    let device = host.device()?;
    let allowed = network(input.hub.allowed_ips).to_string();
    if device.public_key.as_deref() != Some(&applied.public_key)
        || device.peers.len() != 1
        || device.peers.get(&input.hub.public_key) != Some(&allowed)
        || input
            .dns
            .as_ref()
            .is_some_and(|dns| !peer_dns::live_matches(host, dns))
    {
        return None;
    }
    Some(applied)
}

/// Puts the previous peer file back after a failed start.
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
