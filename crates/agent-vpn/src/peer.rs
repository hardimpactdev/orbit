//! A node's own WireGuard tunnel to the hub, restored by node converge. Port of the old agent's
//! `apps/agent/src/commands/wireguard_peer.rs` (`prepare_key`, `validate`, `render`, `activate`).
//!
//! The node keeps its private key. A node whose key file is missing gets a new key pair here and reports only the
//! public key (this replaces Orbit's `node:agent:rekey`); the Gateway then sends the hub the new key. The tunnel is the
//! kernel's WireGuard interface, changed in place over netlink, so neither a converge nor an agent restart drops it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use orbit_proto::lan_route::{
    LanDecision, LanPhase, LanRouteRecord, LanSession, ProbeOutcome, SettleOutcome, decide_lan_peer,
};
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

/// Current time since the Unix epoch, matching WireGuard's `WGPEER_A_LAST_HANDSHAKE_TIME` basis.
pub(crate) fn unix_now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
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

/// Computed LAN-peer-only target state for one probe or settle pass.
struct LanPlan {
    /// Desired LAN peers (never contains the hub peer).
    peers: Vec<live::Peer>,
    /// Existing LAN peers whose kernel session must be removed before re-adding (changed endpoint,
    /// or promoted peer whose endpoint route disappeared or changed) so stale handshakes cannot
    /// cause a false re-promotion.
    reset_keys: Vec<Key>,
    /// Pinned routes for active probes and promoted peers.
    routes: BTreeMap<String, LanRouteRecord>,
}

fn read_lan_routes(host: &Host) -> BTreeMap<String, LanRouteRecord> {
    fs::read(host.lan_routes())
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_lan_routes(host: &Host, routes: &BTreeMap<String, LanRouteRecord>) -> Result<(), String> {
    let path = host.lan_routes();
    let saved = if routes.is_empty() {
        remove(&path)
    } else {
        serde_json::to_vec(routes)
            .map_err(std::io::Error::other)
            .and_then(|bytes| host.publish_private(&path, &bytes).map(|_| ()))
    };
    saved.map_err(|error| format!("wireguard.lan_routes_save_failed: {error}"))
}

fn lan_key_set(input: &Input) -> BTreeSet<Key> {
    input
        .lan_peers
        .iter()
        .filter_map(|lan| keys::decode_public(&lan.public_key))
        .collect()
}

/// Computes the LAN-peer-only plan for `phase` without ever including or mutating the hub peer.
fn plan_lan_peers(
    host: &Host,
    input: &Input,
    live: Option<&DeviceState>,
    now: Duration,
    phase: LanPhase,
    recorded_routes: &BTreeMap<String, LanRouteRecord>,
) -> LanPlan {
    let mut peers = Vec::new();
    let mut reset_keys = Vec::new();
    let mut routes = BTreeMap::new();
    for lan in &input.lan_peers {
        let Some(lan_key) = keys::decode_public(&lan.public_key) else {
            continue;
        };
        let mut lan_endpoint = match host.resolve(&lan.endpoint, 1) {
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
        // A hostname can resolve to several addresses. Match the endpoint the kernel
        // will retain, or the first resolved address when installing a new endpoint.
        let matching_endpoint = existing
            .and_then(|peer| peer.endpoint)
            .and_then(|ep| lan_endpoint.iter().position(|&addr| addr == ep));
        if let Some(index) = matching_endpoint {
            // A reset re-adds the first address. Keep it on the route being pinned.
            lan_endpoint.swap(0, index);
        }
        let current_route =
            lan_endpoint
                .first()
                .and_then(|sa| match host.kernel.endpoint_route(sa.ip()) {
                    Ok(route) => route,
                    Err(error) => {
                        tracing::warn!(
                            peer = %lan.name,
                            endpoint = %sa,
                            %error,
                            "could not look up OS route to WireGuard LAN endpoint"
                        );
                        None
                    }
                });
        let session = existing.map(|peer| {
            let last_handshake = peer.last_handshake.filter(|at| !at.is_zero());
            LanSession {
                endpoint_matches: matching_endpoint.is_some(),
                promoted: peer.allowed_ips == lan_allowed,
                handshake_age: last_handshake.map(|at| now.saturating_sub(at)),
                last_handshake,
            }
        });
        // Linux converge orders have no required source address.
        let decision = decide_lan_peer(
            phase,
            now,
            None,
            session,
            recorded_routes.get(&lan.public_key),
            current_route.as_ref(),
        );
        let probe_started_at = match decision {
            LanDecision::Remove => continue,
            LanDecision::Direct => None,
            LanDecision::Probe { reset, started_at } => {
                if reset {
                    reset_keys.push(lan_key);
                }
                Some(started_at)
            }
        };
        peers.push(live::Peer {
            public_key: lan_key,
            endpoint: lan_endpoint,
            keepalive: 25,
            allowed_ips: if probe_started_at.is_some() {
                Vec::new()
            } else {
                lan_allowed
            },
        });
        if let Some(route) = current_route {
            routes.insert(
                lan.public_key.clone(),
                LanRouteRecord {
                    route,
                    probe_started_at,
                },
            );
        }
    }
    LanPlan {
        peers,
        reset_keys,
        routes,
    }
}

/// Builds the full desired interface for `node.wireguard_converge`: the hub peer (unchanged) plus
/// the computed LAN peers and optional `listen_port`.
fn desired_with_lan_peers(
    host: &Host,
    input: &Input,
    lan_peers: Vec<live::Peer>,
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
    peers.extend(lan_peers);
    Ok(Desired {
        addresses: host::addresses(input.address),
        listen_port: input.listen_port,
        peers,
    })
}

/// The interface the peer input wants for a given LAN selection phase, with endpoints resolved.
///
/// The hub peer, its endpoint, keepalive and `AllowedIPs` are always preserved unchanged.
#[cfg(test)]
pub(crate) fn desired_for_phase(
    host: &Host,
    input: &Input,
    live: Option<&DeviceState>,
    now: Duration,
    phase: LanPhase,
) -> Result<Desired, String> {
    let recorded = read_lan_routes(host);
    let plan = plan_lan_peers(host, input, live, now, phase, &recorded);
    desired_with_lan_peers(host, input, plan.peers)
}

/// Retire the old sessions before changing their pins, then persist the new
/// pins before installing any probes. A failed save leaves those peers absent.
/// Keep other peers' records until their promotions or removals actually apply.
fn prepare_lan_probes(
    host: &Host,
    private_key: &Zeroizing<Key>,
    plan: &LanPlan,
    recorded: &mut BTreeMap<String, LanRouteRecord>,
) -> Result<(), String> {
    reset_lan_peers(host, private_key, &plan.reset_keys)?;
    let mut changed = false;
    for peer in plan.peers.iter().filter(|peer| peer.allowed_ips.is_empty()) {
        let key = keys::encode(&peer.public_key);
        let pin = plan.routes.get(&key);
        if recorded.get(&key) == pin {
            continue;
        }
        changed = true;
        if let Some(pin) = pin {
            recorded.insert(key, pin.clone());
        } else {
            // A probe without a route must not inherit an earlier route's pin.
            recorded.remove(&key);
        }
    }
    if changed {
        save_lan_routes(host, recorded)?;
    }
    Ok(())
}

/// Removes only the named LAN peers from the kernel device (never touching the hub peer or
/// `listen_port`) so a subsequent probe starts with a clean session and cleared handshake time.
fn reset_lan_peers(host: &Host, private_key: &Zeroizing<Key>, keys: &[Key]) -> Result<(), String> {
    if keys.is_empty() {
        return Ok(());
    }
    let removals: Vec<PeerConfig> = keys
        .iter()
        .map(|&public_key| PeerConfig {
            public_key,
            remove: true,
            ..PeerConfig::default()
        })
        .collect();
    host.kernel
        .configure(
            &host.interface,
            &DeviceConfig {
                private_key: private_key.clone(),
                listen_port: None,
                peers: removals,
            },
        )
        .map_err(|error| format!("could not reset LAN WireGuard peers before probe: {error}"))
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
    let existing = host
        .kernel
        .device(&host.interface)
        .map_err(|error| format!("wireguard.peer_start_failed: {error}"))?;
    let mut recorded_routes = read_lan_routes(host);
    let lan_plan = plan_lan_peers(
        host,
        input,
        existing.as_ref(),
        now,
        LanPhase::Probe,
        &recorded_routes,
    );
    prepare_lan_probes(host, &private_key, &lan_plan, &mut recorded_routes)?;
    let desired = desired_with_lan_peers(host, input, lan_plan.peers)?;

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
    if lan_plan.routes != recorded_routes {
        save_lan_routes(host, &lan_plan.routes)?;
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

/// Reads the persisted peer input only when it matches the running peer config and live device:
/// `<interface>.conf` must be a non-hub peer file with exactly one hub peer whose public key
/// equals `input.hub.public_key`, and that hub peer must be live on `live`.
///
/// This guarantees that after a staged hub switch (`handoff::apply_switch`), stale `peer_input`
/// pointing at the previous hub is ignored rather than re-applied.
pub(crate) fn read_saved(host: &Host, live: &DeviceState) -> Option<(WireGuardPeerState, Input)> {
    let conf = fs::read_to_string(host.config()).ok()?;
    let stored = config::parse(&conf).ok()?;
    if stored.is_hub() {
        return None;
    }
    let [hub_peer] = stored.peers.as_slice() else {
        return None;
    };
    let record = fs::read(host.peer_input()).ok()?;
    let (applied, input): (WireGuardPeerState, Input) = serde_json::from_slice(&record).ok()?;
    input.validate().ok()?;
    let hub_key = keys::decode_public(&input.hub.public_key)?;
    if hub_peer.public_key != hub_key || live.peer(&hub_key).is_none() {
        return None;
    }
    Some((applied, input))
}

/// Phase 1 of event-driven LAN peer selection: ensures any non-promoted, route-changed, or expired
/// Cluster LAN peer is present with empty `AllowedIPs` and `PersistentKeepalive = 25` so WireGuard
/// initiates a handshake without carrying traffic yet. Already-promoted peers whose endpoint,
/// freshness, and OS endpoint route are unchanged stay on their `/32` route untouched.
///
/// Touches only LAN peers (`input.lan_peers`) and never adds, modifies, or removes the hub peer.
pub(crate) fn probe_lan_peers_at(host: &Host, now: Duration) -> Result<ProbeOutcome, String> {
    Ok(match apply_lan_phase(host, now, LanPhase::Probe)? {
        None => ProbeOutcome::Idle,
        Some(SettleOutcome::Reprobing) => ProbeOutcome::NeedsSettle,
        Some(_) => ProbeOutcome::Settled,
    })
}

/// Settle only sessions that handshook on the pinned route. A mid-probe roam
/// starts a new session and requires one more settle deadline.
pub(crate) fn settle_lan_peers_at(host: &Host, now: Duration) -> Result<SettleOutcome, String> {
    Ok(apply_lan_phase(host, now, LanPhase::Settle)?.unwrap_or(SettleOutcome::Unchanged))
}

fn apply_lan_phase(
    host: &Host,
    now: Duration,
    phase: LanPhase,
) -> Result<Option<SettleOutcome>, String> {
    let code = match phase {
        LanPhase::Probe => "wireguard.lan_probe_failed",
        LanPhase::Confirm | LanPhase::Settle => "wireguard.lan_settle_failed",
    };
    let Some(link) = host
        .kernel
        .link(&host.interface)
        .map_err(|error| format!("{code}: {error}"))?
    else {
        return Ok(None);
    };
    if !link.up {
        return Ok(None);
    }
    let Some(live) = host
        .kernel
        .device(&host.interface)
        .map_err(|error| format!("{code}: {error}"))?
    else {
        return Ok(None);
    };
    let Some((_, input)) = read_saved(host, &live) else {
        return Ok(None);
    };
    if input.lan_peers.is_empty() {
        return Ok(None);
    }
    let private_key = host::private_key(host).map_err(String::from)?;
    let mut recorded_routes = read_lan_routes(host);
    let plan = plan_lan_peers(host, &input, Some(&live), now, phase, &recorded_routes);
    prepare_lan_probes(host, &private_key, &plan, &mut recorded_routes)?;
    let live_after = if plan.reset_keys.is_empty() {
        live
    } else {
        let Some(refreshed) = host
            .kernel
            .device(&host.interface)
            .map_err(|error| format!("{code}: {error}"))?
        else {
            return Ok(None);
        };
        refreshed
    };
    let managed = lan_key_set(&input);
    let changed = live::apply_peer_subset(
        host.kernel.as_ref(),
        &host.interface,
        &private_key,
        &live_after,
        &managed,
        &plan.peers,
    )
    .map_err(|error| format!("{code}: {error}"))?;
    if plan.routes != recorded_routes {
        save_lan_routes(host, &plan.routes)?;
    }
    Ok(Some(
        if plan.peers.iter().any(|peer| peer.allowed_ips.is_empty()) {
            SettleOutcome::Reprobing
        } else if changed {
            SettleOutcome::Changed
        } else {
            SettleOutcome::Unchanged
        },
    ))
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
