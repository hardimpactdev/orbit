//! Recorded LAN addresses and the private /24 shared by two Nodes.

use std::net::{IpAddr, Ipv4Addr};

use crate::api::{ApiError, ApiResult};

/// Resolved peer transport address between two Orbit Nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerAddress {
    /// Target IP address on the peer Node (private LAN IPv4 or WireGuard IP).
    pub ip: IpAddr,
    /// True when the address uses the private LAN rather than WireGuard.
    pub is_lan: bool,
}

/// Parses a private IPv4 host address usable by the LAN service network.
pub fn private_host(address: &str) -> Option<Ipv4Addr> {
    address
        .parse()
        .ok()
        .filter(|ip: &Ipv4Addr| ip.is_private() && !matches!(ip.octets()[3], 0 | 255))
}

pub fn validate(address: Option<&str>) -> ApiResult<Option<Ipv4Addr>> {
    address
        .map(|address| {
            private_host(address)
                .ok_or_else(|| ApiError::validation("lan_ip", "Enter a private IPv4 host address."))
        })
        .transpose()
}

/// Returns the serving address when both Nodes record private addresses in one /24.
pub fn peer(consumer: Option<&str>, server: Option<&str>) -> Option<Ipv4Addr> {
    let a = private_host(consumer?)?;
    let b = private_host(server?)?;
    (a.octets()[..3] == b.octets()[..3]).then_some(b)
}

/// Resolves the transport address Node A should use to reach Node B:
/// prefers B's private LAN IP when both Nodes are in the same Orbit Cluster (both recording valid
/// private LAN host addresses) or share a `/24` private LAN (when not in different Clusters), and
/// falls back to B's WireGuard IP.
pub fn peer_host(
    a_cluster: Option<i64>,
    a_lan: Option<&str>,
    b_cluster: Option<i64>,
    b_lan: Option<&str>,
    b_wg: Option<&str>,
) -> Option<PeerAddress> {
    let different_clusters = a_cluster.is_some() && b_cluster.is_some() && a_cluster != b_cluster;
    if !different_clusters {
        let lan_ip = if a_cluster.is_some() && a_cluster == b_cluster {
            a_lan
                .and_then(private_host)
                .and_then(|_| b_lan.and_then(private_host))
        } else {
            peer(a_lan, b_lan)
        };
        if let Some(ip) = lan_ip {
            return Some(PeerAddress {
                ip: IpAddr::V4(ip),
                is_lan: true,
            });
        }
    }
    let wg = b_wg
        .and_then(|raw| raw.trim().parse::<IpAddr>().ok())
        .map(|ip| ip.to_canonical())
        .filter(|ip| !ip.is_unspecified() && !ip.is_multicast() && !ip.is_loopback())?;
    Some(PeerAddress {
        ip: wg,
        is_lan: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peers_require_private_host_addresses_in_the_same_24() {
        for (consumer, server, matches) in [
            ("192.168.6.10", "192.168.6.40", true),
            ("192.168.7.10", "192.168.6.40", false),
            ("203.0.113.10", "203.0.113.40", false),
            ("192.168.6.10", "192.168.6.255", false),
        ] {
            assert_eq!(peer(Some(consumer), Some(server)).is_some(), matches);
        }
        assert!(peer(None, Some("192.168.6.40")).is_none());
    }

    #[test]
    fn peer_host_prefers_same_cluster_or_same_24_lan_and_falls_back_to_wireguard() {
        // Same cluster, same /24 -> LAN
        assert_eq!(
            peer_host(
                Some(1),
                Some("192.168.6.10"),
                Some(1),
                Some("192.168.6.40"),
                Some("10.44.0.40"),
            ),
            Some(PeerAddress {
                ip: "192.168.6.40".parse().unwrap(),
                is_lan: true,
            })
        );
        // Same cluster, different /24 private LAN (e.g., cluster /16 vSwitch) -> LAN
        assert_eq!(
            peer_host(
                Some(1),
                Some("10.0.1.10"),
                Some(1),
                Some("10.0.2.40"),
                Some("10.44.0.40"),
            ),
            Some(PeerAddress {
                ip: "10.0.2.40".parse().unwrap(),
                is_lan: true,
            })
        );
        // Different clusters even with matching /24 RFC1918 -> WireGuard
        assert_eq!(
            peer_host(
                Some(1),
                Some("192.168.6.10"),
                Some(2),
                Some("192.168.6.40"),
                Some("10.44.0.40"),
            ),
            Some(PeerAddress {
                ip: "10.44.0.40".parse().unwrap(),
                is_lan: false,
            })
        );
        // Unclustered, same /24 -> LAN
        assert_eq!(
            peer_host(
                None,
                Some("192.168.6.10"),
                None,
                Some("192.168.6.40"),
                Some("10.44.0.40"),
            ),
            Some(PeerAddress {
                ip: "192.168.6.40".parse().unwrap(),
                is_lan: true,
            })
        );
        // Unclustered, different /24 -> WireGuard
        assert_eq!(
            peer_host(
                None,
                Some("192.168.7.10"),
                None,
                Some("192.168.6.40"),
                Some("10.44.0.40"),
            ),
            Some(PeerAddress {
                ip: "10.44.0.40".parse().unwrap(),
                is_lan: false,
            })
        );
        // Missing LAN IP -> WireGuard
        assert_eq!(
            peer_host(
                Some(1),
                None,
                Some(1),
                Some("192.168.6.40"),
                Some("10.44.0.40")
            ),
            Some(PeerAddress {
                ip: "10.44.0.40".parse().unwrap(),
                is_lan: false,
            })
        );
        // Non-private LAN -> WireGuard
        assert_eq!(
            peer_host(
                Some(1),
                Some("203.0.113.10"),
                Some(1),
                Some("203.0.113.40"),
                Some("fd00::40"),
            ),
            Some(PeerAddress {
                ip: "fd00::40".parse().unwrap(),
                is_lan: false,
            })
        );
        // Neither usable -> None
        assert_eq!(peer_host(None, None, None, None, Some("127.0.0.1")), None);
        assert_eq!(peer_host(None, None, None, None, None), None);
    }
}
