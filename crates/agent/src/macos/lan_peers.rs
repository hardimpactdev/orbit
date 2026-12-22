//! Event-driven Cluster LAN WireGuard peer selection, presence reporting, and macOS network
//! shims.
//!
//! All decision logic (order validation, probe/settle planning, observation building, route-loss
//! demotion via [`orbit_proto::lan_route::decide_promoted_peer_route`], `PF_ROUTE` `RTM_GET` wire
//! encoding/decoding, `SCDynamicStore` key filtering, LAN IPv4 filtering, and the event-driven
//! controller loop) is platform-neutral so it is compiled and tested on both Linux and macOS.
//! Only the thin OS shims (`PF_ROUTE`, `getifaddrs`, `SCDynamicStore`) are `cfg(target_os = "macos")`.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use chrono::{DateTime, Utc};
use orbit_proto::ActionError;
use orbit_proto::lan_route::{
    EndpointRoute, LanPeer, PromotedRouteAction, WireGuardLanPeers, decide_promoted_peer_route,
};
use orbit_proto::state::{
    NodeState, WireGuardInterfaceState, WireGuardObservation, WireGuardPeerObservation,
    WireGuardPeerPath,
};
use tokio::sync::{Notify, mpsc};
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// One-shot deadline after adding or re-probing Cluster LAN peers (with `PersistentKeepalive = 25`)
/// before checking for a WireGuard handshake to decide LAN promotion vs removal.
pub const LAN_PROBE_DEADLINE: Duration = Duration::from_secs(10);

/// WireGuard session lifetime (`REJECT_AFTER_TIME`): a peer keeping its tunnel alive renews its
/// handshake roughly every two minutes, so a handshake older than 180 s means no live session.
pub const HANDSHAKE_LIFETIME: Duration = Duration::from_secs(180);

/// Persistent keepalive interval (seconds) set on Cluster LAN peers, matching Linux.
pub const LAN_PERSISTENT_KEEPALIVE: u16 = 25;

/// Phase of Cluster LAN peer path selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanPhase {
    /// Add LAN peers with empty `AllowedIPs` and `PersistentKeepalive = 25` so WireGuard initiates
    /// a handshake without carrying traffic yet; preserve already-promoted LAN peers whose endpoint
    /// still matches, whose handshake is fresh, and whose OS endpoint route has not changed.
    Probe,
    /// Promote LAN peers with a fresh handshake and active OS endpoint route to their `/32`
    /// `AllowedIPs` and utun route; remove any LAN peer without one so traffic keeps going through
    /// the hub.
    Settle,
}

/// Outcome of probing Cluster LAN peers on a macOS node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// No Cluster LAN peers are configured (or no managed tunnel is running).
    Idle,
    /// Every configured LAN peer is already promoted with a fresh handshake and unchanged route.
    Settled,
    /// At least one LAN peer is probing with empty `AllowedIPs` and must be settled after
    /// [`LAN_PROBE_DEADLINE`].
    NeedsSettle,
}

/// Outcome of settling Cluster LAN peers after the one-shot probe deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettleOutcome {
    /// Dynamic peer set and `/32` routes did not change.
    Unchanged,
    /// Dynamic peer set or `/32` routes changed (promoted or removed) and settle is complete.
    Changed,
    /// At least one probing peer's endpoint route changed during the probe window, so its session
    /// was reset and re-probed; the controller must arm one fresh one-shot settle deadline.
    Reprobing,
}

/// One validated Cluster LAN peer from `node.wireguard_lan_peers`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedLanPeer {
    pub name: String,
    pub required_source: Option<Ipv4Addr>,
    pub public_key_b64: String,
    pub public_key: [u8; 32],
    pub endpoint: SocketAddr,
    pub allowed_ip: Ipv4Addr,
}

/// Live state of one dynamic LAN peer currently held by the boringtun engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveLanPeer {
    pub public_key: [u8; 32],
    pub endpoint: Option<SocketAddr>,
    pub promoted_ip: Option<Ipv4Addr>,
    pub time_since_last_handshake: Option<Duration>,
    /// Monotonic time since engine start when this peer's current probe started.
    pub probe_started_at: Duration,
    /// Monotonic time since engine start when this peer last completed a handshake.
    pub last_handshake_monotonic: Option<Duration>,
}

impl LiveLanPeer {
    /// Whether this peer completed a handshake after its current probe started.
    #[must_use]
    pub fn handshook_after_probe(&self) -> bool {
        self.last_handshake_monotonic
            .is_some_and(|hs| hs >= self.probe_started_at)
    }
}

/// Desired state of one dynamic LAN peer in the boringtun engine after a probe or settle pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesiredDynamicPeer {
    pub public_key: [u8; 32],
    pub endpoint: SocketAddr,
    pub keepalive: u16,
    /// `None` while probing (no `AllowedIPs`); `Some(wg_ip)` when promoted to `<wg_ip>/32`.
    pub allowed_ip: Option<Ipv4Addr>,
}

/// Computed LAN-peer-only target state for one probe or settle pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacLanPlan {
    /// Desired dynamic LAN peers in the engine (never contains any static/hub peer).
    pub peers: Vec<DesiredDynamicPeer>,
    /// Existing dynamic LAN peers whose boringtun session must be reset before re-probing
    /// (changed endpoint, or promoted/probing peer whose route disappeared/changed or handshake expired).
    pub reset_keys: BTreeSet<[u8; 32]>,
    /// Promoted `/32` host routes to add on `utun` (not yet installed).
    pub add_routes: Vec<Ipv4Addr>,
    /// Previously installed `/32` host routes to remove from `utun`.
    pub remove_routes: Vec<Ipv4Addr>,
    /// Recorded endpoint routes to persist for promoted LAN peers (keyed by base64 public key).
    pub routes: BTreeMap<String, EndpointRoute>,
    /// Endpoint routes recorded at probe start for currently probing peers (keyed by base64 public key).
    pub probing_routes: BTreeMap<String, EndpointRoute>,
    /// Controller outcome (`NeedsSettle` whenever any peer in `peers` is probing).
    pub outcome: ProbeOutcome,
}

/// One live peer reported by the boringtun engine for `NodeState.wireguard`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LivePeerStats {
    pub public_key_b64: String,
    pub last_handshake_at: Option<DateTime<Utc>>,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub promoted_ip: Option<Ipv4Addr>,
}

/// One IPv4 interface address observed on the host (from `getifaddrs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedInterfaceAddr {
    pub name: String,
    pub addr: Ipv4Addr,
    pub up: bool,
    pub loopback: bool,
    pub point_to_point: bool,
}

/// Whether `time_since_last_handshake` represents a live WireGuard session.
#[must_use]
pub fn handshake_fresh(time_since_last_handshake: Option<Duration>) -> bool {
    time_since_last_handshake.is_some_and(|age| age <= HANDSHAKE_LIFETIME)
}

/// Decodes a standard 44-character base64 WireGuard public key into 32 raw bytes.
#[must_use]
pub fn decode_public_key(b64: &str) -> Option<[u8; 32]> {
    if b64.len() != 44 {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    <[u8; 32]>::try_from(bytes.as_slice()).ok()
}

/// Parses a `<ipv4>/32` host CIDR, rejecting non-`/32` prefixes and non-unicast addresses.
#[must_use]
pub fn parse_host_ipv4_cidr(raw: &str) -> Option<Ipv4Addr> {
    let (ip_str, prefix) = raw.split_once('/')?;
    if prefix != "32" {
        return None;
    }
    let ip: Ipv4Addr = ip_str.parse().ok()?;
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() || ip.is_broadcast() {
        return None;
    }
    Some(ip)
}

fn valid_peer_name(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validates one `node.wireguard_lan_peers` payload into typed peer entries.
///
/// # Errors
///
/// Returns `ActionError` with code `wireguard.input_invalid` if `listen_port` is `Some(0)` or any
/// peer has an invalid name, public key, duplicate public key, endpoint, or `/32` IPv4
/// `allowed_ips`.
pub fn validate_order(order: &WireGuardLanPeers) -> Result<Vec<ValidatedLanPeer>, ActionError> {
    let invalid = |what: &str| Err(ActionError::coded("wireguard.input_invalid", what));
    if order.listen_port == Some(0) {
        return invalid("listen_port");
    }
    let mut seen_keys = BTreeSet::new();
    let mut seen_ips = BTreeSet::new();
    let mut parsed = Vec::with_capacity(order.lan_peers.len());
    for peer in &order.lan_peers {
        if !valid_peer_name(&peer.name) {
            return invalid("lan_peers.name");
        }
        let Some(public_key) = decode_public_key(&peer.public_key) else {
            return invalid("lan_peers.public_key");
        };
        if !seen_keys.insert(public_key) {
            return invalid("lan_peers.public_key");
        }
        let Ok(endpoint) = peer.endpoint.parse::<SocketAddr>() else {
            return invalid("lan_peers.endpoint");
        };
        if endpoint.port() == 0 || endpoint.ip().is_unspecified() || endpoint.ip().is_multicast() {
            return invalid("lan_peers.endpoint");
        }
        let Some(allowed_ip) = parse_host_ipv4_cidr(&peer.allowed_ips) else {
            return invalid("lan_peers.allowed_ips");
        };
        if !seen_ips.insert(allowed_ip) {
            return invalid("lan_peers.allowed_ips");
        }
        parsed.push(ValidatedLanPeer {
            name: peer.name.clone(),
            required_source: order.lan_ip,
            public_key_b64: peer.public_key.clone(),
            public_key,
            endpoint,
            allowed_ip,
        });
    }
    Ok(parsed)
}

/// Inputs to [`plan_lan_peers`], grouped cleanly for readability.
#[derive(Debug)]
pub struct PlanInput<'a> {
    pub desired: &'a [ValidatedLanPeer],
    pub static_keys: &'a BTreeSet<[u8; 32]>,
    pub own_public_key: Option<[u8; 32]>,
    pub live: &'a [LiveLanPeer],
    pub installed_lan_routes: &'a BTreeSet<Ipv4Addr>,
    pub recorded_routes: &'a BTreeMap<String, EndpointRoute>,
    pub probing_routes: &'a BTreeMap<String, EndpointRoute>,
    pub current_routes: &'a BTreeMap<[u8; 32], Option<EndpointRoute>>,
}

/// Computes the dynamic LAN-peer-only plan for `phase` without ever touching any static/hub peer
/// in `input.static_keys`.
///
/// Mirrors Linux's `orbit_agent_vpn::peer::plan_lan_peers` using the shared
/// [`decide_promoted_peer_route`] rule, and additionally pins each probing peer's probe-start
/// route so a handshake completed just before roaming cannot promote an unreachable peer on the
/// new network.
#[must_use]
pub fn plan_lan_peers(input: &PlanInput<'_>, phase: LanPhase) -> MacLanPlan {
    let mut peers = Vec::new();
    let mut reset_keys = BTreeSet::new();
    let mut routes = BTreeMap::new();
    let mut probing_routes = BTreeMap::new();
    let mut active_desired_count = 0usize;

    for lan in input.desired {
        if input.static_keys.contains(&lan.public_key)
            || input.own_public_key == Some(lan.public_key)
        {
            continue;
        }
        let current_route = input
            .current_routes
            .get(&lan.public_key)
            .and_then(Option::as_ref);
        // The wildcard UDP socket follows the kernel's source selection. Omit ineligible
        // peers from both phases so even an existing session stops sending keepalives.
        if let Some(ip) = lan.required_source
            && current_route.and_then(|route| route.source_ip) != Some(IpAddr::V4(ip))
        {
            continue;
        }
        active_desired_count += 1;
        let existing = input.live.iter().find(|p| p.public_key == lan.public_key);
        let current_route = current_route.cloned();
        let fresh = existing.is_some_and(|p| handshake_fresh(p.time_since_last_handshake));
        let endpoint_matches = existing.is_some_and(|p| p.endpoint == Some(lan.endpoint));
        let is_promoted = existing.is_some_and(|p| p.promoted_ip == Some(lan.allowed_ip));
        let promoted_route_ok = decide_promoted_peer_route(
            input.recorded_routes.get(&lan.public_key_b64),
            current_route.as_ref(),
        ) == PromotedRouteAction::Keep;

        match phase {
            LanPhase::Probe => {
                let keep_promoted = is_promoted && endpoint_matches && fresh && promoted_route_ok;
                if keep_promoted {
                    peers.push(DesiredDynamicPeer {
                        public_key: lan.public_key,
                        endpoint: lan.endpoint,
                        keepalive: LAN_PERSISTENT_KEEPALIVE,
                        allowed_ip: Some(lan.allowed_ip),
                    });
                    if let Some(route) = input
                        .recorded_routes
                        .get(&lan.public_key_b64)
                        .cloned()
                        .or(current_route)
                    {
                        routes.insert(lan.public_key_b64.clone(), route);
                    }
                } else {
                    let was_probing = existing.is_some() && !is_promoted;
                    let probe_route_unchanged = current_route.is_some()
                        && input.probing_routes.get(&lan.public_key_b64) == current_route.as_ref();
                    // Reset any existing session whose endpoint changed, that was demoted from
                    // promoted state, or whose endpoint route changed/disappeared while probing so
                    // a handshake from a previous network can never promote on the new network.
                    if existing.is_some()
                        && (!endpoint_matches
                            || is_promoted
                            || (was_probing && !probe_route_unchanged))
                    {
                        reset_keys.insert(lan.public_key);
                    }
                    peers.push(DesiredDynamicPeer {
                        public_key: lan.public_key,
                        endpoint: lan.endpoint,
                        keepalive: LAN_PERSISTENT_KEEPALIVE,
                        allowed_ip: None,
                    });
                    if let Some(route) = current_route {
                        probing_routes.insert(lan.public_key_b64.clone(), route);
                    }
                }
            }
            LanPhase::Settle => {
                if is_promoted && endpoint_matches && fresh && promoted_route_ok {
                    // Already-promoted peer whose endpoint, handshake, and route are still valid.
                    peers.push(DesiredDynamicPeer {
                        public_key: lan.public_key,
                        endpoint: lan.endpoint,
                        keepalive: LAN_PERSISTENT_KEEPALIVE,
                        allowed_ip: Some(lan.allowed_ip),
                    });
                    if let Some(route) = input
                        .recorded_routes
                        .get(&lan.public_key_b64)
                        .cloned()
                        .or(current_route)
                    {
                        routes.insert(lan.public_key_b64.clone(), route);
                    }
                    continue;
                }
                let probe_route = input.probing_routes.get(&lan.public_key_b64);
                let handshook_after_probe =
                    existing.is_some_and(LiveLanPeer::handshook_after_probe);
                match current_route {
                    Some(route)
                        if endpoint_matches
                            && fresh
                            && handshook_after_probe
                            && probe_route == Some(&route) =>
                    {
                        peers.push(DesiredDynamicPeer {
                            public_key: lan.public_key,
                            endpoint: lan.endpoint,
                            keepalive: LAN_PERSISTENT_KEEPALIVE,
                            allowed_ip: Some(lan.allowed_ip),
                        });
                        routes.insert(lan.public_key_b64.clone(), route);
                    }
                    Some(new_route)
                        if existing.is_some()
                            && probe_route.is_some_and(|recorded| recorded != &new_route) =>
                    {
                        // A live probing peer's recorded OS endpoint route changed before settle:
                        // refuse to promote on any pre-roam session, reset it, and re-probe on the
                        // new route. Peers with no live probe record stay absent until the next
                        // externally triggered probe.
                        reset_keys.insert(lan.public_key);
                        peers.push(DesiredDynamicPeer {
                            public_key: lan.public_key,
                            endpoint: lan.endpoint,
                            keepalive: LAN_PERSISTENT_KEEPALIVE,
                            allowed_ip: None,
                        });
                        probing_routes.insert(lan.public_key_b64.clone(), new_route);
                    }
                    _ => {
                        // No qualifying handshake on the probe-start route (or no route): remove
                        // the peer completely so traffic stays on the hub.
                    }
                }
            }
        }
    }

    let desired_promoted_ips: BTreeSet<Ipv4Addr> =
        peers.iter().filter_map(|p| p.allowed_ip).collect();
    let remove_routes: Vec<Ipv4Addr> = input
        .installed_lan_routes
        .difference(&desired_promoted_ips)
        .copied()
        .collect();
    let add_routes: Vec<Ipv4Addr> = desired_promoted_ips
        .difference(input.installed_lan_routes)
        .copied()
        .collect();

    let outcome = if active_desired_count == 0 {
        ProbeOutcome::Idle
    } else if peers.iter().any(|p| p.allowed_ip.is_none()) {
        ProbeOutcome::NeedsSettle
    } else {
        ProbeOutcome::Settled
    };

    MacLanPlan {
        peers,
        reset_keys,
        add_routes,
        remove_routes,
        routes,
        probing_routes,
        outcome,
    }
}

/// Applies a validated `node.wireguard_lan_peers` order to a running tunnel:
/// 1. Applies peer changes (including withdrawals / empty list) first so a port-rebind failure
///    never leaves stale dynamic LAN peers or `/32` routes behind.
/// 2. Persists the applied peer list with the previous `listen_port` so a failed port transition
///    is never recorded as applied.
/// 3. Attempts the UDP `listen_port` rebind in place; on success, persists the new `listen_port`.
///
/// # Errors
///
/// Returns `ActionError` with code `wireguard.lan_peers_save_failed` or
/// `wireguard.lan_peers_apply_failed`.
pub fn apply_order_to_running_tunnel<FP, FS, FR>(
    previous: &WireGuardLanPeers,
    order: &WireGuardLanPeers,
    desired_count: usize,
    apply_peers: FP,
    mut save: FS,
    rebind_port: FR,
) -> Result<serde_json::Value, ActionError>
where
    FP: FnOnce() -> Result<ProbeOutcome, String>,
    FS: FnMut(&WireGuardLanPeers) -> Result<(), String>,
    FR: FnOnce(Option<u16>) -> Result<u16, String>,
{
    let outcome =
        apply_peers().map_err(|err| ActionError::coded("wireguard.lan_peers_apply_failed", err))?;
    let with_previous_port = WireGuardLanPeers {
        lan_ip: order.lan_ip,
        listen_port: previous.listen_port,
        lan_peers: order.lan_peers.clone(),
    };
    save(&with_previous_port)
        .map_err(|err| ActionError::coded("wireguard.lan_peers_save_failed", err))?;
    let bound_port = rebind_port(order.listen_port)
        .map_err(|err| ActionError::coded("wireguard.lan_peers_apply_failed", err))?;
    if order.listen_port != previous.listen_port {
        save(order).map_err(|err| ActionError::coded("wireguard.lan_peers_save_failed", err))?;
    }
    Ok(serde_json::json!({
        "listen_port": bound_port,
        "lan_peers": desired_count,
        "applied": true,
        "probing": outcome == ProbeOutcome::NeedsSettle,
    }))
}

fn rfc3339(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Builds the `NodeState.wireguard` observation from live boringtun peer stats and the configured
/// Cluster LAN peers, matching Linux's `orbit_agent_vpn::health::traffic_with_lan_paths`.
#[must_use]
pub fn build_wireguard_observation(
    ifname: &str,
    live_peers: &[LivePeerStats],
    configured_lan_peers: &[LanPeer],
    observed_at: DateTime<Utc>,
) -> WireGuardObservation {
    let lan_map: BTreeMap<&str, Ipv4Addr> = configured_lan_peers
        .iter()
        .filter_map(|lan| {
            Some((
                lan.public_key.as_str(),
                parse_host_ipv4_cidr(&lan.allowed_ips)?,
            ))
        })
        .collect();

    let mut peers: Vec<WireGuardPeerObservation> = live_peers
        .iter()
        .map(|peer| {
            let path = lan_map.get(peer.public_key_b64.as_str()).map(|expected| {
                if peer.promoted_ip == Some(*expected) {
                    WireGuardPeerPath::Lan
                } else {
                    WireGuardPeerPath::Hub
                }
            });
            WireGuardPeerObservation {
                public_key: peer.public_key_b64.clone(),
                last_handshake_at: peer.last_handshake_at.map(rfc3339),
                rx_bytes: Some(peer.rx_bytes),
                tx_bytes: Some(peer.tx_bytes),
                path,
            }
        })
        .collect();

    for lan_key in lan_map.keys() {
        if !peers.iter().any(|p| p.public_key == *lan_key) {
            peers.push(WireGuardPeerObservation {
                public_key: (*lan_key).to_owned(),
                last_handshake_at: None,
                rx_bytes: None,
                tx_bytes: None,
                path: Some(WireGuardPeerPath::Hub),
            });
        }
    }
    peers.sort_by(|a, b| a.public_key.cmp(&b.public_key));

    WireGuardObservation {
        interface: Some(ifname.to_owned()),
        interface_state: Some(WireGuardInterfaceState::Up),
        peers: Some(peers),
        observed_at: Some(rfc3339(observed_at)),
    }
}

/// Selects non-loopback, non-link-local, non-tunnel IPv4 addresses on UP host interfaces, sorted
/// and deduplicated for deterministic `NodeState.lan_addresses` reporting.
#[must_use]
pub fn filter_lan_ipv4_addresses(addrs: &[ObservedInterfaceAddr]) -> Vec<Ipv4Addr> {
    let mut out = BTreeSet::new();
    for entry in addrs {
        if !entry.up || entry.loopback || entry.point_to_point {
            continue;
        }
        if entry.name.starts_with("utun") || entry.name.starts_with("lo") {
            continue;
        }
        let ip = entry.addr;
        if ip.is_loopback()
            || ip.is_link_local()
            || ip.is_unspecified()
            || ip.is_multicast()
            || ip.is_broadcast()
        {
            continue;
        }
        out.insert(ip);
    }
    out.into_iter().collect()
}

/// Whether a batch of `SCDynamicStore` changed keys includes a host network change outside
/// Orbit's own `utun` interfaces.
///
/// An empty slice returns `true` (fail-open) so a notification whose keys could not be decoded
/// still triggers a check.
#[must_use]
pub fn is_relevant_dynamic_store_change(keys: &[&str]) -> bool {
    if keys.is_empty() {
        return true;
    }
    keys.iter().any(|key| !is_utun_ipv4_key(key))
}

fn is_utun_ipv4_key(key: &str) -> bool {
    let Some(ifname) = key
        .strip_prefix("State:/Network/Interface/")
        .and_then(|rest| rest.strip_suffix("/IPv4"))
    else {
        return false;
    };
    ifname
        .strip_prefix("utun")
        .is_some_and(|unit| !unit.is_empty() && unit.bytes().all(|b| b.is_ascii_digit()))
}

// ---------------------------------------------------------------------------
// macOS XNU `PF_ROUTE` `RTM_GET` wire format (platform-neutral codec)
// ---------------------------------------------------------------------------

/// `sizeof(struct rt_msghdr)` on macOS (arm64 and x86_64): 36-byte header + 56-byte `rt_metrics`.
pub const RT_MSGHDR_LEN: usize = 92;
const RTM_VERSION_DARWIN: u8 = 5;
const RTM_GET_DARWIN: u8 = 4;
const RTA_DST: i32 = 0x01;
const RTA_IFP: i32 = 0x10;
const RTAX_IFP: usize = 4;
const RTAX_IFA: usize = 5;
const RTAX_MAX: usize = 8;
const RTF_UP: i32 = 0x0001;
const RTF_REJECT: i32 = 0x0008;
const RTF_BLACKHOLE: i32 = 0x1000;
const BSD_AF_INET: u8 = 2;
const BSD_AF_LINK: u8 = 18;
const BSD_AF_INET6: u8 = 30;
const SOCKADDR_IN_LEN: usize = 16;
const SOCKADDR_IN6_LEN: usize = 28;
const SOCKADDR_DL_LEN: usize = 20;

/// XNU `ROUNDUP` alignment for `PF_ROUTE` sockaddrs: 4-byte (`sizeof(uint32_t)`) aligned.
#[must_use]
pub const fn roundup4(len: usize) -> usize {
    if len == 0 { 4 } else { (len + 3) & !3 }
}

/// Encodes a macOS `PF_ROUTE` `RTM_GET` request for `dst` requesting `RTA_DST | RTA_IFP` so XNU
/// fills both `rtm_index`/`RTA_IFP` (output interface) and `RTA_IFA` (preferred source IP).
#[must_use]
pub fn encode_rtm_get_request(dst: IpAddr, pid: i32, seq: i32) -> Vec<u8> {
    let dst_len = match dst {
        IpAddr::V4(_) => SOCKADDR_IN_LEN,
        IpAddr::V6(_) => SOCKADDR_IN6_LEN,
    };
    let total_len = RT_MSGHDR_LEN + roundup4(dst_len) + roundup4(SOCKADDR_DL_LEN);
    let mut buf = vec![0u8; total_len];

    // struct rt_msghdr
    let msglen = u16::try_from(total_len).expect("RTM_GET request fits in u16");
    buf[0..2].copy_from_slice(&msglen.to_ne_bytes());
    buf[2] = RTM_VERSION_DARWIN;
    buf[3] = RTM_GET_DARWIN;
    // rtm_index = 0 (bytes 4..6), pad (bytes 6..8)
    // rtm_flags = RTF_UP (bytes 8..12)
    buf[8..12].copy_from_slice(&RTF_UP.to_ne_bytes());
    // rtm_addrs = RTA_DST | RTA_IFP (bytes 12..16)
    buf[12..16].copy_from_slice(&(RTA_DST | RTA_IFP).to_ne_bytes());
    // rtm_pid (bytes 16..20)
    buf[16..20].copy_from_slice(&pid.to_ne_bytes());
    // rtm_seq (bytes 20..24)
    buf[20..24].copy_from_slice(&seq.to_ne_bytes());

    // RTA_DST sockaddr
    let mut off = RT_MSGHDR_LEN;
    match dst {
        IpAddr::V4(v4) => {
            buf[off] = u8::try_from(SOCKADDR_IN_LEN).expect("16 fits in u8");
            buf[off + 1] = BSD_AF_INET;
            buf[off + 4..off + 8].copy_from_slice(&v4.octets());
            off += roundup4(SOCKADDR_IN_LEN);
        }
        IpAddr::V6(v6) => {
            buf[off] = u8::try_from(SOCKADDR_IN6_LEN).expect("28 fits in u8");
            buf[off + 1] = BSD_AF_INET6;
            buf[off + 8..off + 24].copy_from_slice(&v6.octets());
            off += roundup4(SOCKADDR_IN6_LEN);
        }
    }

    // RTA_IFP placeholder sockaddr_dl (required when RTA_IFP bit is set in rtm_addrs)
    buf[off] = u8::try_from(SOCKADDR_DL_LEN).expect("20 fits in u8");
    buf[off + 1] = BSD_AF_LINK;

    buf
}

/// Outcome of inspecting one datagram read from a `PF_ROUTE` socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtmGetReply {
    /// Datagram belonged to another message type, pid, or sequence number; keep reading.
    Ignore,
    /// Matching reply indicating no usable route (error, down, reject, blackhole, or zero oif).
    NoRoute,
    /// Matching reply with an active output interface and optional preferred source IP.
    Route(EndpointRoute),
}

/// Parses one macOS `PF_ROUTE` `RTM_GET` reply datagram.
#[must_use]
pub fn parse_rtm_get_reply(buf: &[u8], expected_pid: i32, expected_seq: i32) -> RtmGetReply {
    if buf.len() < RT_MSGHDR_LEN {
        return RtmGetReply::Ignore;
    }
    let msglen = usize::from(u16::from_ne_bytes([buf[0], buf[1]]));
    if msglen < RT_MSGHDR_LEN || msglen > buf.len() {
        return RtmGetReply::Ignore;
    }
    let version = buf[2];
    let rtm_type = buf[3];
    if version != RTM_VERSION_DARWIN || rtm_type != RTM_GET_DARWIN {
        return RtmGetReply::Ignore;
    }
    let pid = i32::from_ne_bytes([buf[16], buf[17], buf[18], buf[19]]);
    let seq = i32::from_ne_bytes([buf[20], buf[21], buf[22], buf[23]]);
    if pid != expected_pid || seq != expected_seq {
        return RtmGetReply::Ignore;
    }
    let rtm_errno = i32::from_ne_bytes([buf[24], buf[25], buf[26], buf[27]]);
    if rtm_errno != 0 {
        return RtmGetReply::NoRoute;
    }
    let flags = i32::from_ne_bytes([buf[8], buf[9], buf[10], buf[11]]);
    if (flags & RTF_UP) == 0 || (flags & (RTF_REJECT | RTF_BLACKHOLE)) != 0 {
        return RtmGetReply::NoRoute;
    }
    let rtm_index = u16::from_ne_bytes([buf[4], buf[5]]);
    let addrs = i32::from_ne_bytes([buf[12], buf[13], buf[14], buf[15]]);

    let mut sdl_index: u16 = 0;
    let mut source_ip: Option<IpAddr> = None;
    let mut off = RT_MSGHDR_LEN;
    for bit in 0..RTAX_MAX {
        if (addrs & (1 << bit)) == 0 {
            continue;
        }
        if off + 2 > msglen {
            break;
        }
        let sa_len = usize::from(buf[off]);
        let sa_family = buf[off + 1];
        let step = roundup4(sa_len);
        if off + step > msglen || (sa_len > 0 && off + sa_len > msglen) {
            break;
        }
        if bit == RTAX_IFP && sa_family == BSD_AF_LINK && sa_len >= 4 {
            sdl_index = u16::from_ne_bytes([buf[off + 2], buf[off + 3]]);
        } else if bit == RTAX_IFA {
            if sa_family == BSD_AF_INET && sa_len >= 8 {
                let ip = Ipv4Addr::new(buf[off + 4], buf[off + 5], buf[off + 6], buf[off + 7]);
                if !ip.is_unspecified() {
                    source_ip = Some(IpAddr::V4(ip));
                }
            } else if sa_family == BSD_AF_INET6 && sa_len >= 24 {
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&buf[off + 8..off + 24]);
                let ip = std::net::Ipv6Addr::from(octets);
                if !ip.is_unspecified() {
                    source_ip = Some(IpAddr::V6(ip));
                }
            }
        }
        off += step;
    }

    let out_interface = if rtm_index != 0 {
        u32::from(rtm_index)
    } else {
        u32::from(sdl_index)
    };
    if out_interface == 0 {
        return RtmGetReply::NoRoute;
    }
    RtmGetReply::Route(EndpointRoute {
        out_interface,
        source_ip,
    })
}

// ---------------------------------------------------------------------------
// Event-driven controller state machine (no periodic loops)
// ---------------------------------------------------------------------------

/// Runs the event-driven macOS LAN peer controller.
///
/// Triggers:
/// - one startup probe (for persisted `lan_peers` if a tunnel is already up),
/// - `order_or_tunnel_trigger` (new `node.wireguard_lan_peers` order, tunnel connect, or LAN session expiry),
/// - `network_events` (`SCDynamicStore` IPv4 change notification),
/// - at most one active one-shot settle deadline (`deadline`, 10 s).
///
/// Every `network_events` wakeup runs `probe` immediately (demoting any peer whose endpoint route
/// disappeared or changed) AND notifies `state_changed` straight away so `NodeState.lan_addresses`
/// is published over NATS KV without waiting for the 30 s timer.
pub async fn run_controller_loop<P, PFut, S, SFut>(
    order_or_tunnel_trigger: Arc<Notify>,
    mut network_events: mpsc::Receiver<()>,
    state_changed: Arc<Notify>,
    shutdown: CancellationToken,
    deadline: Duration,
    mut probe: P,
    mut settle: S,
) where
    P: FnMut() -> PFut,
    PFut: Future<Output = Result<ProbeOutcome, String>>,
    S: FnMut() -> SFut,
    SFut: Future<Output = Result<SettleOutcome, String>>,
{
    let mut settle_at: Option<Instant> = match probe().await {
        Ok(ProbeOutcome::NeedsSettle) => Some(Instant::now() + deadline),
        Ok(ProbeOutcome::Idle | ProbeOutcome::Settled) => None,
        Err(error) => {
            tracing::warn!(%error, "initial macOS WireGuard LAN peer probe failed");
            None
        }
    };
    let mut recheck_after_settle = false;

    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            () = order_or_tunnel_trigger.notified() => {
                recheck_after_settle = false;
                match probe().await {
                    Ok(ProbeOutcome::NeedsSettle) => {
                        settle_at = Some(Instant::now() + deadline);
                    }
                    Ok(ProbeOutcome::Idle | ProbeOutcome::Settled) => {
                        settle_at = None;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "macOS WireGuard LAN peer probe after order/connect failed");
                    }
                }
                state_changed.notify_one();
            }
            event = network_events.recv() => {
                if event.is_none() {
                    if let Some(at) = settle_at.take() {
                        tokio::select! {
                            () = shutdown.cancelled() => return,
                            () = sleep_until(at) => {
                                if let Ok(SettleOutcome::Changed | SettleOutcome::Reprobing) = settle().await {
                                    state_changed.notify_one();
                                }
                            }
                        }
                    }
                    return;
                }
                // Immediately demote any promoted peer whose OS endpoint route disappeared or
                // changed, reset any probing peer whose route changed, and re-probe all LAN peers.
                match probe().await {
                    Ok(ProbeOutcome::NeedsSettle) => {
                        if settle_at.is_none() {
                            settle_at = Some(Instant::now() + deadline);
                        } else {
                            // Keep the existing settle deadline from starving during bursts, and
                            // run one follow-up probe/settle pass afterwards.
                            recheck_after_settle = true;
                        }
                    }
                    Ok(ProbeOutcome::Idle | ProbeOutcome::Settled) => {}
                    Err(error) => {
                        tracing::warn!(%error, "macOS WireGuard LAN peer probe after network change failed");
                    }
                }
                // Always publish immediately on every network change so `NodeState.lan_addresses`
                // updates in NATS KV straight away (even when `lan_peers` is empty or settled).
                state_changed.notify_one();
            }
            () = async {
                match settle_at {
                    Some(at) => sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                settle_at = None;
                match settle().await {
                    Ok(SettleOutcome::Reprobing) => {
                        // A probing peer's route changed before settle: it was reset and re-probed,
                        // so arm one fresh one-shot settle deadline.
                        recheck_after_settle = false;
                        settle_at = Some(Instant::now() + deadline);
                        state_changed.notify_one();
                    }
                    Ok(SettleOutcome::Changed) => {
                        state_changed.notify_one();
                    }
                    Ok(SettleOutcome::Unchanged) => {}
                    Err(error) => {
                        tracing::warn!(%error, "macOS WireGuard LAN peer settle failed");
                    }
                }
                if recheck_after_settle {
                    recheck_after_settle = false;
                    match probe().await {
                        Ok(ProbeOutcome::NeedsSettle) => {
                            settle_at = Some(Instant::now() + deadline);
                            state_changed.notify_one();
                        }
                        Ok(ProbeOutcome::Idle | ProbeOutcome::Settled) => {}
                        Err(error) => {
                            tracing::warn!(%error, "follow-up macOS WireGuard LAN peer probe failed");
                        }
                    }
                }
            }
        }
    }
}

/// Decoupled, serialized `NodeState` publisher for macOS nodes.
///
/// Runs slow full observations (`full_observe`: package-manager and VMPal scans) concurrently with
/// the serialized publisher loop so `network_changed` publishes fresh `lan_addresses` and
/// `wireguard` straight away from the cached state without blocking behind slow scans. Whenever a
/// full observation completes, `refresh_network` runs again right before publishing so stale
/// addresses captured before a roam can never overwrite newer network state.
pub struct StatePublisher<FO, RN, FB, P> {
    pub boot_id: Uuid,
    pub full_observe: FO,
    pub refresh_network: RN,
    pub fast_baseline: FB,
    pub publish: P,
}

impl<FO, FOFut, RN, RNFut, FB, P, PFut> StatePublisher<FO, RN, FB, P>
where
    FO: FnMut() -> FOFut,
    FOFut: Future<Output = Option<NodeState>>,
    RN: FnMut(NodeState) -> RNFut,
    RNFut: Future<Output = NodeState>,
    FB: FnMut() -> NodeState,
    P: FnMut(NodeState) -> PFut,
    PFut: Future<Output = ()>,
{
    pub async fn run(
        self,
        mut full_triggers: mpsc::Receiver<()>,
        network_changed: Arc<Notify>,
        shutdown: CancellationToken,
    ) {
        let StatePublisher {
            boot_id,
            mut full_observe,
            mut refresh_network,
            mut fast_baseline,
            mut publish,
        } = self;

        let latest_full: std::sync::Mutex<Option<NodeState>> = std::sync::Mutex::new(None);
        let full_ready = Notify::new();

        let producer = async {
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    ev = full_triggers.recv() => {
                        if ev.is_none() {
                            break;
                        }
                    }
                }
                let observed = tokio::select! {
                    () = shutdown.cancelled() => break,
                    res = full_observe() => res,
                };
                if let Some(report) = observed {
                    *latest_full
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(report);
                    full_ready.notify_one();
                }
            }
        };

        let publisher = async {
            let mut seq: u64 = 0;
            let mut cached: Option<NodeState> = None;
            loop {
                enum Event {
                    Full(Box<NodeState>),
                    Network,
                }
                let event = tokio::select! {
                    biased;
                    () = shutdown.cancelled() => break,
                    () = network_changed.notified() => Event::Network,
                    () = full_ready.notified() => {
                        let Some(report) = latest_full
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take()
                        else {
                            continue;
                        };
                        Event::Full(Box::new(report))
                    }
                };
                let mut report = match event {
                    Event::Full(full) => {
                        // Refresh network fields right before publishing so a slow full scan
                        // can never restore stale `lan_addresses` or `wireguard` observations.
                        let refreshed = refresh_network(*full).await;
                        cached = Some(refreshed.clone());
                        refreshed
                    }
                    Event::Network => {
                        let had_cached = cached.is_some();
                        let base = cached.clone().unwrap_or_else(&mut fast_baseline);
                        let refreshed = refresh_network(base).await;
                        if had_cached {
                            cached = Some(refreshed.clone());
                        }
                        refreshed
                    }
                };
                seq += 1;
                report.boot_id = Some(boot_id);
                report.seq = seq;
                publish(report).await;
            }
        };

        tokio::join!(producer, publisher);
    }
}

// ---------------------------------------------------------------------------
// Thin macOS-only OS shims (`PF_ROUTE`, `getifaddrs`, `SCDynamicStore`)
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod darwin {
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::io;
    use std::net::{IpAddr, Ipv4Addr};
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::thread::JoinHandle;

    use orbit_proto::lan_route::EndpointRoute;
    use tokio::sync::mpsc;

    use super::{
        ObservedInterfaceAddr, RT_MSGHDR_LEN, RtmGetReply, encode_rtm_get_request,
        filter_lan_ipv4_addresses, is_relevant_dynamic_store_change, parse_rtm_get_reply,
    };

    const _: () = assert!(size_of::<libc::rt_msghdr>() == RT_MSGHDR_LEN);

    static NEXT_SEQ: AtomicI32 = AtomicI32::new(1);

    /// Resolves an interface name (such as `utun4`) to its kernel interface index.
    pub(super) fn ifname_to_index(name: &str) -> Option<u32> {
        let c_name = CString::new(name).ok()?;
        // SAFETY: `c_name` is a valid NUL-terminated string.
        let idx = unsafe { libc::if_nametoindex(c_name.as_ptr()) };
        (idx != 0).then_some(idx)
    }

    /// Looks up the active macOS route to `dst` through a `PF_ROUTE` `RTM_GET` socket (never
    /// shelling out to `route`). Returns `Ok(None)` when no route exists or when the selected
    /// output interface matches `ignore_ifindex` (such as the WireGuard `utun` itself).
    pub(super) fn lookup_endpoint_route(
        dst: IpAddr,
        ignore_ifindex: Option<u32>,
    ) -> io::Result<Option<EndpointRoute>> {
        // SAFETY: `socket` takes plain integer constants and returns a new fd or -1.
        let raw = unsafe { libc::socket(libc::PF_ROUTE, libc::SOCK_RAW, libc::AF_UNSPEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a newly created fd exclusively owned here.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };

        // SAFETY: `fcntl` sets FD_CLOEXEC on our owned routing socket.
        let fd_flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
        if fd_flags >= 0 {
            // SAFETY: see above.
            let _ =
                unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) };
        }

        let timeout = libc::timeval {
            tv_sec: 1,
            tv_usec: 0,
        };
        let timeout_len =
            libc::socklen_t::try_from(size_of::<libc::timeval>()).expect("timeval fits");
        // SAFETY: `timeout` is a valid `libc::timeval` of `timeout_len` bytes.
        let _ = unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&raw const timeout).cast(),
                timeout_len,
            )
        };

        let pid = i32::try_from(std::process::id()).unwrap_or(1);
        let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
        let req = encode_rtm_get_request(dst, pid, seq);

        // SAFETY: `req` is a valid byte slice of `req.len()` bytes.
        let written = unsafe { libc::write(fd.as_raw_fd(), req.as_ptr().cast(), req.len()) };
        if written < 0 {
            let err = io::Error::last_os_error();
            if matches!(
                err.raw_os_error(),
                Some(libc::ESRCH | libc::ENETUNREACH | libc::EHOSTUNREACH)
            ) {
                return Ok(None);
            }
            return Err(err);
        }

        let mut buf = [0u8; 2048];
        for _ in 0..64 {
            // SAFETY: `buf` is valid for writes of `buf.len()` bytes.
            let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) {
                    return Ok(None);
                }
                return Err(err);
            }
            let n = usize::try_from(n).unwrap_or(0);
            match parse_rtm_get_reply(&buf[..n], pid, seq) {
                RtmGetReply::Ignore => continue,
                RtmGetReply::NoRoute => return Ok(None),
                RtmGetReply::Route(route) => {
                    if ignore_ifindex == Some(route.out_interface) {
                        return Ok(None);
                    }
                    return Ok(Some(route));
                }
            }
        }
        Ok(None)
    }

    /// Reads current non-loopback, non-link-local, non-tunnel IPv4 addresses via `getifaddrs`.
    pub(super) fn current_lan_addresses() -> Vec<Ipv4Addr> {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        // SAFETY: `getifaddrs` allocates a linked list and stores its head in `list`; freed once below.
        if unsafe { libc::getifaddrs(&raw mut list) } != 0 {
            return Vec::new();
        }
        let up_flag = u32::try_from(libc::IFF_UP).unwrap_or(0);
        let lo_flag = u32::try_from(libc::IFF_LOOPBACK).unwrap_or(0);
        let p2p_flag = u32::try_from(libc::IFF_POINTOPOINT).unwrap_or(0);
        let mut observed = Vec::new();
        let mut cursor = list;
        while !cursor.is_null() {
            // SAFETY: `cursor` points to a node allocated by `getifaddrs`, valid until `freeifaddrs`.
            let entry = unsafe { &*cursor };
            cursor = entry.ifa_next;
            if entry.ifa_addr.is_null() || entry.ifa_name.is_null() {
                continue;
            }
            // SAFETY: non-null `ifa_addr` begins with `sockaddr` containing `sa_family`.
            let family = i32::from(unsafe { (*entry.ifa_addr).sa_family });
            if family != libc::AF_INET {
                continue;
            }
            // SAFETY: an `AF_INET` address is a `sockaddr_in`.
            let sin = unsafe { &*entry.ifa_addr.cast::<libc::sockaddr_in>() };
            // SAFETY: `ifa_name` is a NUL-terminated C string owned by the `ifaddrs` list.
            let name = unsafe { CStr::from_ptr(entry.ifa_name) };
            let flags = entry.ifa_flags;
            observed.push(ObservedInterfaceAddr {
                name: name.to_string_lossy().into_owned(),
                addr: Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)),
                up: (flags & up_flag) != 0,
                loopback: (flags & lo_flag) != 0,
                point_to_point: (flags & p2p_flag) != 0,
            });
        }
        // SAFETY: `list` came from `getifaddrs` and is freed once.
        unsafe { libc::freeifaddrs(list) };
        filter_lan_ipv4_addresses(&observed)
    }

    // -----------------------------------------------------------------------
    // Thin `SCDynamicStore` FFI shim (event-driven IPv4 change notifications)
    // -----------------------------------------------------------------------

    type CFRef = *const c_void;
    type CFIndex = isize;
    type CFStringEncoding = u32;
    const K_CF_STRING_ENCODING_UTF8: CFStringEncoding = 0x0800_0100;

    type SCDynamicStoreCallBack =
        unsafe extern "C" fn(store: CFRef, changed_keys: CFRef, info: *mut c_void);

    #[repr(C)]
    struct SCDynamicStoreContext {
        version: CFIndex,
        info: *mut c_void,
        retain: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
        release: Option<unsafe extern "C" fn(*const c_void)>,
        copy_description: Option<unsafe extern "C" fn(*const c_void) -> CFRef>,
    }

    #[repr(C)]
    struct OpaqueStatic {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct CFRunLoopSourceContext {
        version: CFIndex,
        info: *mut c_void,
        retain: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
        release: Option<unsafe extern "C" fn(*const c_void)>,
        copy_description: Option<unsafe extern "C" fn(*const c_void) -> CFRef>,
        equal: Option<unsafe extern "C" fn(*const c_void, *const c_void) -> u8>,
        hash: Option<unsafe extern "C" fn(*const c_void) -> usize>,
        schedule: Option<unsafe extern "C" fn(*mut c_void, CFRef, CFRef)>,
        cancel: Option<unsafe extern "C" fn(*mut c_void, CFRef, CFRef)>,
        perform: Option<unsafe extern "C" fn(*mut c_void)>,
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFTypeArrayCallBacks: OpaqueStatic;
        static kCFRunLoopDefaultMode: CFRef;
        fn CFStringCreateWithBytes(
            alloc: CFRef,
            bytes: *const u8,
            num_bytes: CFIndex,
            encoding: CFStringEncoding,
            is_external: u8,
        ) -> CFRef;
        fn CFStringGetCString(
            the_string: CFRef,
            buffer: *mut c_char,
            buffer_size: CFIndex,
            encoding: CFStringEncoding,
        ) -> u8;
        fn CFArrayCreate(
            alloc: CFRef,
            values: *const CFRef,
            num_values: CFIndex,
            callbacks: *const c_void,
        ) -> CFRef;
        fn CFArrayGetCount(the_array: CFRef) -> CFIndex;
        fn CFArrayGetValueAtIndex(the_array: CFRef, idx: CFIndex) -> CFRef;
        fn CFRetain(cf: CFRef) -> CFRef;
        fn CFRelease(cf: CFRef);
        fn CFRunLoopGetCurrent() -> CFRef;
        fn CFRunLoopAddSource(rl: CFRef, source: CFRef, mode: CFRef);
        fn CFRunLoopSourceCreate(
            allocator: CFRef,
            order: CFIndex,
            context: *mut CFRunLoopSourceContext,
        ) -> CFRef;
        fn CFRunLoopSourceSignal(source: CFRef);
        fn CFRunLoopWakeUp(rl: CFRef);
        fn CFRunLoopRun();
        fn CFRunLoopStop(rl: CFRef);
    }

    #[link(name = "SystemConfiguration", kind = "framework")]
    unsafe extern "C" {
        fn SCDynamicStoreCreate(
            allocator: CFRef,
            name: CFRef,
            callout: Option<SCDynamicStoreCallBack>,
            context: *mut SCDynamicStoreContext,
        ) -> CFRef;
        fn SCDynamicStoreSetNotificationKeys(store: CFRef, keys: CFRef, patterns: CFRef) -> u8;
        fn SCDynamicStoreCreateRunLoopSource(
            allocator: CFRef,
            store: CFRef,
            order: CFIndex,
        ) -> CFRef;
    }

    /// RAII wrapper for a non-null retained CoreFoundation object.
    ///
    /// Using [`std::ptr::NonNull`] guarantees `CFRelease(NULL)` can never be called even if a CF
    /// constructor fails and returns null.
    struct CfOwned(std::ptr::NonNull<c_void>);

    #[cfg(test)]
    pub(super) fn cf_null_check_is_none() -> bool {
        CfOwned::new(std::ptr::null()).is_none()
    }

    impl CfOwned {
        fn new(ptr: CFRef) -> Option<Self> {
            std::ptr::NonNull::new(ptr.cast_mut()).map(Self)
        }

        fn as_ptr(&self) -> CFRef {
            self.0.as_ptr().cast_const()
        }
    }

    impl Drop for CfOwned {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a non-null owned CF object created/retained by us.
            unsafe { CFRelease(self.0.as_ptr().cast_const()) };
        }
    }

    /// Thread-safe handle to a retained `CFRunLoopRef` + version-0 stop `CFRunLoopSourceRef`.
    /// Signaling `stop_source` is sticky, so `Drop` stops the run loop cleanly even if called
    /// before the monitor thread finishes entering `CFRunLoopRun`.
    struct RunLoopStopHandle {
        run_loop: CFRef,
        stop_source: CFRef,
    }

    // SAFETY: `CFRunLoopSourceSignal`, `CFRunLoopWakeUp`, and `CFRelease` are documented
    // thread-safe on retained `CFRunLoopRef` / `CFRunLoopSourceRef` handles.
    unsafe impl Send for RunLoopStopHandle {}

    impl Drop for RunLoopStopHandle {
        fn drop(&mut self) {
            // SAFETY: both handles were retained via `CFRetain` before being stored here.
            unsafe {
                CFRelease(self.stop_source);
                CFRelease(self.run_loop);
            }
        }
    }

    unsafe extern "C" fn stop_source_perform(_info: *mut c_void) {
        // SAFETY: invoked on the `orbit-sc-netmon` run loop thread to exit `CFRunLoopRun`.
        unsafe { CFRunLoopStop(CFRunLoopGetCurrent()) };
    }

    fn cf_string(s: &str) -> Option<CfOwned> {
        let len = CFIndex::try_from(s.len()).ok()?;
        // SAFETY: `s.as_ptr()` is valid for `len` bytes of UTF-8.
        CfOwned::new(unsafe {
            CFStringCreateWithBytes(
                std::ptr::null(),
                s.as_ptr(),
                len,
                K_CF_STRING_ENCODING_UTF8,
                0,
            )
        })
    }

    fn cf_string_array(items: &[&str]) -> Option<CfOwned> {
        let strings: Vec<CfOwned> = items.iter().map(|s| cf_string(s)).collect::<Option<_>>()?;
        let ptrs: Vec<CFRef> = strings.iter().map(CfOwned::as_ptr).collect();
        let count = CFIndex::try_from(ptrs.len()).ok()?;
        // SAFETY: `ptrs` contains `count` valid `CFStringRef`s and `kCFTypeArrayCallBacks` retains them.
        CfOwned::new(unsafe {
            CFArrayCreate(
                std::ptr::null(),
                ptrs.as_ptr(),
                count,
                (&raw const kCFTypeArrayCallBacks).cast(),
            )
        })
    }

    unsafe extern "C" fn dynamic_store_callback(
        _store: CFRef,
        changed_keys: CFRef,
        info: *mut c_void,
    ) {
        if info.is_null() {
            return;
        }
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: `info` points to a `mpsc::Sender<()>` kept alive on the `orbit-sc-netmon`
            // thread for the entire lifetime of `SCDynamicStore` / `CFRunLoopRun`.
            let tx = unsafe { &*info.cast::<mpsc::Sender<()>>() };
            let mut decoded: Vec<String> = Vec::new();
            if !changed_keys.is_null() {
                // SAFETY: `changed_keys` is a valid `CFArrayRef` passed by `SCDynamicStore`.
                let count = unsafe { CFArrayGetCount(changed_keys) };
                let mut buf = [0 as c_char; 256];
                for i in 0..count {
                    // SAFETY: `0 <= i < count` within `changed_keys`.
                    let item = unsafe { CFArrayGetValueAtIndex(changed_keys, i) };
                    if item.is_null() {
                        continue;
                    }
                    // SAFETY: `buf` is valid for `buf.len()` bytes; `item` is a `CFStringRef`.
                    let ok = unsafe {
                        CFStringGetCString(
                            item,
                            buf.as_mut_ptr(),
                            CFIndex::try_from(buf.len()).unwrap_or(256),
                            K_CF_STRING_ENCODING_UTF8,
                        )
                    };
                    if ok != 0 {
                        // SAFETY: `CFStringGetCString` returned nonzero so `buf` is NUL-terminated.
                        if let Ok(s) = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_str() {
                            decoded.push(s.to_owned());
                        }
                    }
                }
            }
            let refs: Vec<&str> = decoded.iter().map(String::as_str).collect();
            if is_relevant_dynamic_store_change(&refs) {
                // Bounded capacity 1 coalesces bursts without dropping a pending wakeup.
                let _ = tx.try_send(());
            }
        }));
    }

    /// Event-driven macOS IPv4 network change monitor backed by `SCDynamicStore`.
    ///
    /// Subscribes to `State:/Network/Global/IPv4` and `State:/Network/Interface/.*/IPv4`.
    /// Dropping stops the run loop and joins the monitor thread.
    pub struct NetworkMonitor {
        stop_handle: Option<RunLoopStopHandle>,
        thread: Option<JoinHandle<()>>,
    }

    impl NetworkMonitor {
        /// Starts the `SCDynamicStore` monitor thread and delivers coalesced change notifications
        /// to `events`.
        pub fn start(events: mpsc::Sender<()>) -> Result<Self, String> {
            let (ready_tx, ready_rx) =
                std::sync::mpsc::sync_channel::<Result<RunLoopStopHandle, String>>(1);
            let thread = std::thread::Builder::new()
                .name("orbit-sc-netmon".into())
                .spawn(move || {
                    let tx_box = Box::new(events);
                    let mut ctx = SCDynamicStoreContext {
                        version: 0,
                        info: (&raw const *tx_box).cast_mut().cast(),
                        retain: None,
                        release: None,
                        copy_description: None,
                    };
                    let Some(name) = cf_string("dev.hardimpact.orbit-agent.lan-peers") else {
                        let _ = ready_tx.send(Err("could not allocate CFString name".into()));
                        return;
                    };
                    // SAFETY: `name` is valid, `ctx` points at `tx_box` which outlives `store` and
                    // `CFRunLoopRun` below.
                    let Some(store) = CfOwned::new(unsafe {
                        SCDynamicStoreCreate(
                            std::ptr::null(),
                            name.as_ptr(),
                            Some(dynamic_store_callback),
                            &raw mut ctx,
                        )
                    }) else {
                        let _ = ready_tx.send(Err("SCDynamicStoreCreate returned null".into()));
                        return;
                    };
                    let Some(keys) = cf_string_array(&["State:/Network/Global/IPv4"]) else {
                        let _ = ready_tx.send(Err("could not allocate SCDynamicStore keys".into()));
                        return;
                    };
                    let Some(patterns) = cf_string_array(&["State:/Network/Interface/.*/IPv4"])
                    else {
                        let _ =
                            ready_tx.send(Err("could not allocate SCDynamicStore patterns".into()));
                        return;
                    };
                    // SAFETY: `store`, `keys`, and `patterns` are valid CF objects.
                    let subscribed = unsafe {
                        SCDynamicStoreSetNotificationKeys(
                            store.as_ptr(),
                            keys.as_ptr(),
                            patterns.as_ptr(),
                        )
                    };
                    if subscribed == 0 {
                        let _ =
                            ready_tx.send(Err("SCDynamicStoreSetNotificationKeys failed".into()));
                        return;
                    }
                    // SAFETY: `store` is a valid `SCDynamicStoreRef`.
                    let Some(source) = CfOwned::new(unsafe {
                        SCDynamicStoreCreateRunLoopSource(std::ptr::null(), store.as_ptr(), 0)
                    }) else {
                        let _ = ready_tx
                            .send(Err("SCDynamicStoreCreateRunLoopSource returned null".into()));
                        return;
                    };
                    let mut stop_ctx = CFRunLoopSourceContext {
                        version: 0,
                        info: std::ptr::null_mut(),
                        retain: None,
                        release: None,
                        copy_description: None,
                        equal: None,
                        hash: None,
                        schedule: None,
                        cancel: None,
                        perform: Some(stop_source_perform),
                    };
                    // SAFETY: `stop_ctx` is a valid version-0 `CFRunLoopSourceContext`.
                    let Some(stop_source) = CfOwned::new(unsafe {
                        CFRunLoopSourceCreate(std::ptr::null(), 0, &raw mut stop_ctx)
                    }) else {
                        let _ = ready_tx.send(Err("CFRunLoopSourceCreate returned null".into()));
                        return;
                    };
                    // SAFETY: `CFRunLoopGetCurrent` returns this thread's run loop; retaining it
                    // and `stop_source` lets `Drop` wake and stop the run loop race-free.
                    let rl = unsafe { CFRunLoopGetCurrent() };
                    // SAFETY: `rl`, `source`, `stop_source`, and `kCFRunLoopDefaultMode` are valid.
                    unsafe {
                        CFRetain(rl);
                        CFRetain(stop_source.as_ptr());
                        CFRunLoopAddSource(rl, source.as_ptr(), kCFRunLoopDefaultMode);
                        CFRunLoopAddSource(rl, stop_source.as_ptr(), kCFRunLoopDefaultMode);
                    }
                    let handle = RunLoopStopHandle {
                        run_loop: rl,
                        stop_source: stop_source.as_ptr(),
                    };
                    if ready_tx.send(Ok(handle)).is_err() {
                        return;
                    }
                    // SAFETY: runs this thread's run loop until `stop_source` is signaled on Drop.
                    unsafe { CFRunLoopRun() };
                    // Drop CF objects before `tx_box` so no callback can run after `tx_box` frees.
                    drop(stop_source);
                    drop(source);
                    drop(store);
                    drop(tx_box);
                })
                .map_err(|err| format!("spawn SCDynamicStore monitor thread: {err}"))?;

            match ready_rx.recv() {
                Ok(Ok(stop_handle)) => Ok(Self {
                    stop_handle: Some(stop_handle),
                    thread: Some(thread),
                }),
                Ok(Err(err)) => {
                    let _ = thread.join();
                    Err(err)
                }
                Err(_) => {
                    let _ = thread.join();
                    Err("SCDynamicStore monitor thread exited before ready".into())
                }
            }
        }
    }

    impl Drop for NetworkMonitor {
        fn drop(&mut self) {
            if let Some(handle) = self.stop_handle.take() {
                // SAFETY: `CFRunLoopSourceSignal` and `CFRunLoopWakeUp` are thread-safe on
                // retained handles; signaling the version-0 source is sticky even before
                // `CFRunLoopRun` starts.
                unsafe {
                    CFRunLoopSourceSignal(handle.stop_source);
                    CFRunLoopWakeUp(handle.run_loop);
                }
                drop(handle);
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub use darwin::NetworkMonitor;

#[cfg(target_os = "macos")]
pub fn ifname_to_index(name: &str) -> Option<u32> {
    darwin::ifname_to_index(name)
}

#[cfg(target_os = "macos")]
pub fn lookup_endpoint_route(
    dst: IpAddr,
    ignore_ifindex: Option<u32>,
) -> std::io::Result<Option<EndpointRoute>> {
    darwin::lookup_endpoint_route(dst, ignore_ifindex)
}

#[cfg(target_os = "macos")]
pub fn current_lan_addresses() -> Vec<Ipv4Addr> {
    darwin::current_lan_addresses()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn key_b64(fill: u8) -> (String, [u8; 32]) {
        let raw = [fill; 32];
        (base64::engine::general_purpose::STANDARD.encode(raw), raw)
    }

    fn lan_peer(name: &str, fill: u8, endpoint: &str, allowed: &str) -> LanPeer {
        let (public_key, _) = key_b64(fill);
        LanPeer {
            name: name.to_owned(),
            public_key,
            endpoint: endpoint.to_owned(),
            allowed_ips: allowed.to_owned(),
        }
    }

    fn route(oif: u32, src: Option<&str>) -> EndpointRoute {
        EndpointRoute {
            out_interface: oif,
            source_ip: src.map(|s| s.parse().unwrap()),
        }
    }

    #[test]
    fn validates_lan_peers_order_and_rejects_bad_fields() {
        let valid = WireGuardLanPeers {
            lan_ip: None,
            listen_port: Some(51820),
            lan_peers: vec![
                lan_peer("beast", 10, "192.168.6.20:51820", "10.44.0.10/32"),
                lan_peer("shark", 11, "192.168.6.40:51820", "10.44.0.11/32"),
            ],
        };
        let parsed = validate_order(&valid).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].allowed_ip, Ipv4Addr::new(10, 44, 0, 10));
        assert_eq!(parsed[1].endpoint, "192.168.6.40:51820".parse().unwrap());

        // Empty order with no listen_port is valid (clears LAN peers).
        assert!(
            validate_order(&WireGuardLanPeers::default())
                .unwrap()
                .is_empty()
        );

        // Port 0 rejected with `wireguard.input_invalid`.
        let port_zero_err = validate_order(&WireGuardLanPeers {
            lan_ip: None,
            listen_port: Some(0),
            lan_peers: Vec::new(),
        })
        .unwrap_err();
        assert_eq!(port_zero_err.code(), "wireguard.input_invalid");

        // Duplicate public key rejected.
        let dup_key = WireGuardLanPeers {
            lan_ip: None,
            listen_port: Some(51820),
            lan_peers: vec![
                lan_peer("beast", 10, "192.168.6.20:51820", "10.44.0.10/32"),
                lan_peer("sabre", 10, "192.168.6.30:51820", "10.44.0.11/32"),
            ],
        };
        assert_eq!(
            validate_order(&dup_key).unwrap_err().code(),
            "wireguard.input_invalid"
        );

        // Duplicate /32 IP rejected.
        let dup_ip = WireGuardLanPeers {
            lan_ip: None,
            listen_port: Some(51820),
            lan_peers: vec![
                lan_peer("beast", 10, "192.168.6.20:51820", "10.44.0.10/32"),
                lan_peer("sabre", 11, "192.168.6.30:51820", "10.44.0.10/32"),
            ],
        };
        assert_eq!(
            validate_order(&dup_ip).unwrap_err().code(),
            "wireguard.input_invalid"
        );

        // Non-/32 prefix rejected.
        let non_host = WireGuardLanPeers {
            lan_ip: None,
            listen_port: Some(51820),
            lan_peers: vec![lan_peer("beast", 10, "192.168.6.20:51820", "10.44.0.0/24")],
        };
        assert_eq!(
            validate_order(&non_host).unwrap_err().code(),
            "wireguard.input_invalid"
        );

        // Bad endpoint port 0 or bad key rejected.
        let bad_ep = WireGuardLanPeers {
            lan_ip: None,
            listen_port: Some(51820),
            lan_peers: vec![lan_peer("beast", 10, "192.168.6.20:0", "10.44.0.10/32")],
        };
        assert_eq!(
            validate_order(&bad_ep).unwrap_err().code(),
            "wireguard.input_invalid"
        );

        let mut bad_key = lan_peer("beast", 10, "192.168.6.20:51820", "10.44.0.10/32");
        bad_key.public_key = "not-a-key".into();
        assert_eq!(
            validate_order(&WireGuardLanPeers {
                lan_ip: None,
                listen_port: Some(51820),
                lan_peers: vec![bad_key],
            })
            .unwrap_err()
            .code(),
            "wireguard.input_invalid"
        );
    }

    fn source_plan(
        lan_ip: Option<Ipv4Addr>,
        current: Option<EndpointRoute>,
        phase: LanPhase,
    ) -> MacLanPlan {
        let desired = validate_order(&WireGuardLanPeers {
            lan_ip,
            listen_port: Some(51820),
            lan_peers: vec![lan_peer("beast", 10, "192.168.6.20:51820", "10.44.0.10/32")],
        })
        .unwrap();
        let peer = &desired[0];
        let live = LiveLanPeer {
            public_key: peer.public_key,
            endpoint: Some(peer.endpoint),
            promoted_ip: (phase == LanPhase::Probe).then_some(peer.allowed_ip),
            time_since_last_handshake: Some(Duration::ZERO),
            probe_started_at: Duration::ZERO,
            last_handshake_monotonic: Some(Duration::from_secs(1)),
        };
        let pinned =
            BTreeMap::from([(peer.public_key_b64.clone(), route(4, Some("192.168.6.50")))]);
        plan_lan_peers(
            &PlanInput {
                desired: &desired,
                static_keys: &BTreeSet::new(),
                own_public_key: None,
                live: &[live],
                installed_lan_routes: &BTreeSet::new(),
                recorded_routes: &pinned,
                probing_routes: &pinned,
                current_routes: &BTreeMap::from([(peer.public_key, current)]),
            },
            phase,
        )
    }

    const LAN_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 6, 50);

    #[test]
    fn lan_source_mismatch_is_not_probed() {
        for phase in [LanPhase::Probe, LanPhase::Settle] {
            let plan = source_plan(Some(LAN_IP), Some(route(5, Some("192.168.6.51"))), phase);
            assert!(plan.peers.is_empty());
            assert!(plan.probing_routes.is_empty());
        }
    }

    #[test]
    fn lan_source_unknown_route_is_not_probed() {
        for current in [None, Some(route(4, None))] {
            assert!(
                source_plan(Some(LAN_IP), current, LanPhase::Probe)
                    .peers
                    .is_empty()
            );
        }
    }

    #[test]
    fn lan_source_match_promotes() {
        let plan = source_plan(
            Some(LAN_IP),
            Some(route(4, Some("192.168.6.50"))),
            LanPhase::Settle,
        );
        assert_eq!(plan.peers[0].allowed_ip, Some(Ipv4Addr::new(10, 44, 0, 10)));
    }

    #[test]
    fn lan_source_absent_keeps_old_behaviour() {
        let plan = source_plan(None, None, LanPhase::Probe);
        assert_eq!(plan.outcome, ProbeOutcome::NeedsSettle);
        assert_eq!(plan.peers[0].allowed_ip, None);
    }

    #[test]
    fn plan_probes_promotes_demotes_on_route_change_and_protects_hub_key() {
        let (_, hub_key) = key_b64(1);
        let (_, own_key) = key_b64(2);
        let (beast_b64, beast_key) = key_b64(10);
        let (_, shark_key) = key_b64(11);
        let static_keys = BTreeSet::from([hub_key]);

        let order = WireGuardLanPeers {
            lan_ip: None,
            listen_port: Some(51820),
            lan_peers: vec![
                lan_peer("hub-collision", 1, "192.168.6.1:51820", "10.44.0.1/32"),
                lan_peer("self-collision", 2, "192.168.1.180:51820", "10.44.0.6/32"),
                lan_peer("beast", 10, "192.168.6.20:51820", "10.44.0.10/32"),
                lan_peer("shark", 11, "192.168.6.40:51820", "10.44.0.11/32"),
            ],
        };
        let desired = validate_order(&order).unwrap();

        let lan_route = route(4, Some("192.168.1.180"));
        let current_routes = BTreeMap::from([
            (beast_key, Some(lan_route.clone())),
            (shark_key, Some(lan_route.clone())),
        ]);

        // Phase 1 (Probe): adds beast and shark with empty AllowedIPs and keepalive 25; skips hub and self.
        let empty_set = BTreeSet::new();
        let empty_routes = BTreeMap::new();
        let p1 = plan_lan_peers(
            &PlanInput {
                desired: &desired,
                static_keys: &static_keys,
                own_public_key: Some(own_key),
                live: &[],
                installed_lan_routes: &empty_set,
                recorded_routes: &empty_routes,
                probing_routes: &empty_routes,
                current_routes: &current_routes,
            },
            LanPhase::Probe,
        );
        assert_eq!(p1.outcome, ProbeOutcome::NeedsSettle);
        assert_eq!(p1.peers.len(), 2);
        assert!(
            p1.peers
                .iter()
                .all(|p| p.allowed_ip.is_none() && p.keepalive == 25)
        );
        assert!(p1.add_routes.is_empty());
        assert!(p1.remove_routes.is_empty());
        assert!(p1.reset_keys.is_empty());
        assert_eq!(p1.probing_routes.get(&beast_b64), Some(&lan_route));

        // Phase 2 (Settle): beast completed handshake after probe start on the probe-start route,
        // shark did not. beast is promoted to /32 (with utun route + recorded endpoint route);
        // shark is removed.
        let live_after_probe = vec![
            LiveLanPeer {
                public_key: beast_key,
                endpoint: Some("192.168.6.20:51820".parse().unwrap()),
                promoted_ip: None,
                time_since_last_handshake: Some(Duration::from_secs(2)),
                probe_started_at: Duration::from_secs(10),
                last_handshake_monotonic: Some(Duration::from_secs(12)),
            },
            LiveLanPeer {
                public_key: shark_key,
                endpoint: Some("192.168.6.40:51820".parse().unwrap()),
                promoted_ip: None,
                time_since_last_handshake: None,
                probe_started_at: Duration::from_secs(10),
                last_handshake_monotonic: None,
            },
        ];
        let p2 = plan_lan_peers(
            &PlanInput {
                desired: &desired,
                static_keys: &static_keys,
                own_public_key: Some(own_key),
                live: &live_after_probe,
                installed_lan_routes: &empty_set,
                recorded_routes: &empty_routes,
                probing_routes: &p1.probing_routes,
                current_routes: &current_routes,
            },
            LanPhase::Settle,
        );
        assert_eq!(p2.peers.len(), 1);
        assert_eq!(p2.peers[0].public_key, beast_key);
        assert_eq!(p2.peers[0].allowed_ip, Some(Ipv4Addr::new(10, 44, 0, 10)));
        assert_eq!(p2.add_routes, vec![Ipv4Addr::new(10, 44, 0, 10)]);
        assert!(p2.remove_routes.is_empty());
        assert_eq!(p2.routes.get(&beast_b64), Some(&lan_route));
        assert!(p2.probing_routes.is_empty());

        // Phase 3 (Probe on unrelated network event where beast's route is unchanged):
        // beast keeps its /32 untouched (no reset, no route flap); shark is re-probed.
        let live_promoted = vec![LiveLanPeer {
            public_key: beast_key,
            endpoint: Some("192.168.6.20:51820".parse().unwrap()),
            promoted_ip: Some(Ipv4Addr::new(10, 44, 0, 10)),
            time_since_last_handshake: Some(Duration::from_secs(30)),
            probe_started_at: Duration::from_secs(10),
            last_handshake_monotonic: Some(Duration::from_secs(12)),
        }];
        let installed = BTreeSet::from([Ipv4Addr::new(10, 44, 0, 10)]);
        let p3 = plan_lan_peers(
            &PlanInput {
                desired: &desired,
                static_keys: &static_keys,
                own_public_key: Some(own_key),
                live: &live_promoted,
                installed_lan_routes: &installed,
                recorded_routes: &p2.routes,
                probing_routes: &empty_routes,
                current_routes: &current_routes,
            },
            LanPhase::Probe,
        );
        assert_eq!(p3.outcome, ProbeOutcome::NeedsSettle);
        assert!(p3.reset_keys.is_empty());
        assert!(p3.add_routes.is_empty());
        assert!(p3.remove_routes.is_empty());
        assert_eq!(p3.peers[0].allowed_ip, Some(Ipv4Addr::new(10, 44, 0, 10)));
        assert_eq!(p3.peers[1].allowed_ip, None);

        // Phase 4 (Network change: Wi-Fi switched to coffee shop, source IP changed -> demote beast at once!).
        let coffee_route = route(4, Some("172.20.10.3"));
        let changed_routes = BTreeMap::from([
            (beast_key, Some(coffee_route.clone())),
            (shark_key, Some(coffee_route)),
        ]);
        let p4 = plan_lan_peers(
            &PlanInput {
                desired: &desired,
                static_keys: &static_keys,
                own_public_key: Some(own_key),
                live: &live_promoted,
                installed_lan_routes: &installed,
                recorded_routes: &p2.routes,
                probing_routes: &p3.probing_routes,
                current_routes: &changed_routes,
            },
            LanPhase::Probe,
        );
        assert_eq!(p4.outcome, ProbeOutcome::NeedsSettle);
        assert!(p4.reset_keys.contains(&beast_key));
        assert_eq!(p4.remove_routes, vec![Ipv4Addr::new(10, 44, 0, 10)]);
        assert!(p4.add_routes.is_empty());
        assert!(p4.peers.iter().all(|p| p.allowed_ip.is_none()));
        assert!(p4.routes.is_empty());

        // Phase 5 (Network change: route disappeared completely -> demote beast at once!).
        let gone_routes = BTreeMap::from([(beast_key, None), (shark_key, None)]);
        let p5 = plan_lan_peers(
            &PlanInput {
                desired: &desired,
                static_keys: &static_keys,
                own_public_key: Some(own_key),
                live: &live_promoted,
                installed_lan_routes: &installed,
                recorded_routes: &p2.routes,
                probing_routes: &empty_routes,
                current_routes: &gone_routes,
            },
            LanPhase::Probe,
        );
        assert!(p5.reset_keys.contains(&beast_key));
        assert_eq!(p5.remove_routes, vec![Ipv4Addr::new(10, 44, 0, 10)]);
        assert!(p5.peers.iter().all(|p| p.allowed_ip.is_none()));

        // Phase 6 (Expired handshake > 180 s -> demote and reset for fresh probe).
        let live_expired = vec![LiveLanPeer {
            public_key: beast_key,
            endpoint: Some("192.168.6.20:51820".parse().unwrap()),
            promoted_ip: Some(Ipv4Addr::new(10, 44, 0, 10)),
            time_since_last_handshake: Some(HANDSHAKE_LIFETIME + Duration::from_secs(1)),
            probe_started_at: Duration::from_secs(10),
            last_handshake_monotonic: Some(Duration::from_secs(12)),
        }];
        let p_expired = plan_lan_peers(
            &PlanInput {
                desired: &desired,
                static_keys: &static_keys,
                own_public_key: Some(own_key),
                live: &live_expired,
                installed_lan_routes: &installed,
                recorded_routes: &p2.routes,
                probing_routes: &empty_routes,
                current_routes: &current_routes,
            },
            LanPhase::Probe,
        );
        assert!(p_expired.reset_keys.contains(&beast_key));
        assert_eq!(p_expired.remove_routes, vec![Ipv4Addr::new(10, 44, 0, 10)]);
        assert!(p_expired.peers.iter().all(|p| p.allowed_ip.is_none()));

        // Phase 7 (Empty order clears all dynamic peers and removes installed /32 routes).
        let p6 = plan_lan_peers(
            &PlanInput {
                desired: &[],
                static_keys: &static_keys,
                own_public_key: Some(own_key),
                live: &live_promoted,
                installed_lan_routes: &installed,
                recorded_routes: &p2.routes,
                probing_routes: &p4.probing_routes,
                current_routes: &BTreeMap::new(),
            },
            LanPhase::Probe,
        );
        assert_eq!(p6.outcome, ProbeOutcome::Idle);
        assert!(p6.peers.is_empty());
        assert_eq!(p6.remove_routes, vec![Ipv4Addr::new(10, 44, 0, 10)]);
        assert!(p6.routes.is_empty());
        assert!(p6.probing_routes.is_empty());
    }

    #[test]
    fn roaming_between_probe_and_settle_never_promotes_old_handshake() {
        let (beast_b64, beast_key) = key_b64(10);
        let static_keys = BTreeSet::new();
        let empty_set = BTreeSet::new();
        let empty_routes = BTreeMap::new();
        let desired = validate_order(&WireGuardLanPeers {
            lan_ip: None,
            listen_port: Some(51820),
            lan_peers: vec![lan_peer("beast", 10, "192.168.6.20:51820", "10.44.0.10/32")],
        })
        .unwrap();

        let route_a = route(4, Some("192.168.1.180"));
        let route_b = route(4, Some("172.20.10.3"));
        let routes_a = BTreeMap::from([(beast_key, Some(route_a.clone()))]);
        let routes_b = BTreeMap::from([(beast_key, Some(route_b.clone()))]);

        // 1. Start probing on network A: probe records `route_a`.
        let probe_a = plan_lan_peers(
            &PlanInput {
                desired: &desired,
                static_keys: &static_keys,
                own_public_key: None,
                live: &[],
                installed_lan_routes: &empty_set,
                recorded_routes: &empty_routes,
                probing_routes: &empty_routes,
                current_routes: &routes_a,
            },
            LanPhase::Probe,
        );
        assert_eq!(probe_a.probing_routes.get(&beast_b64), Some(&route_a));

        // 2. Peer handshakes on network A, then Mac switches to network B BEFORE settle.
        let live_handshook_on_a = vec![LiveLanPeer {
            public_key: beast_key,
            endpoint: Some("192.168.6.20:51820".parse().unwrap()),
            promoted_ip: None,
            time_since_last_handshake: Some(Duration::from_secs(2)),
            probe_started_at: Duration::from_secs(10),
            last_handshake_monotonic: Some(Duration::from_secs(12)),
        }];

        // 2a. If a network-change Probe runs before settle: it resets the peer's session and
        // records `route_b` as the new probe-start route (no `/32`).
        let probe_after_roam = plan_lan_peers(
            &PlanInput {
                desired: &desired,
                static_keys: &static_keys,
                own_public_key: None,
                live: &live_handshook_on_a,
                installed_lan_routes: &empty_set,
                recorded_routes: &empty_routes,
                probing_routes: &probe_a.probing_routes,
                current_routes: &routes_b,
            },
            LanPhase::Probe,
        );
        assert!(probe_after_roam.reset_keys.contains(&beast_key));
        assert!(probe_after_roam.add_routes.is_empty());
        assert_eq!(probe_after_roam.peers[0].allowed_ip, None);
        assert_eq!(
            probe_after_roam.probing_routes.get(&beast_b64),
            Some(&route_b)
        );

        // 2b. Even if Settle fires BEFORE a network-change Probe ran: Settle sees `route_b !=
        // route_a`, refuses to promote on A's handshake, resets the session, and re-probes on B.
        let settle_after_roam = plan_lan_peers(
            &PlanInput {
                desired: &desired,
                static_keys: &static_keys,
                own_public_key: None,
                live: &live_handshook_on_a,
                installed_lan_routes: &empty_set,
                recorded_routes: &empty_routes,
                probing_routes: &probe_a.probing_routes,
                current_routes: &routes_b,
            },
            LanPhase::Settle,
        );
        assert!(settle_after_roam.reset_keys.contains(&beast_key));
        assert!(settle_after_roam.add_routes.is_empty());
        assert_eq!(settle_after_roam.outcome, ProbeOutcome::NeedsSettle);
        assert_eq!(settle_after_roam.peers.len(), 1);
        assert_eq!(settle_after_roam.peers[0].allowed_ip, None);
        assert_eq!(
            settle_after_roam.probing_routes.get(&beast_b64),
            Some(&route_b)
        );

        // 3. A stale handshake from before the B probe started is ALSO rejected at settle on B.
        let live_stale_hs = vec![LiveLanPeer {
            public_key: beast_key,
            endpoint: Some("192.168.6.20:51820".parse().unwrap()),
            promoted_ip: None,
            time_since_last_handshake: Some(Duration::from_secs(5)),
            probe_started_at: Duration::from_secs(20),
            last_handshake_monotonic: Some(Duration::from_secs(12)),
        }];
        let settle_stale = plan_lan_peers(
            &PlanInput {
                desired: &desired,
                static_keys: &static_keys,
                own_public_key: None,
                live: &live_stale_hs,
                installed_lan_routes: &empty_set,
                recorded_routes: &empty_routes,
                probing_routes: &settle_after_roam.probing_routes,
                current_routes: &routes_b,
            },
            LanPhase::Settle,
        );
        assert!(settle_stale.peers.is_empty());
        assert!(settle_stale.add_routes.is_empty());

        // 4. Only once a fresh handshake completes on B after B's probe started does settle promote.
        let live_fresh_on_b = vec![LiveLanPeer {
            public_key: beast_key,
            endpoint: Some("192.168.6.20:51820".parse().unwrap()),
            promoted_ip: None,
            time_since_last_handshake: Some(Duration::from_secs(1)),
            probe_started_at: Duration::from_secs(20),
            last_handshake_monotonic: Some(Duration::from_secs(21)),
        }];
        let settle_on_b = plan_lan_peers(
            &PlanInput {
                desired: &desired,
                static_keys: &static_keys,
                own_public_key: None,
                live: &live_fresh_on_b,
                installed_lan_routes: &empty_set,
                recorded_routes: &empty_routes,
                probing_routes: &settle_after_roam.probing_routes,
                current_routes: &routes_b,
            },
            LanPhase::Settle,
        );
        assert_eq!(settle_on_b.peers.len(), 1);
        assert_eq!(
            settle_on_b.peers[0].allowed_ip,
            Some(Ipv4Addr::new(10, 44, 0, 10))
        );
        assert_eq!(settle_on_b.add_routes, vec![Ipv4Addr::new(10, 44, 0, 10)]);
        assert_eq!(settle_on_b.routes.get(&beast_b64), Some(&route_b));
    }

    #[test]
    fn remote_initiated_handshake_at_probe_start_promotes_both_sides_and_keeps_hub_stats() {
        let (hub_b64, hub_key) = key_b64(1);
        let (nick_b64, nick_key) = key_b64(10);
        let (studio_b64, studio_key) = key_b64(11);
        let static_keys = BTreeSet::from([hub_key]);
        let empty_set = BTreeSet::new();
        let empty_routes = BTreeMap::new();

        let nick_desired = validate_order(&WireGuardLanPeers {
            lan_ip: None,
            listen_port: Some(51820),
            lan_peers: vec![lan_peer(
                "studio",
                11,
                "192.168.6.50:51820",
                "10.44.0.18/32",
            )],
        })
        .unwrap();
        let studio_desired = validate_order(&WireGuardLanPeers {
            lan_ip: None,
            listen_port: Some(51820),
            lan_peers: vec![lan_peer("nick", 10, "192.168.6.30:51820", "10.44.0.6/32")],
        })
        .unwrap();

        let nick_route = route(4, Some("192.168.6.30"));
        let studio_route = route(4, Some("192.168.6.50"));
        let nick_routes = BTreeMap::from([(studio_key, Some(nick_route.clone()))]);
        let studio_routes = BTreeMap::from([(nick_key, Some(studio_route.clone()))]);

        let nick_probe = plan_lan_peers(
            &PlanInput {
                desired: &nick_desired,
                static_keys: &static_keys,
                own_public_key: Some(nick_key),
                live: &[],
                installed_lan_routes: &empty_set,
                recorded_routes: &empty_routes,
                probing_routes: &empty_routes,
                current_routes: &nick_routes,
            },
            LanPhase::Probe,
        );
        let studio_probe = plan_lan_peers(
            &PlanInput {
                desired: &studio_desired,
                static_keys: &static_keys,
                own_public_key: Some(studio_key),
                live: &[],
                installed_lan_routes: &empty_set,
                recorded_routes: &empty_routes,
                probing_routes: &empty_routes,
                current_routes: &studio_routes,
            },
            LanPhase::Probe,
        );

        // studio initiates so the handshake completes right at nick's `probe_started_at` (because
        // nick recorded `probe_started_at` before adding studio) and after studio's `probe_started_at`.
        let nick_live = vec![LiveLanPeer {
            public_key: studio_key,
            endpoint: Some("192.168.6.50:51820".parse().unwrap()),
            promoted_ip: None,
            time_since_last_handshake: Some(Duration::from_secs(10)),
            probe_started_at: Duration::from_secs(5),
            last_handshake_monotonic: Some(Duration::from_secs(5)),
        }];
        let studio_live = vec![LiveLanPeer {
            public_key: nick_key,
            endpoint: Some("192.168.6.30:51820".parse().unwrap()),
            promoted_ip: None,
            time_since_last_handshake: Some(Duration::from_secs(9)),
            probe_started_at: Duration::from_secs(4),
            last_handshake_monotonic: Some(Duration::from_secs(5)),
        }];

        let nick_settle = plan_lan_peers(
            &PlanInput {
                desired: &nick_desired,
                static_keys: &static_keys,
                own_public_key: Some(nick_key),
                live: &nick_live,
                installed_lan_routes: &empty_set,
                recorded_routes: &empty_routes,
                probing_routes: &nick_probe.probing_routes,
                current_routes: &nick_routes,
            },
            LanPhase::Settle,
        );
        let studio_settle = plan_lan_peers(
            &PlanInput {
                desired: &studio_desired,
                static_keys: &static_keys,
                own_public_key: Some(studio_key),
                live: &studio_live,
                installed_lan_routes: &empty_set,
                recorded_routes: &empty_routes,
                probing_routes: &studio_probe.probing_routes,
                current_routes: &studio_routes,
            },
            LanPhase::Settle,
        );

        assert_eq!(nick_settle.peers.len(), 1);
        assert_eq!(
            nick_settle.peers[0].allowed_ip,
            Some(Ipv4Addr::new(10, 44, 0, 18))
        );
        assert_eq!(nick_settle.routes.get(&studio_b64), Some(&nick_route));

        assert_eq!(studio_settle.peers.len(), 1);
        assert_eq!(
            studio_settle.peers[0].allowed_ip,
            Some(Ipv4Addr::new(10, 44, 0, 6))
        );
        assert_eq!(studio_settle.routes.get(&nick_b64), Some(&studio_route));

        // Hub peer stats remain untouched (path: None, rx/tx exact).
        let now = DateTime::parse_from_rfc3339("2026-12-21T18:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let obs = build_wireguard_observation(
            "utun4",
            &[
                LivePeerStats {
                    public_key_b64: hub_b64.clone(),
                    last_handshake_at: Some(now),
                    rx_bytes: 1234,
                    tx_bytes: 5678,
                    promoted_ip: None,
                },
                LivePeerStats {
                    public_key_b64: studio_b64.clone(),
                    last_handshake_at: Some(now),
                    rx_bytes: 0,
                    tx_bytes: 0,
                    promoted_ip: Some(Ipv4Addr::new(10, 44, 0, 18)),
                },
            ],
            &[lan_peer(
                "studio",
                11,
                "192.168.6.50:51820",
                "10.44.0.18/32",
            )],
            now,
        );
        let peers = obs.peers.unwrap();
        let hub_obs = peers.iter().find(|p| p.public_key == hub_b64).unwrap();
        assert_eq!(hub_obs.path, None);
        assert_eq!(hub_obs.rx_bytes, Some(1234));
        assert_eq!(hub_obs.tx_bytes, Some(5678));
    }

    #[test]
    fn apply_order_clears_peers_and_keeps_previous_port_when_rebind_fails() {
        let previous = WireGuardLanPeers {
            lan_ip: None,
            listen_port: Some(51820),
            lan_peers: vec![lan_peer("beast", 10, "192.168.6.20:51820", "10.44.0.10/32")],
        };
        let empty = WireGuardLanPeers {
            lan_ip: Some(Ipv4Addr::new(192, 168, 6, 50)),
            ..Default::default()
        };
        let peers_applied = std::cell::Cell::new(false);
        let mut saved: Vec<WireGuardLanPeers> = Vec::new();

        let err = apply_order_to_running_tunnel(
            &previous,
            &empty,
            0,
            || {
                peers_applied.set(true);
                Ok(ProbeOutcome::Idle)
            },
            |cfg| {
                saved.push(cfg.clone());
                Ok(())
            },
            |port| {
                assert_eq!(port, None);
                assert!(
                    peers_applied.get(),
                    "peers must be withdrawn before port rebind"
                );
                Err("bind UDP port 0 failed".into())
            },
        )
        .unwrap_err();

        assert_eq!(err.code(), "wireguard.lan_peers_apply_failed", "{err}");
        assert!(peers_applied.get());
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].lan_ip, empty.lan_ip);
        assert!(saved[0].lan_peers.is_empty(), "empty peer list persisted");
        assert_eq!(
            saved[0].listen_port,
            Some(51820),
            "failed port transition must not be recorded as applied"
        );
    }

    #[test]
    fn observation_reports_hub_without_path_and_lan_peers_with_lan_or_hub_path() {
        let (hub_b64, _) = key_b64(1);
        let (beast_b64, _) = key_b64(10);
        let (shark_b64, _) = key_b64(11);
        let now = DateTime::parse_from_rfc3339("2026-12-21T15:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let hs = DateTime::parse_from_rfc3339("2026-12-21T14:59:50Z")
            .unwrap()
            .with_timezone(&Utc);

        let live = vec![
            LivePeerStats {
                public_key_b64: hub_b64.clone(),
                last_handshake_at: Some(hs),
                rx_bytes: 1000,
                tx_bytes: 2000,
                promoted_ip: None,
            },
            LivePeerStats {
                public_key_b64: beast_b64.clone(),
                last_handshake_at: Some(hs),
                rx_bytes: 500,
                tx_bytes: 600,
                promoted_ip: Some(Ipv4Addr::new(10, 44, 0, 10)),
            },
        ];
        // shark was removed after settle (not in `live`), so it must still be reported on `hub`.
        let configured = vec![
            lan_peer("beast", 10, "192.168.6.20:51820", "10.44.0.10/32"),
            lan_peer("shark", 11, "192.168.6.40:51820", "10.44.0.11/32"),
        ];

        let obs = build_wireguard_observation("utun4", &live, &configured, now);
        assert_eq!(obs.interface.as_deref(), Some("utun4"));
        assert_eq!(obs.interface_state, Some(WireGuardInterfaceState::Up));
        let peers = obs.peers.unwrap();
        assert_eq!(peers.len(), 3);

        let by_key: BTreeMap<&str, &WireGuardPeerObservation> =
            peers.iter().map(|p| (p.public_key.as_str(), p)).collect();
        assert_eq!(by_key[hub_b64.as_str()].path, None);
        assert_eq!(
            by_key[beast_b64.as_str()].path,
            Some(WireGuardPeerPath::Lan)
        );
        assert_eq!(by_key[beast_b64.as_str()].rx_bytes, Some(500));
        assert_eq!(
            by_key[shark_b64.as_str()].path,
            Some(WireGuardPeerPath::Hub)
        );
        assert_eq!(by_key[shark_b64.as_str()].last_handshake_at, None);
        assert_eq!(by_key[shark_b64.as_str()].rx_bytes, None);
    }

    #[test]
    fn filters_lan_ipv4_addresses_and_dynamic_store_keys() {
        let addrs = vec![
            ObservedInterfaceAddr {
                name: "lo0".into(),
                addr: Ipv4Addr::LOCALHOST,
                up: true,
                loopback: true,
                point_to_point: false,
            },
            ObservedInterfaceAddr {
                name: "utun4".into(),
                addr: Ipv4Addr::new(10, 44, 0, 6),
                up: true,
                loopback: false,
                point_to_point: true,
            },
            ObservedInterfaceAddr {
                name: "en0".into(),
                addr: Ipv4Addr::new(169, 254, 10, 2),
                up: true,
                loopback: false,
                point_to_point: false,
            },
            ObservedInterfaceAddr {
                name: "en1".into(),
                addr: Ipv4Addr::new(192, 168, 6, 50),
                up: false,
                loopback: false,
                point_to_point: false,
            },
            ObservedInterfaceAddr {
                name: "en0".into(),
                addr: Ipv4Addr::new(192, 168, 1, 180),
                up: true,
                loopback: false,
                point_to_point: false,
            },
            ObservedInterfaceAddr {
                name: "en2".into(),
                addr: Ipv4Addr::new(192, 168, 6, 10),
                up: true,
                loopback: false,
                point_to_point: false,
            },
            // Duplicate address deduplicated
            ObservedInterfaceAddr {
                name: "bridge0".into(),
                addr: Ipv4Addr::new(192, 168, 1, 180),
                up: true,
                loopback: false,
                point_to_point: false,
            },
        ];
        assert_eq!(
            filter_lan_ipv4_addresses(&addrs),
            vec![
                Ipv4Addr::new(192, 168, 1, 180),
                Ipv4Addr::new(192, 168, 6, 10),
            ]
        );

        assert!(!is_relevant_dynamic_store_change(&[
            "State:/Network/Interface/utun4/IPv4"
        ]));
        assert!(is_relevant_dynamic_store_change(&[
            "State:/Network/Interface/utun4/IPv4",
            "State:/Network/Interface/en0/IPv4",
        ]));
        assert!(is_relevant_dynamic_store_change(&[
            "State:/Network/Global/IPv4"
        ]));
        assert!(is_relevant_dynamic_store_change(&[]));
    }

    /// Helper to synthesize a macOS XNU `PF_ROUTE` `RTM_GET` reply for unit testing on Linux.
    fn synth_rtm_reply(
        pid: i32,
        seq: i32,
        rtm_index: u16,
        flags: i32,
        errno: i32,
        sockaddrs: &[(usize, Vec<u8>)],
    ) -> Vec<u8> {
        let mut addrs: i32 = 0;
        let mut body = Vec::new();
        for (bit, sa) in sockaddrs {
            addrs |= 1 << bit;
            body.extend_from_slice(sa);
            let padded = roundup4(sa.len());
            body.resize(body.len() + (padded - sa.len()), 0);
        }
        let total = RT_MSGHDR_LEN + body.len();
        let mut buf = vec![0u8; RT_MSGHDR_LEN];
        buf[0..2].copy_from_slice(&u16::try_from(total).unwrap().to_ne_bytes());
        buf[2] = RTM_VERSION_DARWIN;
        buf[3] = RTM_GET_DARWIN;
        buf[4..6].copy_from_slice(&rtm_index.to_ne_bytes());
        buf[8..12].copy_from_slice(&flags.to_ne_bytes());
        buf[12..16].copy_from_slice(&addrs.to_ne_bytes());
        buf[16..20].copy_from_slice(&pid.to_ne_bytes());
        buf[20..24].copy_from_slice(&seq.to_ne_bytes());
        buf[24..28].copy_from_slice(&errno.to_ne_bytes());
        buf.extend_from_slice(&body);
        buf
    }

    fn sockaddr_in_bytes(ip: Ipv4Addr) -> Vec<u8> {
        let mut sa = vec![0u8; SOCKADDR_IN_LEN];
        sa[0] = SOCKADDR_IN_LEN as u8;
        sa[1] = BSD_AF_INET;
        sa[4..8].copy_from_slice(&ip.octets());
        sa
    }

    fn sockaddr_dl_bytes(index: u16, len: u8) -> Vec<u8> {
        let mut sa = vec![0u8; usize::from(len)];
        sa[0] = len;
        sa[1] = BSD_AF_LINK;
        sa[2..4].copy_from_slice(&index.to_ne_bytes());
        sa
    }

    #[test]
    fn encodes_and_parses_macos_pf_route_rtm_get_messages() {
        let req = encode_rtm_get_request("192.168.6.20".parse().unwrap(), 4242, 7);
        assert_eq!(req.len(), RT_MSGHDR_LEN + SOCKADDR_IN_LEN + SOCKADDR_DL_LEN);
        assert_eq!(u16::from_ne_bytes([req[0], req[1]]) as usize, req.len());
        assert_eq!(req[2], RTM_VERSION_DARWIN);
        assert_eq!(req[3], RTM_GET_DARWIN);
        assert_eq!(
            i32::from_ne_bytes([req[12], req[13], req[14], req[15]]),
            RTA_DST | RTA_IFP
        );
        assert_eq!(
            &req[RT_MSGHDR_LEN + 4..RT_MSGHDR_LEN + 8],
            &[192, 168, 6, 20]
        );

        // Reply with non-4-byte-aligned sockaddr_dl (len = 22 -> padded to 24) before RTA_IFA.
        let reply = synth_rtm_reply(
            4242,
            7,
            6,
            RTF_UP,
            0,
            &[
                (0, sockaddr_in_bytes(Ipv4Addr::new(192, 168, 6, 20))),
                (1, sockaddr_in_bytes(Ipv4Addr::new(192, 168, 1, 1))),
                (RTAX_IFP, sockaddr_dl_bytes(6, 22)),
                (RTAX_IFA, sockaddr_in_bytes(Ipv4Addr::new(192, 168, 1, 180))),
            ],
        );
        assert_eq!(
            parse_rtm_get_reply(&reply, 4242, 7),
            RtmGetReply::Route(EndpointRoute {
                out_interface: 6,
                source_ip: Some("192.168.1.180".parse().unwrap()),
            })
        );

        // Falls back to sdl_index when rtm_index == 0.
        let fallback_idx = synth_rtm_reply(
            4242,
            7,
            0,
            RTF_UP,
            0,
            &[(RTAX_IFP, sockaddr_dl_bytes(9, 20))],
        );
        assert_eq!(
            parse_rtm_get_reply(&fallback_idx, 4242, 7),
            RtmGetReply::Route(EndpointRoute {
                out_interface: 9,
                source_ip: None,
            })
        );

        // Reject / blackhole / errno -> NoRoute.
        let reject = synth_rtm_reply(4242, 7, 6, RTF_UP | RTF_REJECT, 0, &[]);
        assert_eq!(parse_rtm_get_reply(&reject, 4242, 7), RtmGetReply::NoRoute);
        let blackhole = synth_rtm_reply(4242, 7, 6, RTF_UP | RTF_BLACKHOLE, 0, &[]);
        assert_eq!(
            parse_rtm_get_reply(&blackhole, 4242, 7),
            RtmGetReply::NoRoute
        );
        let err = synth_rtm_reply(4242, 7, 6, RTF_UP, 3, &[]);
        assert_eq!(parse_rtm_get_reply(&err, 4242, 7), RtmGetReply::NoRoute);

        // Mismatched pid or seq -> Ignore.
        assert_eq!(parse_rtm_get_reply(&reply, 9999, 7), RtmGetReply::Ignore);
        assert_eq!(parse_rtm_get_reply(&reply, 4242, 8), RtmGetReply::Ignore);
    }

    #[tokio::test(start_paused = true)]
    async fn controller_loop_is_strictly_event_driven_and_notifies_state_on_network_change() {
        let trigger = Arc::new(Notify::new());
        let state_changed = Arc::new(Notify::new());
        let shutdown = CancellationToken::new();
        let (net_tx, net_rx) = mpsc::channel(1);
        let probes = Arc::new(AtomicUsize::new(0));
        let settles = Arc::new(AtomicUsize::new(0));
        let state_notifies = Arc::new(AtomicUsize::new(0));

        let notify_counter = Arc::clone(&state_notifies);
        let state_watch = Arc::clone(&state_changed);
        let watcher = tokio::spawn(async move {
            loop {
                state_watch.notified().await;
                notify_counter.fetch_add(1, Ordering::SeqCst);
            }
        });

        let probes_c = Arc::clone(&probes);
        let settles_c = Arc::clone(&settles);
        let handle = tokio::spawn(run_controller_loop(
            Arc::clone(&trigger),
            net_rx,
            Arc::clone(&state_changed),
            shutdown.clone(),
            LAN_PROBE_DEADLINE,
            move || {
                let n = probes_c.fetch_add(1, Ordering::SeqCst);
                async move {
                    // 0 = startup (Idle), 1 = network event while Idle (still publishes state!),
                    // 2 = order trigger (NeedsSettle).
                    Ok(if n < 2 {
                        ProbeOutcome::Idle
                    } else {
                        ProbeOutcome::NeedsSettle
                    })
                }
            },
            move || {
                settles_c.fetch_add(1, Ordering::SeqCst);
                async { Ok(SettleOutcome::Changed) }
            },
        ));

        // Startup probe runs once; advancing an hour with no triggers does zero work.
        tokio::task::yield_now().await;
        assert_eq!(probes.load(Ordering::SeqCst), 1);
        assert_eq!(settles.load(Ordering::SeqCst), 0);
        tokio::time::advance(Duration::from_secs(3600)).await;
        tokio::task::yield_now().await;
        assert_eq!(probes.load(Ordering::SeqCst), 1);
        assert_eq!(settles.load(Ordering::SeqCst), 0);

        // Network change event while Idle: probes AND immediately notifies state_changed for lan_addresses!
        net_tx.send(()).await.unwrap();
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        assert_eq!(settles.load(Ordering::SeqCst), 0);
        assert_eq!(state_notifies.load(Ordering::SeqCst), 1);

        // Order trigger: probes and arms one-shot 10 s settle.
        trigger.notify_one();
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert_eq!(probes.load(Ordering::SeqCst), 3);
        assert_eq!(settles.load(Ordering::SeqCst), 0);
        assert_eq!(state_notifies.load(Ordering::SeqCst), 2);

        tokio::time::advance(Duration::from_secs(9)).await;
        tokio::task::yield_now().await;
        assert_eq!(settles.load(Ordering::SeqCst), 0);

        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert_eq!(settles.load(Ordering::SeqCst), 1);
        assert_eq!(state_notifies.load(Ordering::SeqCst), 3);

        // Idle again: advancing another hour does zero work.
        tokio::time::advance(Duration::from_secs(3600)).await;
        tokio::task::yield_now().await;
        assert_eq!(probes.load(Ordering::SeqCst), 3);
        assert_eq!(settles.load(Ordering::SeqCst), 1);

        shutdown.cancel();
        handle.await.unwrap();
        watcher.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn network_event_during_pending_settle_still_probes_immediately() {
        let trigger = Arc::new(Notify::new());
        let state_changed = Arc::new(Notify::new());
        let shutdown = CancellationToken::new();
        let (net_tx, net_rx) = mpsc::channel(1);
        let probes = Arc::new(AtomicUsize::new(0));
        let settles = Arc::new(AtomicUsize::new(0));

        let probes_c = Arc::clone(&probes);
        let settles_c = Arc::clone(&settles);
        let handle = tokio::spawn(run_controller_loop(
            Arc::clone(&trigger),
            net_rx,
            Arc::clone(&state_changed),
            shutdown.clone(),
            LAN_PROBE_DEADLINE,
            move || {
                let n = probes_c.fetch_add(1, Ordering::SeqCst);
                async move {
                    Ok(if n < 2 {
                        ProbeOutcome::NeedsSettle
                    } else {
                        ProbeOutcome::Settled
                    })
                }
            },
            move || {
                settles_c.fetch_add(1, Ordering::SeqCst);
                async { Ok(SettleOutcome::Changed) }
            },
        ));

        // Startup arms a 10 s settle deadline.
        tokio::task::yield_now().await;
        assert_eq!(probes.load(Ordering::SeqCst), 1);

        // Network event at +2 s must run `probe` immediately (e.g. to demote a route-less peer)
        // without waiting 8 s for the pending settle.
        tokio::time::advance(Duration::from_secs(2)).await;
        net_tx.send(()).await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        assert_eq!(settles.load(Ordering::SeqCst), 0);

        // Original settle fires on schedule at +10 s, followed by the queued follow-up probe.
        tokio::time::advance(Duration::from_secs(8)).await;
        tokio::task::yield_now().await;
        assert_eq!(settles.load(Ordering::SeqCst), 1);
        assert_eq!(probes.load(Ordering::SeqCst), 3);

        shutdown.cancel();
        handle.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn settle_reprobing_arms_fresh_one_shot_deadline() {
        let trigger = Arc::new(Notify::new());
        let state_changed = Arc::new(Notify::new());
        let shutdown = CancellationToken::new();
        let (_net_tx, net_rx) = mpsc::channel(1);
        let settles = Arc::new(AtomicUsize::new(0));
        let state_notifies = Arc::new(AtomicUsize::new(0));
        let notify_counter = Arc::clone(&state_notifies);
        let state_watch = Arc::clone(&state_changed);
        let watcher = tokio::spawn(async move {
            loop {
                state_watch.notified().await;
                notify_counter.fetch_add(1, Ordering::SeqCst);
            }
        });
        let settles_c = Arc::clone(&settles);
        let handle = tokio::spawn(run_controller_loop(
            Arc::clone(&trigger),
            net_rx,
            Arc::clone(&state_changed),
            shutdown.clone(),
            LAN_PROBE_DEADLINE,
            || async { Ok(ProbeOutcome::NeedsSettle) },
            move || {
                let n = settles_c.fetch_add(1, Ordering::SeqCst);
                async move {
                    Ok(if n == 0 {
                        SettleOutcome::Reprobing
                    } else {
                        SettleOutcome::Unchanged
                    })
                }
            },
        ));

        tokio::task::yield_now().await;
        tokio::time::advance(LAN_PROBE_DEADLINE).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert_eq!(settles.load(Ordering::SeqCst), 1);
        assert_eq!(state_notifies.load(Ordering::SeqCst), 1);

        // `Reprobing` armed one fresh 10 s settle deadline.
        tokio::time::advance(Duration::from_secs(9)).await;
        tokio::task::yield_now().await;
        assert_eq!(settles.load(Ordering::SeqCst), 1);

        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert_eq!(settles.load(Ordering::SeqCst), 2);
        // `Unchanged` does not trigger a redundant state notification.
        assert_eq!(state_notifies.load(Ordering::SeqCst), 1);

        // Idle again: advancing an hour does zero work.
        tokio::time::advance(Duration::from_secs(3600)).await;
        tokio::task::yield_now().await;
        assert_eq!(settles.load(Ordering::SeqCst), 2);

        shutdown.cancel();
        handle.await.unwrap();
        watcher.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn single_peer_route_change_with_two_probing_peers_settles_without_looping() {
        let (_, hub_key) = key_b64(1);
        let (_, own_key) = key_b64(2);
        let (peer_a_b64, peer_a_key) = key_b64(10);
        let (_, peer_b_key) = key_b64(11);
        let desired = validate_order(&WireGuardLanPeers {
            lan_ip: None,
            listen_port: Some(51820),
            lan_peers: vec![
                lan_peer("beast", 10, "192.168.6.20:51820", "10.44.0.10/32"),
                lan_peer("shark", 11, "192.168.6.40:51820", "10.44.0.11/32"),
            ],
        })
        .unwrap();

        let route_a1 = route(4, Some("192.168.1.180"));
        let route_a2 = route(7, Some("172.20.10.3"));
        let route_b = route(4, Some("192.168.1.180"));

        struct SimState {
            live: Vec<LiveLanPeer>,
            probing_routes: BTreeMap<String, EndpointRoute>,
            recorded_routes: BTreeMap<String, EndpointRoute>,
            installed_routes: BTreeSet<Ipv4Addr>,
            current_routes: BTreeMap<[u8; 32], Option<EndpointRoute>>,
            probes: usize,
            settles: usize,
        }

        let sim = Arc::new(std::sync::Mutex::new(SimState {
            live: Vec::new(),
            probing_routes: BTreeMap::new(),
            recorded_routes: BTreeMap::new(),
            installed_routes: BTreeSet::new(),
            current_routes: BTreeMap::from([
                (peer_a_key, Some(route_a1.clone())),
                (peer_b_key, Some(route_b.clone())),
            ]),
            probes: 0,
            settles: 0,
        }));

        let apply_plan = |st: &mut SimState, plan: MacLanPlan| -> bool {
            let new_live: Vec<LiveLanPeer> = plan
                .peers
                .iter()
                .map(|p| LiveLanPeer {
                    public_key: p.public_key,
                    endpoint: Some(p.endpoint),
                    promoted_ip: p.allowed_ip,
                    time_since_last_handshake: None,
                    probe_started_at: Duration::ZERO,
                    last_handshake_monotonic: None,
                })
                .collect();
            let changed = new_live != st.live
                || !plan.reset_keys.is_empty()
                || !plan.add_routes.is_empty()
                || !plan.remove_routes.is_empty();
            st.live = new_live;
            for ip in &plan.remove_routes {
                st.installed_routes.remove(ip);
            }
            for ip in &plan.add_routes {
                st.installed_routes.insert(*ip);
            }
            st.recorded_routes = plan.routes;
            st.probing_routes = plan.probing_routes;
            changed
        };

        let trigger = Arc::new(Notify::new());
        let state_changed = Arc::new(Notify::new());
        let shutdown = CancellationToken::new();
        let (_net_tx, net_rx) = mpsc::channel(1);
        let state_notifies = Arc::new(AtomicUsize::new(0));

        let notify_counter = Arc::clone(&state_notifies);
        let state_watch = Arc::clone(&state_changed);
        let watcher = tokio::spawn(async move {
            loop {
                state_watch.notified().await;
                notify_counter.fetch_add(1, Ordering::SeqCst);
            }
        });

        let sim_probe = Arc::clone(&sim);
        let desired_probe = desired.clone();
        let static_keys = BTreeSet::from([hub_key]);
        let static_probe = static_keys.clone();

        let sim_settle = Arc::clone(&sim);
        let desired_settle = desired;
        let static_settle = static_keys;

        let handle = tokio::spawn(run_controller_loop(
            Arc::clone(&trigger),
            net_rx,
            Arc::clone(&state_changed),
            shutdown.clone(),
            LAN_PROBE_DEADLINE,
            move || {
                let sim = Arc::clone(&sim_probe);
                let desired = desired_probe.clone();
                let static_keys = static_probe.clone();
                async move {
                    let mut st = sim.lock().unwrap();
                    st.probes += 1;
                    let plan = plan_lan_peers(
                        &PlanInput {
                            desired: &desired,
                            static_keys: &static_keys,
                            own_public_key: Some(own_key),
                            live: &st.live,
                            installed_lan_routes: &st.installed_routes,
                            recorded_routes: &st.recorded_routes,
                            probing_routes: &st.probing_routes,
                            current_routes: &st.current_routes,
                        },
                        LanPhase::Probe,
                    );
                    let outcome = plan.outcome;
                    apply_plan(&mut st, plan);
                    Ok(outcome)
                }
            },
            move || {
                let sim = Arc::clone(&sim_settle);
                let desired = desired_settle.clone();
                let static_keys = static_settle.clone();
                async move {
                    let mut st = sim.lock().unwrap();
                    st.settles += 1;
                    let plan = plan_lan_peers(
                        &PlanInput {
                            desired: &desired,
                            static_keys: &static_keys,
                            own_public_key: Some(own_key),
                            live: &st.live,
                            installed_lan_routes: &st.installed_routes,
                            recorded_routes: &st.recorded_routes,
                            probing_routes: &st.probing_routes,
                            current_routes: &st.current_routes,
                        },
                        LanPhase::Settle,
                    );
                    let reprobing = plan.outcome == ProbeOutcome::NeedsSettle;
                    let changed = apply_plan(&mut st, plan);
                    Ok(if reprobing {
                        SettleOutcome::Reprobing
                    } else if changed {
                        SettleOutcome::Changed
                    } else {
                        SettleOutcome::Unchanged
                    })
                }
            },
        ));

        // Initial probe adds both A and B with their starting routes.
        tokio::task::yield_now().await;
        {
            let mut st = sim.lock().unwrap();
            assert_eq!(st.probes, 1);
            assert_eq!(st.live.len(), 2);
            assert_eq!(st.probing_routes.len(), 2);
            // Before the first settle, only A's route changes; B's route stays unchanged.
            st.current_routes.insert(peer_a_key, Some(route_a2.clone()));
        }

        // First settle: B (unchanged route, no handshake) is removed; A (changed route) re-probes.
        tokio::time::advance(LAN_PROBE_DEADLINE).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        {
            let st = sim.lock().unwrap();
            assert_eq!(st.settles, 1);
            assert_eq!(st.live.len(), 1);
            assert_eq!(st.live[0].public_key, peer_a_key);
            assert_eq!(st.probing_routes.get(&peer_a_b64), Some(&route_a2));
            assert_eq!(st.probing_routes.len(), 1);
        }
        assert_eq!(state_notifies.load(Ordering::SeqCst), 1);

        // Second settle on the now-stable network: A times out and is removed, and B (no live
        // probe record) is NOT re-probed.
        tokio::time::advance(LAN_PROBE_DEADLINE).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        {
            let st = sim.lock().unwrap();
            assert_eq!(st.settles, 2);
            assert!(st.live.is_empty(), "both unreachable peers must be removed");
            assert!(st.probing_routes.is_empty());
            assert!(st.installed_routes.is_empty());
        }
        assert_eq!(state_notifies.load(Ordering::SeqCst), 2);

        // Stable state: advancing an hour triggers zero further settles, probes, or notifications.
        tokio::time::advance(Duration::from_secs(3600)).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        {
            let st = sim.lock().unwrap();
            assert_eq!(st.probes, 1);
            assert_eq!(st.settles, 2);
            assert!(st.live.is_empty());
        }
        assert_eq!(state_notifies.load(Ordering::SeqCst), 2);

        shutdown.cancel();
        handle.await.unwrap();
        watcher.abort();
    }

    fn blank_state(node: &str, lan_addresses: Vec<Ipv4Addr>) -> NodeState {
        NodeState {
            apt_auto_upgrades_disabled: None,
            fleet_root_ca_sha256: None,
            reboot_required: false,
            kernel: None,
            time: None,
            dns: None,
            node: node.into(),
            observed_at: Utc::now(),
            roles: BTreeMap::new(),
            tools: BTreeMap::new(),
            tool_names: BTreeMap::new(),
            tool_updates: BTreeMap::new(),
            tool_updates_checked_at: None,
            settings: String::new(),
            reserved: BTreeMap::new(),
            apt_repositories: BTreeMap::new(),
            role_settings: None,
            runtimes: None,
            station: None,
            station_observation: None,
            pki: None,
            bridge_address: None,
            firewall: None,
            wireguard_peer: None,
            wireguard: None,
            broker: None,
            dns_resolution: None,
            instance_power: BTreeMap::new(),
            vm_observations: BTreeMap::new(),
            vm_templates: Vec::new(),
            lan_addresses,
            agent: None,
            boot_id: None,
            seq: 0,
        }
    }

    #[tokio::test]
    async fn state_publisher_publishes_network_change_while_full_scan_is_blocked_without_reverting()
    {
        let home_ip = Ipv4Addr::new(192, 168, 1, 180);
        let away_ip = Ipv4Addr::new(172, 20, 10, 3);
        let current_lan = Arc::new(std::sync::Mutex::new(vec![home_ip]));
        let published: Arc<std::sync::Mutex<Vec<NodeState>>> = Arc::default();

        let (full_tx, full_rx) = mpsc::channel::<()>(1);
        let network_changed = Arc::new(Notify::new());
        let shutdown = CancellationToken::new();

        // Gate for blocking the second full scan while it holds stale `home_ip`.
        let scan_count = Arc::new(AtomicUsize::new(0));
        let scan2_started = Arc::new(Notify::new());
        let scan2_release = Arc::new(Notify::new());
        let published_notify = Arc::new(Notify::new());

        let pub_handle = tokio::spawn({
            let current_lan_scan = Arc::clone(&current_lan);
            let current_lan_refresh = Arc::clone(&current_lan);
            let current_lan_base = Arc::clone(&current_lan);
            let published_sink = Arc::clone(&published);
            let published_notify = Arc::clone(&published_notify);
            let scan_count = Arc::clone(&scan_count);
            let scan2_started = Arc::clone(&scan2_started);
            let scan2_release = Arc::clone(&scan2_release);
            let network_changed = Arc::clone(&network_changed);
            let shutdown = shutdown.clone();
            async move {
                StatePublisher {
                    boot_id: Uuid::new_v4(),
                    full_observe: move || {
                        let n = scan_count.fetch_add(1, Ordering::SeqCst);
                        let lan_snapshot = current_lan_scan.lock().unwrap().clone();
                        let started = Arc::clone(&scan2_started);
                        let release = Arc::clone(&scan2_release);
                        async move {
                            let mut s = blank_state("nick", lan_snapshot);
                            s.tools.insert(
                                "brew".into(),
                                BTreeMap::from([("git".into(), format!("2.48.{n}"))]),
                            );
                            if n == 1 {
                                // Simulate a slow package-manager scan started BEFORE roaming.
                                started.notify_one();
                                release.notified().await;
                            }
                            Some(s)
                        }
                    },
                    refresh_network: move |mut report: NodeState| {
                        let lan = current_lan_refresh.lock().unwrap().clone();
                        async move {
                            report.lan_addresses = lan;
                            report
                        }
                    },
                    fast_baseline: move || {
                        blank_state("nick", current_lan_base.lock().unwrap().clone())
                    },
                    publish: move |report: NodeState| {
                        let sink = Arc::clone(&published_sink);
                        let notify = Arc::clone(&published_notify);
                        async move {
                            sink.lock().unwrap().push(report);
                            notify.notify_one();
                        }
                    },
                }
                .run(full_rx, network_changed, shutdown)
                .await;
            }
        });

        // 1. Initial full scan completes with `home_ip`.
        full_tx.send(()).await.unwrap();
        published_notify.notified().await;
        {
            let got = published.lock().unwrap();
            assert_eq!(got.len(), 1);
            assert_eq!(got[0].seq, 1);
            assert_eq!(got[0].lan_addresses, vec![home_ip]);
            assert_eq!(got[0].tools["brew"]["git"], "2.48.0");
        }

        // 2. Second full scan starts (capturing stale `home_ip`) and blocks on slow `brew` scan.
        full_tx.send(()).await.unwrap();
        scan2_started.notified().await;

        // 3. While full scan 2 is BLOCKED, nick leaves home -> network_changed publishes `away_ip`
        // straight away with cached tools preserved!
        *current_lan.lock().unwrap() = vec![away_ip];
        network_changed.notify_one();
        tokio::time::timeout(Duration::from_secs(2), published_notify.notified())
            .await
            .expect("network_changed must publish without waiting for blocked full scan");
        {
            let got = published.lock().unwrap();
            assert_eq!(got.len(), 2);
            assert_eq!(got[1].seq, 2);
            assert_eq!(got[1].lan_addresses, vec![away_ip]);
            assert_eq!(got[1].tools["brew"]["git"], "2.48.0");
        }

        // 4. Release the blocked full scan (which captured stale `home_ip`): its publish must
        // refresh network fields again so `home_ip` NEVER comes back.
        scan2_release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), published_notify.notified())
            .await
            .expect("released full scan publishes");
        {
            let got = published.lock().unwrap();
            assert_eq!(got.len(), 3);
            assert_eq!(got[2].seq, 3);
            assert_eq!(
                got[2].lan_addresses,
                vec![away_ip],
                "slow full scan must never restore old lan_addresses"
            );
            assert_eq!(got[2].tools["brew"]["git"], "2.48.1");
        }

        shutdown.cancel();
        pub_handle.await.unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn darwin_pf_route_rtm_get_and_dynamic_store_work_on_real_macos() {
        // Null CF pointers must return `None` without calling `CFRelease(NULL)`.
        assert!(darwin::cf_null_check_is_none());

        // Loopback always has an active route on macOS without requiring root.
        let lo_route = lookup_endpoint_route(IpAddr::V4(Ipv4Addr::LOCALHOST), None)
            .expect("PF_ROUTE RTM_GET to 127.0.0.1 succeeded")
            .expect("127.0.0.1 has a route");
        assert!(lo_route.out_interface > 0);
        assert_eq!(lo_route.source_ip, Some(IpAddr::V4(Ipv4Addr::LOCALHOST)));

        // Ignoring the returned interface filters it out.
        let filtered = lookup_endpoint_route(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Some(lo_route.out_interface),
        )
        .expect("PF_ROUTE RTM_GET with ignore_ifindex succeeded");
        assert_eq!(filtered, None);

        // `getifaddrs` LAN IPv4 enumeration excludes loopback and utun addresses.
        let addrs = current_lan_addresses();
        assert!(!addrs.contains(&Ipv4Addr::LOCALHOST));

        // `SCDynamicStore` monitor starts and stops cleanly on Drop without root.
        let (tx, _rx) = mpsc::channel(1);
        let monitor = NetworkMonitor::start(tx).expect("SCDynamicStore monitor starts on macOS");
        drop(monitor);
    }
}
