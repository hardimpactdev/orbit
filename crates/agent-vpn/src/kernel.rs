//! The kernel operations a WireGuard interface needs, behind one trait: the Linux netlink client
//! ([`super::netlink::Netlink`]) and, in tests, an in-memory kernel (`fixture::FakeKernel`).
//!
//! The interface stays the kernel's own `wireguard` link, so a restart of the agent never touches the tunnel.

use std::{
    fmt, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    str::FromStr,
    time::Duration,
};

use orbit_proto::lan_route::EndpointRoute;
use zeroize::Zeroizing;

/// A Curve25519 key: 32 bytes.
pub type Key = [u8; 32];

/// An IPv4 or IPv6 address with a prefix length, such as `10.6.0.1/24` or `fd00::/64`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IpNet {
    pub addr: IpAddr,
    pub prefix: u8,
}

impl IpNet {
    /// The address with its prefix, when the prefix fits the family.
    pub fn new(addr: IpAddr, prefix: u8) -> Option<Self> {
        let net = Self { addr, prefix };
        (prefix <= net.max_prefix()).then_some(net)
    }

    pub fn max_prefix(&self) -> u8 {
        match self.addr {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        }
    }

    /// `AF_INET` (2) or `AF_INET6` (10).
    pub fn family(&self) -> u8 {
        match self.addr {
            IpAddr::V4(_) => 2,
            IpAddr::V6(_) => 10,
        }
    }

    /// The network address: `10.6.0.0/24` for `10.6.0.5/24`.
    pub fn network(&self) -> Self {
        let addr = match self.addr {
            IpAddr::V4(ip) => {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.prefix))
                    .unwrap_or(0);
                IpAddr::V4(Ipv4Addr::from(u32::from(ip) & mask))
            }
            IpAddr::V6(ip) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.prefix))
                    .unwrap_or(0);
                IpAddr::V6(Ipv6Addr::from(u128::from(ip) & mask))
            }
        };
        Self {
            addr,
            prefix: self.prefix,
        }
    }

    /// Whether `other` lies wholly inside this network.
    pub fn covers(&self, other: &Self) -> bool {
        self.family() == other.family()
            && other.prefix >= self.prefix
            && Self {
                addr: other.addr,
                prefix: self.prefix,
            }
            .network()
                == self.network()
    }

    /// An IPv6 link-local (`fe80::/10`) address, which the kernel manages itself.
    pub fn is_link_local(&self) -> bool {
        matches!(self.addr, IpAddr::V6(ip) if ip.segments()[0] & 0xffc0 == 0xfe80)
    }
}

impl fmt::Display for IpNet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

impl FromStr for IpNet {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (addr, prefix) = value
            .trim()
            .split_once('/')
            .ok_or_else(|| format!("{value:?} is not an address with a prefix"))?;
        let addr: IpAddr = addr
            .parse()
            .map_err(|_| format!("{value:?} is not an address with a prefix"))?;
        prefix
            .parse()
            .ok()
            .and_then(|prefix| Self::new(addr, prefix))
            .ok_or_else(|| format!("{value:?} has a prefix out of range"))
    }
}

impl From<super::net::Cidr> for IpNet {
    fn from(cidr: super::net::Cidr) -> Self {
        Self {
            addr: IpAddr::V4(cidr.ip),
            prefix: cidr.prefix,
        }
    }
}

/// One link (`RTM_GETLINK`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub index: u32,
    /// `IFLA_INFO_KIND`, such as `wireguard`.
    pub kind: Option<String>,
    /// `IFF_UP`.
    pub up: bool,
    pub mtu: u32,
}

/// `rtm_protocol` of a route that `ip route add` or `wg-quick` installed (`RTPROT_BOOT`). Orbit installs its routes
/// with it too, so it can tell them from the kernel's own prefix routes.
pub const RTPROT_BOOT: u8 = 3;
/// `RT_TABLE_MAIN`.
pub const RT_TABLE_MAIN: u32 = 254;
/// `RTN_UNICAST`.
pub const RTN_UNICAST: u8 = 1;
/// `RT_SCOPE_LINK`.
pub const RT_SCOPE_LINK: u8 = 253;

/// One route whose output interface is the link (`RTM_GETROUTE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Route {
    pub destination: IpNet,
    pub table: u32,
    pub protocol: u8,
    pub scope: u8,
    pub kind: u8,
}

impl Route {
    /// The route Orbit installs for an allowed IP outside the interface's own subnet, as `ip route add <net> dev <if>`
    /// does.
    pub fn orbit(destination: IpNet) -> Self {
        Self {
            destination: destination.network(),
            table: RT_TABLE_MAIN,
            protocol: RTPROT_BOOT,
            scope: RT_SCOPE_LINK,
            kind: RTN_UNICAST,
        }
    }
}

/// One peer of a running device (`WG_CMD_GET_DEVICE`). No preshared key is copied.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerState {
    pub public_key: Key,
    pub has_preshared_key: bool,
    pub endpoint: Option<SocketAddr>,
    /// Seconds; 0 is off.
    pub keepalive: u16,
    /// Since the Unix epoch; `None` before the first handshake.
    pub last_handshake: Option<Duration>,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    /// Sorted.
    pub allowed_ips: Vec<IpNet>,
}

/// A running device. The private key itself is never copied out of the kernel's answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceState {
    pub public_key: Option<Key>,
    pub has_private_key: bool,
    pub listen_port: u16,
    pub fwmark: u32,
    /// Sorted by public key.
    pub peers: Vec<PeerState>,
}

impl DeviceState {
    pub fn peer(&self, key: &Key) -> Option<&PeerState> {
        self.peers.iter().find(|peer| &peer.public_key == key)
    }
}

/// One peer change for `WG_CMD_SET_DEVICE`.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct PeerConfig {
    pub public_key: Key,
    /// `WGPEER_F_REMOVE_ME`.
    pub remove: bool,
    /// `WGPEER_F_UPDATE_ONLY`: change the peer only if it exists.
    pub update_only: bool,
    pub preshared_key: Option<Zeroizing<Key>>,
    pub endpoint: Option<SocketAddr>,
    pub keepalive: Option<u16>,
    /// `WGPEER_F_REPLACE_ALLOWEDIPS`: the list replaces the peer's allowed IPs instead of adding to them.
    pub replace_allowed_ips: bool,
    pub allowed_ips: Vec<IpNet>,
}

impl fmt::Debug for PeerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeerConfig")
            .field("public_key", &super::keys::encode(&self.public_key))
            .field("remove", &self.remove)
            .field("update_only", &self.update_only)
            .field(
                "preshared_key",
                &self.preshared_key.as_ref().map(|_| "<redacted>"),
            )
            .field("endpoint", &self.endpoint)
            .field("keepalive", &self.keepalive)
            .field("replace_allowed_ips", &self.replace_allowed_ips)
            .field("allowed_ips", &self.allowed_ips)
            .finish()
    }
}

/// A `WG_CMD_SET_DEVICE` change. It always carries the private key, so no change can leave the device without one.
#[derive(Clone, PartialEq, Eq)]
pub struct DeviceConfig {
    pub private_key: Zeroizing<Key>,
    pub listen_port: Option<u16>,
    pub peers: Vec<PeerConfig>,
}

impl fmt::Debug for DeviceConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceConfig")
            .field("private_key", &"<redacted>")
            .field("listen_port", &self.listen_port)
            .field("peers", &self.peers)
            .finish()
    }
}

/// The kernel side of one WireGuard interface: rtnetlink for the link, its addresses and routes, and the `wireguard`
/// generic netlink family for the device.
pub trait KernelWg: Send + Sync {
    /// The link named `name`, or `None`.
    fn link(&self, name: &str) -> io::Result<Option<Link>>;
    /// Creates a `wireguard` link, down.
    fn create_wireguard(&self, name: &str, mtu: u32) -> io::Result<()>;
    fn set_up(&self, index: u32) -> io::Result<()>;
    fn delete_link(&self, index: u32) -> io::Result<()>;
    /// The link's addresses.
    fn addresses(&self, index: u32) -> io::Result<Vec<IpNet>>;
    fn add_address(&self, index: u32, address: IpNet) -> io::Result<()>;
    fn delete_address(&self, index: u32, address: IpNet) -> io::Result<()>;
    /// Another link than `except` that holds the address.
    fn address_owner(&self, ip: IpAddr, except: &str) -> io::Result<Option<String>>;
    /// The main-table routes through the link.
    fn routes(&self, index: u32) -> io::Result<Vec<Route>>;
    fn add_route(&self, index: u32, route: &Route) -> io::Result<()>;
    fn delete_route(&self, index: u32, route: &Route) -> io::Result<()>;
    /// Looks up the active OS route to `dst` (`RTM_GETROUTE`, like `ip route get <dst>`).
    /// Returns `Ok(None)` when no usable unicast route exists.
    fn endpoint_route(&self, dst: IpAddr) -> io::Result<Option<EndpointRoute>>;
    /// The device named `name`, or `None` when no WireGuard device has the name.
    fn device(&self, name: &str) -> io::Result<Option<DeviceState>>;
    /// Applies one change to the device.
    fn configure(&self, name: &str, config: &DeviceConfig) -> io::Result<()>;
}
