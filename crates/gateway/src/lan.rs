//! Recorded LAN addresses and the private /24 shared by two Nodes.

use std::net::Ipv4Addr;

use crate::api::{ApiError, ApiResult};

/// Parses a private IPv4 host address usable by the LAN service network.
pub(crate) fn private_host(address: &str) -> Option<Ipv4Addr> {
    address
        .parse()
        .ok()
        .filter(|ip: &Ipv4Addr| ip.is_private() && !matches!(ip.octets()[3], 0 | 255))
}

pub(crate) fn validate(address: Option<&str>) -> ApiResult<Option<Ipv4Addr>> {
    address
        .map(|address| {
            private_host(address)
                .ok_or_else(|| ApiError::validation("lan_ip", "Enter a private IPv4 host address."))
        })
        .transpose()
}

/// Returns the serving address when both Nodes record private addresses in one /24.
pub(crate) fn peer(consumer: Option<&str>, server: Option<&str>) -> Option<Ipv4Addr> {
    let a = private_host(consumer?)?;
    let b = private_host(server?)?;
    (a.octets()[..3] == b.octets()[..3]).then_some(b)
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
}
