//! The hub's IPv4 address and the subnet shared with its WireGuard peers.

use std::{fmt, net::Ipv4Addr, str::FromStr};

use ipnet::Ipv4Net;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HubAddress {
    pub address: Ipv4Addr,
    pub subnet: Ipv4Net,
}

impl FromStr for HubAddress {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, ()> {
        let interface = value.parse::<Ipv4Net>().map_err(|_| ())?;
        let subnet = interface.trunc();
        let address = interface.addr();
        if !(8..=30).contains(&subnet.prefix_len())
            || address == subnet.network()
            || address == subnet.broadcast()
        {
            return Err(());
        }
        Ok(Self { address, subnet })
    }
}

impl fmt::Display for HubAddress {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "{}/{}", self.address, self.subnet.prefix_len())
    }
}

impl HubAddress {
    pub(super) fn peer(self, address: Ipv4Addr) -> bool {
        self.subnet.contains(&address)
            && address != self.address
            && address != self.subnet.network()
            && address != self.subnet.broadcast()
    }
}

/// `host:port`: a hostname, an IPv4 address or a bracketed IPv6 address, and a port of 1 to 65535.
pub(crate) fn valid_endpoint(endpoint: &str) -> bool {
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

#[cfg(test)]
mod tests {
    use super::valid_endpoint;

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
