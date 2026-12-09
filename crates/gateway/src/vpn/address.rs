//! The hub's IPv4 address and the subnet shared with its WireGuard peers.

use std::{fmt, net::Ipv4Addr, str::FromStr};

use ipnet::Ipv4Net;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HubAddress {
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
