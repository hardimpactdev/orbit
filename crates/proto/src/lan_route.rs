//! Platform-neutral endpoint route tracking for Cluster LAN WireGuard peers.
//!
//! Shared between the Linux Technician (`orbit-agent-vpn`) and the macOS Technician so both apply
//! the exact same rule when a host address or route changes: keep a promoted LAN peer untouched
//! while its LAN endpoint still resolves through the same output interface and preferred source,
//! and demote it immediately back to the hub if the route disappeared or moved.

use std::net::{IpAddr, Ipv4Addr};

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
}
