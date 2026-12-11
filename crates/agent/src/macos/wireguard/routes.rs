//! CIDRs and the `AllowedIPs` longest-prefix-match table that picks a peer for each outgoing packet.

use std::fmt;
use std::net::IpAddr;
use std::str::FromStr;

/// An IPv4 or IPv6 network. The address holds no host bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Cidr {
    pub addr: IpAddr,
    pub prefix: u8,
}

impl Cidr {
    pub fn new(addr: IpAddr, prefix: u8) -> Result<Self, String> {
        let max = max_prefix(addr);
        if prefix > max {
            return Err(format!("prefix /{prefix} is longer than /{max}"));
        }
        Ok(Self {
            addr: mask(addr, prefix),
            prefix,
        })
    }

    pub fn is_ipv4(&self) -> bool {
        self.addr.is_ipv4()
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        self.addr.is_ipv4() == ip.is_ipv4() && mask(ip, self.prefix) == self.addr
    }

    /// A default route (`0.0.0.0/0`, `::/0`) as the two halves `wg-quick` installs, so the host's own default
    /// route stays in place and returns when the tunnel goes.
    pub fn split_default(self) -> Vec<Self> {
        if self.prefix != 0 {
            return vec![self];
        }
        let upper = match self.addr {
            IpAddr::V4(_) => IpAddr::from([128, 0, 0, 0]),
            IpAddr::V6(_) => IpAddr::from([0x8000, 0, 0, 0, 0, 0, 0, 0]),
        };
        vec![
            Self {
                addr: self.addr,
                prefix: 1,
            },
            Self {
                addr: upper,
                prefix: 1,
            },
        ]
    }
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

impl FromStr for Cidr {
    type Err = String;

    /// `addr/prefix`, or a bare address as a host network.
    fn from_str(s: &str) -> Result<Self, String> {
        let (ip, prefix) = match s.split_once('/') {
            Some((ip, prefix)) => (ip, Some(prefix)),
            None => (s, None),
        };
        let addr: IpAddr = ip
            .parse()
            .map_err(|_| format!("{s:?} is not an IP network"))?;
        let prefix = match prefix {
            Some(p) => p
                .parse::<u8>()
                .map_err(|_| format!("{s:?} has an invalid prefix"))?,
            None => max_prefix(addr),
        };
        Self::new(addr, prefix).map_err(|e| format!("{s:?}: {e}"))
    }
}

fn max_prefix(addr: IpAddr) -> u8 {
    if addr.is_ipv4() { 32 } else { 128 }
}

fn mask(addr: IpAddr, prefix: u8) -> IpAddr {
    match addr {
        IpAddr::V4(v4) => {
            let bits = u32::from(v4);
            let m = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
            IpAddr::from((bits & m).to_be_bytes())
        }
        IpAddr::V6(v6) => {
            let bits = u128::from(v6);
            let m = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
            IpAddr::from((bits & m).to_be_bytes())
        }
    }
}

/// The peers' `AllowedIPs`: the most specific network that holds an address names its peer.
#[derive(Debug, Clone, Default)]
pub struct RouteTable {
    /// Longest prefix first, so the first match wins.
    entries: Vec<(Cidr, usize)>,
}

impl RouteTable {
    /// Builds the table from each peer's networks. As in WireGuard, a network that a later peer repeats belongs to
    /// that later peer.
    pub fn new<'a>(peers: impl IntoIterator<Item = &'a [Cidr]>) -> Self {
        let mut entries: Vec<(Cidr, usize)> = Vec::new();
        for (peer, cidrs) in peers.into_iter().enumerate() {
            for cidr in cidrs {
                if let Some(slot) = entries.iter_mut().find(|(c, _)| c == cidr) {
                    slot.1 = peer;
                } else {
                    entries.push((*cidr, peer));
                }
            }
        }
        entries.sort_by_key(|(cidr, _)| std::cmp::Reverse(cidr.prefix));
        Self { entries }
    }

    /// The peer whose `AllowedIPs` hold `ip` most specifically.
    pub fn lookup(&self, ip: IpAddr) -> Option<usize> {
        self.entries
            .iter()
            .find(|(cidr, _)| cidr.contains(ip))
            .map(|(_, peer)| *peer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cidrs(list: &[&str]) -> Vec<Cidr> {
        list.iter().map(|s| s.parse().unwrap()).collect()
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn parses_and_normalizes_networks() {
        let c: Cidr = "10.44.1.7/16".parse().unwrap();
        assert_eq!(c.to_string(), "10.44.0.0/16");
        assert_eq!("fd44::1".parse::<Cidr>().unwrap().prefix, 128);
        assert_eq!("10.0.0.1".parse::<Cidr>().unwrap().prefix, 32);
        assert_eq!(
            "fd44:1::5/48".parse::<Cidr>().unwrap().to_string(),
            "fd44:1::/48"
        );
        assert_eq!(
            "0.0.0.0/0".parse::<Cidr>().unwrap().to_string(),
            "0.0.0.0/0"
        );
        for bad in [
            "10.0.0.0/33",
            "::/129",
            "10.0.0/8",
            "nope",
            "10.0.0.0/x",
            "10.0.0.0/-1",
        ] {
            assert!(bad.parse::<Cidr>().is_err(), "accepted {bad}");
        }
    }

    #[test]
    fn matches_the_longest_prefix_for_ipv4() {
        let table = RouteTable::new([
            cidrs(&["0.0.0.0/0"]).as_slice(),
            cidrs(&["10.44.0.0/16"]).as_slice(),
            cidrs(&["10.44.5.0/24", "10.44.5.9/32"]).as_slice(),
            cidrs(&["10.44.5.9/32"]).as_slice(),
        ]);
        assert_eq!(
            table.lookup(ip("10.44.5.9")),
            Some(3),
            "the later peer owns a repeated network"
        );
        assert_eq!(table.lookup(ip("10.44.5.10")), Some(2));
        assert_eq!(table.lookup(ip("10.44.200.1")), Some(1));
        assert_eq!(table.lookup(ip("1.1.1.1")), Some(0));
        assert_eq!(
            table.lookup(ip("fd44::1")),
            None,
            "an IPv4 default never takes IPv6"
        );
    }

    #[test]
    fn matches_the_longest_prefix_for_ipv6() {
        let table = RouteTable::new([
            cidrs(&["::/0"]).as_slice(),
            cidrs(&["fd44::/64", "10.44.0.0/16"]).as_slice(),
            cidrs(&["fd44::8/125"]).as_slice(),
        ]);
        assert_eq!(table.lookup(ip("fd44::9")), Some(2));
        assert_eq!(table.lookup(ip("fd44::1")), Some(1));
        assert_eq!(table.lookup(ip("2001:db8::1")), Some(0));
        assert_eq!(table.lookup(ip("10.44.0.9")), Some(1));
        assert_eq!(table.lookup(ip("192.168.1.1")), None);
        assert_eq!(RouteTable::default().lookup(ip("10.0.0.1")), None);
    }

    #[test]
    fn splits_default_routes_into_halves() {
        let v4: Cidr = "0.0.0.0/0".parse().unwrap();
        assert_eq!(
            v4.split_default()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["0.0.0.0/1", "128.0.0.0/1"]
        );
        let v6: Cidr = "::/0".parse().unwrap();
        assert_eq!(
            v6.split_default()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["::/1", "8000::/1"]
        );
        let net: Cidr = "10.0.0.0/8".parse().unwrap();
        assert_eq!(net.split_default(), vec![net]);
    }
}
