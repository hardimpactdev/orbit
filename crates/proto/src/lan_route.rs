//! Platform-neutral endpoint route tracking for Cluster LAN WireGuard peers.
//!
//! Shared between the Linux Orbit Agent (`orbit-agent-vpn`) and the macOS Orbit Agent so both apply
//! the exact same rule when a host address or route changes: keep a promoted LAN peer untouched
//! while its LAN endpoint still resolves through the same output interface and preferred source,
//! and demote it immediately back to the hub if the route disappeared or moved.

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// One direct Cluster LAN WireGuard peer delivered to a Cluster member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanPeer {
    /// Peer node name.
    pub name: String,
    /// Peer WireGuard public key (standard base64).
    pub public_key: String,
    /// Peer LAN UDP endpoint (`<lan_ip>:<listen_port>`).
    pub endpoint: String,
    /// Peer WireGuard host route (`<wireguard_ip>/32`).
    pub allowed_ips: String,
}

/// Input parameters for [`crate::action::NODE_WIREGUARD_LAN_PEERS`], which leaves the hand-imported hub peer untouched.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireGuardLanPeers {
    /// The receiving node's recorded LAN address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_ip: Option<Ipv4Addr>,
    /// Fixed WireGuard UDP listen port for Cluster members with a recorded `lan_ip`, omitted when
    /// the node is not in a Cluster or has no `lan_ip`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen_port: Option<u16>,
    /// Present same-Cluster peers reachable over the LAN; empty clears any previous LAN peers.
    #[serde(default)]
    pub lan_peers: Vec<LanPeer>,
}

/// The host route chosen by the OS routing table to reach a Cluster LAN peer's UDP endpoint
/// (`RTM_GETROUTE` / `ip route get <lan_ip>` on Linux, routing-table lookup on macOS).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointRoute {
    /// Output interface index selected by the OS for packets to the LAN endpoint.
    pub out_interface: u32,
    /// Preferred source IP selected by the OS for packets to the LAN endpoint, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_ip: Option<IpAddr>,
}

/// Decision for an already-promoted Cluster LAN WireGuard peer when the host's routes or
/// addresses change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromotedRouteAction {
    /// Endpoint route is still present with the same output interface and preferred source: keep
    /// the peer's `/32` route untouched.
    Keep,
    /// Endpoint route disappeared, or its output interface or preferred source changed: demote the
    /// peer immediately to empty `AllowedIPs` (falling back to the hub) and re-probe it.
    Demote,
}

/// Given the endpoint route recorded when a LAN peer was promoted (`recorded`) and the current OS
/// route lookup for that endpoint (`current`), decides whether to keep the promoted `/32` route or
/// demote the peer immediately back to the hub for re-probing.
#[must_use]
pub fn decide_promoted_peer_route(
    recorded: Option<&EndpointRoute>,
    current: Option<&EndpointRoute>,
) -> PromotedRouteAction {
    match (recorded, current) {
        (_, None) => PromotedRouteAction::Demote,
        (Some(before), Some(after)) if before == after => PromotedRouteAction::Keep,
        (Some(_), Some(_)) => PromotedRouteAction::Demote,
        (None, Some(_)) => PromotedRouteAction::Keep,
    }
}

/// Time allowed for a Cluster LAN peer to complete a WireGuard probe before removal.
pub const LAN_PROBE_DEADLINE: Duration = Duration::from_secs(10);

/// WireGuard session lifetime (`REJECT_AFTER_TIME`): a peer keeping its tunnel alive renews its
/// handshake roughly every two minutes, so a handshake older than 180 s means no live session.
pub const HANDSHAKE_LIFETIME: Duration = Duration::from_secs(180);

/// Whether a WireGuard handshake age still represents a live session.
#[must_use]
pub fn handshake_fresh(age: Option<Duration>) -> bool {
    age.is_some_and(|age| age <= HANDSHAKE_LIFETIME)
}

/// Phase of Cluster LAN peer path selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanPhase {
    /// Add LAN peers with empty `AllowedIPs` and `PersistentKeepalive = 25` so WireGuard initiates
    /// a handshake without carrying traffic yet; preserve already-promoted LAN peers whose endpoint
    /// still matches and whose handshake is fresh.
    Probe,
    /// Check a probe after a handshake. An unconfirmed probe keeps its original deadline.
    Confirm,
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

/// Result of applying a one-shot settle pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettleOutcome {
    /// No peer changed.
    Unchanged,
    /// Peer changes are ready to publish.
    Changed,
    /// A route changed during probing and a new probe needs its own deadline.
    Reprobing,
}

/// Route pinned for a promoted peer or for an in-flight probe.
/// Promoted entries retain the original flat Linux route file format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanRouteRecord {
    #[serde(flatten)]
    pub route: EndpointRoute,
    /// Original initiation time in the same clock as the live handshake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_started_at: Option<Duration>,
}

/// Live session compared with the desired endpoint and host route by the platform.
#[derive(Debug, Clone, Copy)]
pub struct LanSession {
    pub endpoint_matches: bool,
    pub promoted: bool,
    /// Session age reported by WireGuard, independent of probe timing.
    pub handshake_age: Option<Duration>,
    /// Completion timestamp on the probe clock, when observed.
    pub last_handshake: Option<Duration>,
}

/// Desired state of one dynamic peer. Static peers are excluded by the adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanDecision {
    /// Keep or install the direct host route.
    Direct,
    /// Empty allowed IPs. Reset discards the old session before adding the peer.
    Probe { reset: bool, started_at: Duration },
    /// Withdraw the peer, including keepalives.
    Remove,
}

/// Decide one peer's path using timestamps from a single clock.
#[must_use]
pub fn decide_lan_peer(
    phase: LanPhase,
    now: Duration,
    required_source: Option<Ipv4Addr>,
    live: Option<LanSession>,
    recorded: Option<&LanRouteRecord>,
    current: Option<&EndpointRoute>,
) -> LanDecision {
    if let Some(ip) = required_source
        && current.and_then(|route| route.source_ip) != Some(IpAddr::V4(ip))
    {
        return LanDecision::Remove;
    }
    let fresh = live.filter(|p| p.endpoint_matches && handshake_fresh(p.handshake_age));
    // The kernel can promote before the record is replaced. In that case the
    // original probe pin still identifies the route that proved reachability.
    let baseline = recorded.map(|r| &r.route);
    if fresh.is_some_and(|p| p.promoted)
        && decide_promoted_peer_route(baseline, current) == PromotedRouteAction::Keep
    {
        return LanDecision::Direct;
    }

    let probe = recorded.filter(|r| r.probe_started_at.is_some());
    let unchanged_start = probe
        .filter(|r| Some(&r.route) == current)
        .and_then(|r| r.probe_started_at);
    if matches!(phase, LanPhase::Confirm | LanPhase::Settle)
        && let (Some(at), Some(start)) = (fresh.and_then(|p| p.last_handshake), unchanged_start)
        && at >= start
    {
        return LanDecision::Direct;
    }
    if phase == LanPhase::Settle {
        // Only a live probe that moved to another route gets another window.
        if live.is_none() || probe.is_none() || current.is_none() || unchanged_start.is_some() {
            return LanDecision::Remove;
        }
    }
    if let Some(started_at) = unchanged_start
        && live.is_some_and(|p| p.endpoint_matches && !p.promoted)
    {
        return LanDecision::Probe {
            reset: false,
            started_at,
        };
    }
    LanDecision::Probe {
        reset: live.is_some(),
        started_at: now,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_peers_order_lan_ip_is_optional() {
        let old = serde_json::json!({"lan_peers": []});
        let order: WireGuardLanPeers = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(order.lan_ip, None);
        assert_eq!(serde_json::to_value(order).unwrap(), old);

        let new = serde_json::json!({"lan_ip": "192.168.6.50", "lan_peers": []});
        let order: WireGuardLanPeers = serde_json::from_value(new.clone()).unwrap();
        assert_eq!(order.lan_ip, Some(Ipv4Addr::new(192, 168, 6, 50)));
        assert_eq!(serde_json::to_value(order).unwrap(), new);
    }

    fn route(oif: u32, src: Option<&str>) -> EndpointRoute {
        EndpointRoute {
            out_interface: oif,
            source_ip: src.map(|ip| ip.parse().unwrap()),
        }
    }

    #[test]
    fn keeps_when_route_unchanged_and_demotes_on_loss_or_change() {
        let lan = route(2, Some("192.168.6.10"));
        assert_eq!(
            decide_promoted_peer_route(Some(&lan), Some(&lan)),
            PromotedRouteAction::Keep
        );
        // Withdrawn route -> demote immediately.
        assert_eq!(
            decide_promoted_peer_route(Some(&lan), None),
            PromotedRouteAction::Demote
        );
        // Output interface changed -> demote.
        assert_eq!(
            decide_promoted_peer_route(Some(&lan), Some(&route(3, Some("192.168.6.10")))),
            PromotedRouteAction::Demote
        );
        // Preferred source IP changed -> demote.
        assert_eq!(
            decide_promoted_peer_route(Some(&lan), Some(&route(2, Some("192.168.6.99")))),
            PromotedRouteAction::Demote
        );
        // Preferred source disappeared -> demote.
        assert_eq!(
            decide_promoted_peer_route(Some(&lan), Some(&route(2, None))),
            PromotedRouteAction::Demote
        );
        // No baseline recorded yet: keep while a route exists, demote if gone.
        assert_eq!(
            decide_promoted_peer_route(None, Some(&lan)),
            PromotedRouteAction::Keep
        );
        assert_eq!(
            decide_promoted_peer_route(None, None),
            PromotedRouteAction::Demote
        );
    }

    fn decide(phase: LanPhase, at: u64, start: u64, interface: u32) -> LanDecision {
        decide_lan_peer(
            phase,
            Duration::from_secs(30),
            None,
            Some(LanSession {
                endpoint_matches: true,
                promoted: false,
                handshake_age: Some(Duration::from_secs(30 - at)),
                last_handshake: Some(Duration::from_secs(at)),
            }),
            Some(&LanRouteRecord {
                route: route(2, None),
                probe_started_at: Some(Duration::from_secs(start)),
            }),
            Some(&route(interface, None)),
        )
    }

    #[test]
    fn confirmed_probe_promotes() {
        assert_eq!(decide(LanPhase::Confirm, 21, 20, 2), LanDecision::Direct);
        assert_eq!(
            decide(LanPhase::Confirm, 19, 20, 2),
            LanDecision::Probe {
                reset: false,
                started_at: Duration::from_secs(20),
            }
        );
    }

    #[test]
    fn confirmed_probe_with_changed_route_does_not_promote() {
        assert_eq!(
            decide(LanPhase::Confirm, 21, 20, 3),
            LanDecision::Probe {
                reset: true,
                started_at: Duration::from_secs(30),
            }
        );
    }

    #[test]
    fn lan_core_pre_roam_handshake_never_promotes() {
        assert_eq!(decide(LanPhase::Settle, 19, 20, 2), LanDecision::Remove);
        assert_eq!(decide(LanPhase::Settle, 21, 20, 2), LanDecision::Direct);
    }

    #[test]
    fn lan_core_probe_route_change_resets_peer() {
        for phase in [LanPhase::Probe, LanPhase::Confirm, LanPhase::Settle] {
            assert_eq!(
                decide(phase, 15, 10, 3),
                LanDecision::Probe {
                    reset: true,
                    started_at: Duration::from_secs(30)
                }
            );
        }
    }

    #[test]
    fn lan_core_handshake_after_original_probe_start_promotes() {
        // One side completes at initiation, the other just after. Both precede the follow-up.
        for start in [4, 5] {
            assert_eq!(
                decide(LanPhase::Probe, 5, start, 2),
                LanDecision::Probe {
                    reset: false,
                    started_at: Duration::from_secs(start)
                }
            );
            assert_eq!(decide(LanPhase::Settle, 5, start, 2), LanDecision::Direct);
        }
    }

    #[test]
    fn lan_core_source_endpoint_and_expiry_gate_direct_routes() {
        let current = route(2, Some("192.168.6.10"));
        let session = LanSession {
            endpoint_matches: true,
            promoted: true,
            handshake_age: Some(Duration::from_secs(1)),
            last_handshake: Some(Duration::from_secs(1)),
        };
        for phase in [LanPhase::Probe, LanPhase::Confirm, LanPhase::Settle] {
            let check = |ip, age: u64| {
                decide_lan_peer(
                    phase,
                    Duration::from_secs(age + 1),
                    Some(Ipv4Addr::new(192, 168, 6, ip)),
                    Some(LanSession {
                        handshake_age: Some(Duration::from_secs(age)),
                        ..session
                    }),
                    None,
                    Some(&current),
                )
            };
            assert_eq!(check(11, 1), LanDecision::Remove);
            assert_eq!(check(10, 180), LanDecision::Direct);
            assert_ne!(check(10, 181), LanDecision::Direct);
        }
        let pin = LanRouteRecord {
            route: current.clone(),
            probe_started_at: Some(Duration::ZERO),
        };
        let probing = LanSession {
            promoted: false,
            ..session
        };
        for invalid in [
            LanSession {
                endpoint_matches: false,
                ..probing
            },
            LanSession {
                handshake_age: None,
                ..probing
            },
            LanSession {
                last_handshake: None,
                ..probing
            },
        ] {
            let check = |phase| {
                decide_lan_peer(
                    phase,
                    Duration::from_secs(2),
                    None,
                    Some(invalid),
                    Some(&pin),
                    Some(&current),
                )
            };
            assert_ne!(check(LanPhase::Confirm), LanDecision::Direct);
            assert_eq!(check(LanPhase::Settle), LanDecision::Remove);
        }
    }
}
