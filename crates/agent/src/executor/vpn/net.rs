//! Address and name checks the vpn actions share.

use std::{fmt, net::Ipv4Addr, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// An IPv4 address with its prefix length, such as `10.6.0.1/24`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    pub ip: Ipv4Addr,
    pub prefix: u8,
}

impl Cidr {
    /// Whether `ip` lies in this address's network.
    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        let mask = if self.prefix == 0 {
            0
        } else {
            u32::MAX << (32 - u32::from(self.prefix))
        };
        u32::from(self.ip) & mask == u32::from(ip) & mask
    }
}

impl FromStr for Cidr {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (ip, prefix) = value
            .split_once('/')
            .ok_or_else(|| format!("{value:?} is not an IPv4 address with a prefix"))?;
        let ip = ip
            .parse()
            .map_err(|_| format!("{value:?} is not an IPv4 address with a prefix"))?;
        let prefix: u8 = prefix
            .parse()
            .ok()
            .filter(|p| (1..=32).contains(p))
            .ok_or_else(|| format!("{value:?} has no prefix from 1 to 32"))?;
        Ok(Self { ip, prefix })
    }
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.ip, self.prefix)
    }
}

impl<'de> Deserialize<'de> for Cidr {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl Serialize for Cidr {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// A node name as a comment or log value: 1 to 63 of `[A-Za-z0-9._-]`.
pub fn valid_name(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// A DNS name Orbit routes or answers: lowercase labels of `[a-z0-9-]`, 1 to 63 bytes each, at most 253 in all, with
/// no leading or trailing dot. Orbit's `PeerDnsPolicy` and `DnsQuestion` normalize to this form.
pub fn valid_domain(name: &str) -> bool {
    (1..=253).contains(&name.len())
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// A Linux interface name: 1 to 15 bytes, none of `/`, whitespace or `:`.
pub fn valid_interface(name: &str) -> bool {
    (1..=15).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b'/' && b != b':')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cidrs_parse_and_contain() {
        let net: Cidr = "10.6.0.1/24".parse().unwrap();
        assert_eq!(net.to_string(), "10.6.0.1/24");
        assert!(net.contains("10.6.0.200".parse().unwrap()));
        assert!(!net.contains("10.6.1.2".parse().unwrap()));
        for bad in [
            "10.6.0.1",
            "10.6.0.1/0",
            "10.6.0.1/33",
            "fd00::1/64",
            "x/24",
        ] {
            assert!(bad.parse::<Cidr>().is_err(), "{bad}");
        }
    }

    #[test]
    fn domains_are_lowercase_labels() {
        for ok in ["orbit", "gateway.orbit", "app.example.com", "a-1.test"] {
            assert!(valid_domain(ok), "{ok}");
        }
        for bad in [
            "", ".", "Orbit", "a..b", "-a.test", "a.test.", "~test", "a b", "$HOME",
        ] {
            assert!(!valid_domain(bad), "{bad:?}");
        }
    }

    #[test]
    fn interfaces_fit_linux() {
        assert!(valid_interface("orbit"));
        assert!(valid_interface("orbit-omega"));
        assert!(!valid_interface("orbit-omega-dev-1"));
        assert!(!valid_interface("a/b"));
    }
}
