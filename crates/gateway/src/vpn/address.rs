//! The VPN's IPv4 network and the next free peer address, as Orbit's `Ipv4Subnet` and `WireGuardAddressAllocator`.

use std::net::Ipv4Addr;
use std::str::FromStr;

/// A range of Orbit's default fleet network that no node gets (Orbit's `WireGuardAddressAllocator::ReservedRange`).
pub const RESERVED: &str = "10.44.0.128/25";

/// An IPv4 network with a prefix of 8 to 30 bits, written with its network address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Subnet {
    network: u32,
    prefix: u8,
}

impl Subnet {
    pub fn prefix(self) -> u8 {
        self.prefix
    }

    fn mask(self) -> u32 {
        u32::MAX << (32 - u32::from(self.prefix))
    }

    fn last(self) -> u32 {
        self.network | !self.mask()
    }

    pub fn contains(self, address: Ipv4Addr) -> bool {
        u32::from(address) & self.mask() == self.network
    }

    /// Inside the network and neither its network nor its broadcast address.
    pub fn usable(self, address: Ipv4Addr) -> bool {
        let a = u32::from(address);
        self.contains(address) && a != self.network && a != self.last()
    }

    /// Every usable address, lowest first.
    pub fn usable_addresses(self) -> impl Iterator<Item = Ipv4Addr> {
        (self.network + 1..self.last()).map(Ipv4Addr::from)
    }
}

impl FromStr for Subnet {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        let (address, prefix) = s.split_once('/').ok_or(())?;
        let address: Ipv4Addr = address.parse().map_err(|_| ())?;
        let prefix: u8 = prefix.parse().map_err(|_| ())?;
        if !(8..=30).contains(&prefix)
            || prefix.to_string().len() != s.len() - address.to_string().len() - 1
        {
            return Err(());
        }
        let subnet = Self {
            network: u32::from(address),
            prefix,
        };
        if subnet.network & subnet.mask() != subnet.network {
            return Err(());
        }
        Ok(subnet)
    }
}

impl std::fmt::Display for Subnet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", Ipv4Addr::from(self.network), self.prefix)
    }
}

/// The hub's address with the VPN prefix, such as `10.44.0.1/24`: the hub's own address and the VPN network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HubAddress {
    pub address: Ipv4Addr,
    pub subnet: Subnet,
}

impl FromStr for HubAddress {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        let (address, prefix) = s.split_once('/').ok_or(())?;
        let address: Ipv4Addr = address.parse().map_err(|_| ())?;
        let prefix: u8 = prefix.parse().map_err(|_| ())?;
        if !(8..=30).contains(&prefix) {
            return Err(());
        }
        let network = u32::from(address) & (u32::MAX << (32 - u32::from(prefix)));
        let subnet: Subnet = format!("{}/{prefix}", Ipv4Addr::from(network)).parse()?;
        if !subnet.usable(address) {
            return Err(());
        }
        Ok(Self { address, subnet })
    }
}

impl std::fmt::Display for HubAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.address, self.subnet.prefix())
    }
}

/// The lowest usable address of the hub's network that is not the hub's, not in [`RESERVED`] and not `used`. None when
/// the network is full (`vpn.peer_address_exhausted`).
pub fn next_free(hub: HubAddress, used: &[Ipv4Addr]) -> Option<Ipv4Addr> {
    let reserved: Subnet = RESERVED.parse().expect("a valid constant");
    hub.subnet
        .usable_addresses()
        .find(|a| *a != hub.address && !reserved.contains(*a) && !used.contains(a))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subnets_are_network_addresses_with_a_prefix_of_8_to_30() {
        let s: Subnet = "10.44.0.0/24".parse().unwrap();
        assert_eq!(s.to_string(), "10.44.0.0/24");
        assert!(s.usable("10.44.0.1".parse().unwrap()));
        assert!(!s.usable("10.44.0.0".parse().unwrap()));
        assert!(!s.usable("10.44.0.255".parse().unwrap()));
        assert!(!s.contains("10.44.1.1".parse().unwrap()));
        for bad in [
            "10.44.0.1/24",
            "10.44.0.0/7",
            "10.44.0.0/31",
            "10.44.0.0",
            "10.44.0.0/024",
            "x/24",
        ] {
            assert!(bad.parse::<Subnet>().is_err(), "{bad}");
        }
    }

    #[test]
    fn the_hub_address_names_its_network() {
        let h: HubAddress = "10.44.0.1/24".parse().unwrap();
        assert_eq!(h.subnet.to_string(), "10.44.0.0/24");
        assert_eq!(h.to_string(), "10.44.0.1/24");
        assert!("10.44.0.0/24".parse::<HubAddress>().is_err());
        assert!("10.44.0.255/24".parse::<HubAddress>().is_err());
    }

    #[test]
    fn peers_get_the_lowest_free_address_outside_the_reserved_range() {
        let hub: HubAddress = "10.44.0.1/24".parse().unwrap();
        let used: Vec<Ipv4Addr> = vec!["10.44.0.2".parse().unwrap()];
        assert_eq!(next_free(hub, &used), Some("10.44.0.3".parse().unwrap()));
        // 10.44.0.128/25 stays free for Orbit's task machines.
        let all: Vec<Ipv4Addr> = (2..=127).map(|i| Ipv4Addr::new(10, 44, 0, i)).collect();
        assert_eq!(next_free(hub, &all), None);
        // Another network has no reserved range.
        let other: HubAddress = "10.66.0.1/24".parse().unwrap();
        let all: Vec<Ipv4Addr> = (2..=127).map(|i| Ipv4Addr::new(10, 66, 0, i)).collect();
        assert_eq!(next_free(other, &all), Some("10.66.0.128".parse().unwrap()));
    }
}
