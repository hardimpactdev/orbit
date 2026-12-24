//! Hosts accept WireGuard peers. Guests accept only their default gateway.
//!
//! The gateway is looked up when the service starts and again when a connection comes from
//! another address, at most once per [`RELOOKUP_AFTER`], so a changed lease is picked up without
//! polling and a stray peer cannot make the service run `route` for every connection.

use std::{
    net::IpAddr,
    sync::Mutex,
    time::{Duration, Instant},
};

/// The least time between two lookups that a stray peer can cause.
const RELOOKUP_AFTER: Duration = Duration::from_secs(10);

/// The peers the service accepts.
#[derive(Debug)]
pub enum PeerFilter {
    /// Host mode admits only fleet addresses.
    Host(ipnet::Ipv4Net),
    /// Exactly this address (`--gateway`, and tests).
    Only(IpAddr),
    /// The current default gateway.
    DefaultGateway(Mutex<Lookup>),
}

/// The last gateway lookup.
#[derive(Debug, Default)]
pub struct Lookup {
    gateway: Option<IpAddr>,
    at: Option<Instant>,
}

pub(crate) fn host_address(net: ipnet::Ipv4Net, ip: std::net::Ipv4Addr) -> bool {
    net.contains(&ip)
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_broadcast()
        && (net.prefix_len() >= 31 || (ip != net.network() && ip != net.broadcast()))
}

impl PeerFilter {
    /// A filter on the default gateway, looked up now. Blocking.
    #[must_use]
    pub fn default_gateway() -> Self {
        let gateway = match default_gateway() {
            Ok(gateway) => Some(gateway),
            Err(error) => {
                crate::log!("remote-control: no default gateway yet: {error}");
                None
            }
        };
        if let Some(gateway) = gateway {
            crate::log!("remote-control: accepting connections from the gateway {gateway}");
        }
        Self::DefaultGateway(Mutex::new(Lookup {
            gateway,
            at: Some(Instant::now()),
        }))
    }

    /// Whether `peer` may connect.
    pub async fn allows(&self, peer: IpAddr) -> bool {
        let peer = peer.to_canonical();
        let lookup = match self {
            Self::Host(net) => return matches!(peer, IpAddr::V4(ip) if host_address(*net, ip)),
            Self::Only(allowed) => return allowed.to_canonical() == peer,
            Self::DefaultGateway(lookup) => lookup,
        };
        {
            let last = lookup
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if last.gateway == Some(peer) {
                return true;
            }
            if last.at.is_some_and(|at| at.elapsed() < RELOOKUP_AFTER) {
                return false;
            }
        }
        let found = tokio::task::spawn_blocking(default_gateway)
            .await
            .ok()
            .and_then(Result::ok);
        let mut last = lookup
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if found.is_some() && found != last.gateway {
            crate::log!("remote-control: the default gateway is now {found:?}");
            last.gateway = found;
        }
        last.at = Some(Instant::now());
        last.gateway == Some(peer)
    }
}

/// The default IPv4 gateway. Blocking: it runs `route -n get default` on macOS and reads
/// `/proc/net/route` on Linux.
///
/// # Errors
/// There is no default route, or it cannot be read.
pub fn default_gateway() -> std::io::Result<IpAddr> {
    #[cfg(target_os = "macos")]
    {
        let output = std::process::Command::new("/sbin/route")
            .args(["-n", "get", "default"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()?;
        parse_route_get(&String::from_utf8_lossy(&output.stdout))
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no default route"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let table = std::fs::read_to_string("/proc/net/route")?;
        parse_proc_net_route(&table)
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no default route"))
    }
}

/// The `gateway:` line of `route -n get default`.
#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "macOS only, tested everywhere")
)]
fn parse_route_get(text: &str) -> Option<IpAddr> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("gateway:"))
        .find_map(|value| value.trim().parse().ok())
}

/// The default route's gateway in `/proc/net/route` (hex, little-endian).
#[cfg_attr(
    target_os = "macos",
    allow(dead_code, reason = "Linux only, tested everywhere")
)]
fn parse_proc_net_route(text: &str) -> Option<IpAddr> {
    text.lines().skip(1).find_map(|line| {
        let mut fields = line.split_whitespace();
        let (_iface, destination, gateway) = (fields.next()?, fields.next()?, fields.next()?);
        if destination != "00000000" {
            return None;
        }
        let raw = u32::from_str_radix(gateway, 16).ok()?;
        (raw != 0).then(|| IpAddr::from(raw.to_le_bytes()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_gateway_from_route_get() {
        let text = "   route to: default\ndestination: default\n       mask: default\n    gateway: 192.168.64.1\n  interface: en0\n";
        assert_eq!(parse_route_get(text), Some("192.168.64.1".parse().unwrap()));
        assert_eq!(
            parse_route_get("route: writing to routing socket: not in table\n"),
            None
        );
    }

    #[test]
    fn reads_the_gateway_from_proc_net_route() {
        let text = "Iface\tDestination\tGateway \tFlags\nenp0s1\t0040A8C0\t00000000\t0001\nenp0s1\t00000000\t0140A8C0\t0003\n";
        assert_eq!(
            parse_proc_net_route(text),
            Some("192.168.64.1".parse().unwrap())
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn only_the_named_peer_is_allowed() {
        let filter = PeerFilter::Only("192.168.64.1".parse().unwrap());
        assert!(filter.allows("192.168.64.1".parse().unwrap()).await);
        assert!(
            filter.allows("::ffff:192.168.64.1".parse().unwrap()).await,
            "IPv4-mapped"
        );
        assert!(!filter.allows("192.168.64.2".parse().unwrap()).await);
        assert!(!filter.allows("127.0.0.1".parse().unwrap()).await);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_stray_peer_waits_for_the_next_lookup() {
        let filter = PeerFilter::DefaultGateway(Mutex::new(Lookup {
            gateway: Some("192.168.64.1".parse().unwrap()),
            at: Some(Instant::now()),
        }));
        assert!(filter.allows("192.168.64.1".parse().unwrap()).await);
        assert!(
            !filter.allows("10.0.0.9".parse().unwrap()).await,
            "refused without a new lookup"
        );
    }
}
