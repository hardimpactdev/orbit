//! A node's own WireGuard tunnel to the hub, restored by node converge. Port of the old agent's
//! `apps/agent/src/commands/wireguard_peer.rs` (`prepare_key`, `validate`, `render`, `activate`).
//!
//! The node keeps its private key. A node whose key file is missing gets a new key pair here and reports only the
//! public key (this replaces Orbit's `node:agent:rekey`); the Gateway then sends the hub the new key. The tunnel is the
//! kernel's WireGuard interface, changed in place over netlink, so neither a converge nor an agent restart drops it.

use std::collections::BTreeSet;
use std::fs;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use orbit_proto::state::WireGuardPeerState;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::config;
use super::host::{self, Host, is_key, remove};
use super::kernel::{DeviceConfig, DeviceState, IpNet, Key, PeerConfig};
use super::keys;
use super::live::{self, Desired};
use super::net::Cidr;
use super::peer_dns::{self, Policy};
use super::unit;

/// One-shot deadline after adding or re-probing Cluster LAN peers (with `PersistentKeepalive = 25`)
/// before checking for a WireGuard handshake to decide LAN promotion vs removal.
pub const LAN_PROBE_DEADLINE: Duration = Duration::from_secs(10);

/// WireGuard session lifetime (`REJECT_AFTER_TIME`): a peer keeping its tunnel alive renews its
/// handshake roughly every two minutes, so a handshake older than 180 s means no live session.
pub const HANDSHAKE_LIFETIME: Duration = Duration::from_secs(180);

/// Phase of Cluster LAN peer path selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LanPhase {
    /// Add LAN peers with empty `AllowedIPs` and `PersistentKeepalive = 25` so WireGuard initiates
    /// a handshake without carrying traffic yet; preserve already-promoted LAN peers whose endpoint
    /// still matches and whose handshake is fresh.
    Probe,
    /// Promote LAN peers with a fresh handshake to their `<wireguard_ip>/32` route, and remove any
    /// LAN peer without a fresh handshake so traffic keeps going through the hub.
    Settle,
}

/// Outcome of probing Cluster LAN peers on a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// No Cluster LAN peers are configured (or this interface is not an active peer tunnel).
    Idle,
    /// Every configured LAN peer is already promoted with a fresh handshake; no settle wait needed.
    Settled,
    /// At least one LAN peer is probing with empty `AllowedIPs` and must be settled after
    /// [`LAN_PROBE_DEADLINE`].
    NeedsSettle,
}

/// Current time since the Unix epoch, matching WireGuard's `WGPEER_A_LAST_HANDSHAKE_TIME` basis.
pub(crate) fn unix_now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

/// Whether `last_handshake` represents a live WireGuard session at `now`.
pub(crate) fn handshake_fresh(last_handshake: Option<Duration>, now: Duration) -> bool {
    last_handshake.is_some_and(|at| !at.is_zero() && now.saturating_sub(at) <= HANDSHAKE_LIFETIME)
}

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
/// policy from the marker. Cluster LAN peers are intentionally omitted so boot brings up the hub tunnel cleanly without
/// risking blackholed `/32` routes before the agent probes LAN reachability.
pub fn render(input: &Input) -> String {
    let listen_port = input
        .listen_port
        .map_or_else(String::new, |port| format!("ListenPort = {port}\n"));
    format!(
        "# Managed by Orbit.\n[Interface]\nAddress = {}\n{listen_port}\n[Peer]\nPublicKey = {}\nEndpoint = {}\nAllowedIPs = {}\nPersistentKeepalive = 25\n",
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

/// The interface the peer input wants for a given LAN selection phase, with endpoints resolved.
///
/// The hub peer, its endpoint, keepalive and `AllowedIPs` are always preserved unchanged.
pub(crate) fn desired_for_phase(
    host: &Host,
    input: &Input,
    live: Option<&DeviceState>,
    now: Duration,
    phase: LanPhase,
) -> Result<Desired, String> {
    let endpoint = host
        .resolve(&input.hub.endpoint, 1)
        .map_err(|error| format!("wireguard.peer_endpoint_unresolved: {error}"))?;
    let hub = keys::decode_public(&input.hub.public_key)
        .ok_or("wireguard.input_invalid: hub.public_key")?;
    let mut peers = vec![live::Peer {
        public_key: hub,
        endpoint,
        keepalive: 25,
        allowed_ips: vec![IpNet::from(network(input.hub.allowed_ips))],
    }];
    for lan in &input.lan_peers {
        let Some(lan_key) = keys::decode_public(&lan.public_key) else {
            continue;
        };
        let lan_endpoint = match host.resolve(&lan.endpoint, 1) {
            Ok(resolved) => resolved,
            Err(error) => {
                tracing::warn!(
                    peer = %lan.name,
                    endpoint = %lan.endpoint,
                    %error,
                    "skipping WireGuard LAN peer with unresolved endpoint"
                );
                continue;
            }
        };
        let lan_allowed = vec![IpNet::from(lan.allowed_ips)];
        let existing = live.and_then(|device| device.peer(&lan_key));
        match phase {
            LanPhase::Probe => {
                // Keep an already-promoted peer on its `/32` route when its endpoint still matches
                // and its handshake is fresh so triggers never disrupt healthy LAN traffic.
                let keep_promoted = existing.is_some_and(|peer| {
                    peer.allowed_ips == lan_allowed
                        && peer.endpoint.is_some_and(|ep| lan_endpoint.contains(&ep))
                        && handshake_fresh(peer.last_handshake, now)
                });
                peers.push(live::Peer {
                    public_key: lan_key,
                    endpoint: lan_endpoint,
                    keepalive: 25,
                    allowed_ips: if keep_promoted {
                        lan_allowed
                    } else {
                        Vec::new()
                    },
                });
            }
            LanPhase::Settle => {
                if existing.is_some_and(|peer| handshake_fresh(peer.last_handshake, now)) {
                    peers.push(live::Peer {
                        public_key: lan_key,
                        endpoint: lan_endpoint,
                        keepalive: 25,
                        allowed_ips: lan_allowed,
                    });
                }
            }
        }
    }
    Ok(Desired {
        addresses: host::addresses(input.address),
        listen_port: input.listen_port,
        peers,
    })
}

/// Removes live LAN peers whose configured LAN endpoint changed, clearing any stale session and
/// handshake timestamp so the subsequent probe triggers a fresh handshake to the new endpoint.
fn remove_changed_endpoint_peers(
    host: &Host,
    private_key: &Zeroizing<Key>,
    input: &Input,
    live: Option<&DeviceState>,
) {
    let Some(device) = live else {
        return;
    };
    let mut removals = Vec::new();
    for lan in &input.lan_peers {
        let Some(lan_key) = keys::decode_public(&lan.public_key) else {
            continue;
        };
        let Some(existing) = device.peer(&lan_key) else {
            continue;
        };
        let Ok(resolved) = host.resolve(&lan.endpoint, 1) else {
            continue;
        };
        if existing.endpoint.is_some_and(|ep| !resolved.contains(&ep)) {
            removals.push(PeerConfig {
                public_key: lan_key,
                remove: true,
                ..PeerConfig::default()
            });
        }
    }
    if removals.is_empty() {
        return;
    }
    if let Err(error) = host.kernel.configure(
        &host.interface,
        &DeviceConfig {
            private_key: private_key.clone(),
            listen_port: input.listen_port,
            peers: removals,
        },
    ) {
        tracing::warn!(%error, "could not clear LAN WireGuard peer with changed endpoint before probe");
    }
}

/// `node.wireguard_converge`.
pub fn converge(host: &Host, input: &Input, input_digest: String) -> Result<Value, String> {
    converge_at(host, input, input_digest, unix_now())
}

/// `node.wireguard_converge` evaluated at a caller-supplied Unix timestamp (for deterministic tests).
pub(crate) fn converge_at(
    host: &Host,
    input: &Input,
    input_digest: String,
    now: Duration,
) -> Result<Value, String> {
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
    let existing = host.kernel.device(&host.interface).ok().flatten();
    remove_changed_endpoint_peers(host, &private_key, input, existing.as_ref());
    let live_after = if existing.is_some() && !input.lan_peers.is_empty() {
        host.kernel.device(&host.interface).ok().flatten()
    } else {
        existing
    };
    let desired = desired_for_phase(host, input, live_after.as_ref(), now, LanPhase::Probe)?;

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

/// Reads the persisted peer input when this host is configured as a peer (never as a hub).
pub(crate) fn read_saved(host: &Host) -> Option<(WireGuardPeerState, Input)> {
    let conf = fs::read_to_string(host.config()).ok()?;
    if config::parse(&conf).ok()?.is_hub() {
        return None;
    }
    let record = fs::read(host.peer_input()).ok()?;
    let (applied, input): (WireGuardPeerState, Input) = serde_json::from_slice(&record).ok()?;
    input.validate().ok()?;
    Some((applied, input))
}

/// Phase 1 of event-driven LAN peer selection: ensures any non-promoted (or expired) Cluster LAN
/// peer is present with empty `AllowedIPs` and `PersistentKeepalive = 25` so WireGuard initiates a
/// handshake without carrying traffic yet. Already-promoted peers with a fresh handshake stay on
/// their `/32` route untouched.
pub(crate) fn probe_lan_peers_at(host: &Host, now: Duration) -> Result<ProbeOutcome, String> {
    let Some((_, input)) = read_saved(host) else {
        return Ok(ProbeOutcome::Idle);
    };
    if input.lan_peers.is_empty() {
        return Ok(ProbeOutcome::Idle);
    }
    let Some(link) = host
        .kernel
        .link(&host.interface)
        .map_err(|error| format!("wireguard.lan_probe_failed: {error}"))?
    else {
        return Ok(ProbeOutcome::Idle);
    };
    if !link.up {
        return Ok(ProbeOutcome::Idle);
    }
    let private_key = host::private_key(host).map_err(String::from)?;
    let existing = host
        .kernel
        .device(&host.interface)
        .map_err(|error| format!("wireguard.lan_probe_failed: {error}"))?;
    if existing.is_none() {
        return Ok(ProbeOutcome::Idle);
    }
    remove_changed_endpoint_peers(host, &private_key, &input, existing.as_ref());
    let live_after = host
        .kernel
        .device(&host.interface)
        .map_err(|error| format!("wireguard.lan_probe_failed: {error}"))?;
    let desired = desired_for_phase(host, &input, live_after.as_ref(), now, LanPhase::Probe)?;
    live::apply(
        host.kernel.as_ref(),
        &host.interface,
        &private_key,
        &desired,
    )
    .map_err(|error| format!("wireguard.lan_probe_failed: {error}"))?;
    let probing = desired
        .peers
        .iter()
        .skip(1)
        .any(|peer| peer.allowed_ips.is_empty());
    Ok(if probing {
        ProbeOutcome::NeedsSettle
    } else {
        ProbeOutcome::Settled
    })
}

/// Phase 2 of event-driven LAN peer selection (run once after [`LAN_PROBE_DEADLINE`]): promotes
/// LAN peers with a fresh handshake to their `/32` `AllowedIPs`, and removes LAN peers without one
/// so traffic keeps going through the hub. Answers whether any peer changed.
pub(crate) fn settle_lan_peers_at(host: &Host, now: Duration) -> Result<bool, String> {
    let Some((_, input)) = read_saved(host) else {
        return Ok(false);
    };
    if input.lan_peers.is_empty() {
        return Ok(false);
    }
    let Some(link) = host
        .kernel
        .link(&host.interface)
        .map_err(|error| format!("wireguard.lan_settle_failed: {error}"))?
    else {
        return Ok(false);
    };
    if !link.up {
        return Ok(false);
    }
    let private_key = host::private_key(host).map_err(String::from)?;
    let live = host
        .kernel
        .device(&host.interface)
        .map_err(|error| format!("wireguard.lan_settle_failed: {error}"))?;
    if live.is_none() {
        return Ok(false);
    }
    let desired = desired_for_phase(host, &input, live.as_ref(), now, LanPhase::Settle)?;
    let applied = live::apply(
        host.kernel.as_ref(),
        &host.interface,
        &private_key,
        &desired,
    )
    .map_err(|error| format!("wireguard.lan_settle_failed: {error}"))?;
    Ok(!applied.added.is_empty() || !applied.changed.is_empty() || !applied.removed.is_empty())
}

/// Checks that every peer on `device` is either `hub` (whose allowed IPs are verified separately)
/// or one of `lan_peers` in either probing (`[]`) or promoted (`[<wg_ip>/32]`) state.
fn peers_match_input(device: &DeviceState, hub: Key, lan_peers: &[LanPeer]) -> bool {
    device.peers.iter().all(|peer| {
        if peer.public_key == hub {
            return true;
        }
        lan_peers.iter().any(|lan| {
            keys::decode_public(&lan.public_key) == Some(peer.public_key)
                && (peer.allowed_ips.is_empty()
                    || peer.allowed_ips == [IpNet::from(lan.allowed_ips)])
        })
    })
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
        || input
            .listen_port
            .is_some_and(|port| device.listen_port != port)
        || device.peer(&hub).map(|peer| &peer.allowed_ips) != Some(&allowed)
        || !peers_match_input(&device, hub, &input.lan_peers)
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
