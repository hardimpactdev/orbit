//! Brings the kernel's WireGuard interface to a wanted state in place: it creates the link only when none exists, and
//! otherwise changes only what differs. An existing tunnel is never torn down, so peers that stay keep their session,
//! and every change carries the private key, so no change leaves the device without one.

use std::{collections::BTreeSet, net::SocketAddr};

use zeroize::Zeroizing;

use super::config::Stored;
use super::host::Host;
use super::kernel::{
    DeviceConfig, IpNet, KernelWg, Key, PeerConfig, PeerState, RTPROT_BOOT, Route,
};
use super::keys;

/// The MTU of a new link: the kernel's default for `wireguard`, and what `wg-quick` sets on a 1500-byte uplink.
pub const MTU: u32 = 1420;

/// One wanted peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub public_key: Key,
    /// The addresses the endpoint resolved to; the first is set when the live endpoint is none of them. Empty for a
    /// peer that connects to us.
    pub endpoint: Vec<SocketAddr>,
    pub keepalive: u16,
    pub allowed_ips: Vec<IpNet>,
}

/// The wanted interface.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Desired {
    pub addresses: Vec<IpNet>,
    pub listen_port: Option<u16>,
    pub peers: Vec<Peer>,
}

impl Desired {
    /// The stored file with every endpoint resolved.
    pub fn from_stored(host: &Host, stored: &Stored, attempts: u32) -> Result<Self, String> {
        let mut peers = Vec::new();
        for peer in &stored.peers {
            let endpoint = match &peer.endpoint {
                Some(endpoint) => host.resolve(endpoint, attempts)?,
                None => Vec::new(),
            };
            peers.push(Peer {
                public_key: peer.public_key,
                endpoint,
                keepalive: peer.keepalive,
                allowed_ips: peer.allowed_ips.clone(),
            });
        }
        Ok(Self {
            addresses: stored.addresses.clone(),
            listen_port: stored.listen_port,
            peers,
        })
    }
}

/// What a change did. Peers are named by their public key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Applied {
    /// The link did not exist and was made.
    pub created: bool,
    pub brought_up: bool,
    /// The device did not run the node's key before.
    pub key_changed: bool,
    pub port_changed: bool,
    pub addresses_added: Vec<IpNet>,
    pub addresses_removed: Vec<IpNet>,
    pub added: Vec<String>,
    pub changed: Vec<String>,
    pub removed: Vec<String>,
    pub unchanged: usize,
    pub routes_added: Vec<IpNet>,
    pub routes_removed: Vec<IpNet>,
}

impl Applied {
    pub fn addresses_changed(&self) -> bool {
        !self.addresses_added.is_empty() || !self.addresses_removed.is_empty()
    }
}

/// A failed step and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub step: &'static str,
    pub detail: String,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.step, self.detail)
    }
}

fn fail(step: &'static str) -> impl FnOnce(std::io::Error) -> Failure {
    move |error| Failure {
        step,
        detail: error.to_string(),
    }
}

fn sorted(mut ips: Vec<IpNet>) -> Vec<IpNet> {
    for ip in &mut ips {
        *ip = ip.network();
    }
    ips.sort();
    ips.dedup();
    ips
}

fn same(live: &PeerState, wanted: &Peer) -> bool {
    let mut live_ips = live.allowed_ips.clone();
    live_ips.sort();
    sorted(wanted.allowed_ips.clone()) == live_ips
        && live.keepalive == wanted.keepalive
        && (wanted.endpoint.is_empty()
            || live
                .endpoint
                .is_some_and(|endpoint| wanted.endpoint.contains(&endpoint)))
}

/// Applies `desired` to the interface named `name`.
pub fn apply(
    kernel: &dyn KernelWg,
    name: &str,
    private_key: &Zeroizing<Key>,
    desired: &Desired,
) -> Result<Applied, Failure> {
    let mut applied = Applied::default();

    let link = match kernel.link(name).map_err(fail("read_link"))? {
        Some(link) if link.kind.as_deref() == Some("wireguard") => link,
        Some(link) => {
            return Err(Failure {
                step: "interface_conflict",
                detail: format!(
                    "{name} is a {} link, not wireguard",
                    link.kind.as_deref().unwrap_or("plain")
                ),
            });
        }
        None => {
            kernel
                .create_wireguard(name, MTU)
                .map_err(fail("create_link"))?;
            applied.created = true;
            kernel
                .link(name)
                .map_err(fail("read_link"))?
                .ok_or_else(|| Failure {
                    step: "create_link",
                    detail: format!("{name} is missing after it was made"),
                })?
        }
    };

    match apply_on_link(kernel, name, private_key, desired, &link, &mut applied) {
        Ok(()) => Ok(applied),
        Err(error) => {
            if applied.created
                && let Err(cleanup) = kernel.delete_link(link.index)
            {
                tracing::warn!(
                    %cleanup,
                    interface = name,
                    "could not delete newly created WireGuard link after failed setup"
                );
            }
            Err(error)
        }
    }
}

fn apply_on_link(
    kernel: &dyn KernelWg,
    name: &str,
    private_key: &Zeroizing<Key>,
    desired: &Desired,
    link: &super::kernel::Link,
    applied: &mut Applied,
) -> Result<(), Failure> {
    // The device: the key, the port, then only the peers that differ.
    let device = kernel
        .device(name)
        .map_err(fail("read_device"))?
        .ok_or_else(|| Failure {
            step: "read_device",
            detail: format!("{name} has no WireGuard device"),
        })?;
    let public = keys::public(private_key);
    applied.key_changed = device.public_key != Some(public);
    applied.port_changed = desired
        .listen_port
        .is_some_and(|port| port != device.listen_port);
    let mut peers = Vec::new();
    for wanted in &desired.peers {
        let id = keys::encode(&wanted.public_key);
        match device.peer(&wanted.public_key) {
            Some(live) if same(live, wanted) => {
                applied.unchanged += 1;
                continue;
            }
            Some(_) => applied.changed.push(id),
            None => applied.added.push(id),
        }
        let endpoint = match device.peer(&wanted.public_key) {
            Some(live)
                if live
                    .endpoint
                    .is_some_and(|endpoint| wanted.endpoint.contains(&endpoint)) =>
            {
                None
            }
            _ => wanted.endpoint.first().copied(),
        };
        peers.push(PeerConfig {
            public_key: wanted.public_key,
            endpoint,
            keepalive: Some(wanted.keepalive),
            replace_allowed_ips: true,
            allowed_ips: sorted(wanted.allowed_ips.clone()),
            ..PeerConfig::default()
        });
    }
    let wanted: BTreeSet<Key> = desired.peers.iter().map(|p| p.public_key).collect();
    for live in &device.peers {
        if !wanted.contains(&live.public_key) {
            applied.removed.push(keys::encode(&live.public_key));
            peers.push(PeerConfig {
                public_key: live.public_key,
                remove: true,
                ..PeerConfig::default()
            });
        }
    }
    if applied.key_changed || applied.port_changed || !peers.is_empty() || !device.has_private_key {
        kernel
            .configure(
                name,
                &DeviceConfig {
                    private_key: private_key.clone(),
                    listen_port: desired.listen_port,
                    peers,
                },
            )
            .map_err(fail("configure_device"))?;
    }

    // Addresses: add new addresses before deleting stale ones so a failed add never leaves the node
    // without its WireGuard IP. If deleting a stale primary IPv4 address cascade-deletes a newly
    // added secondary in the same subnet (when `promote_secondaries` is 0), re-add any missing
    // desired address right away.
    let live: Vec<IpNet> = kernel
        .addresses(link.index)
        .map_err(fail("read_addresses"))?
        .into_iter()
        .filter(|net| !net.is_link_local())
        .collect();
    for net in &desired.addresses {
        if !live.contains(net) && !applied.addresses_added.contains(net) {
            kernel
                .add_address(link.index, *net)
                .map_err(fail("add_address"))?;
            applied.addresses_added.push(*net);
        }
    }
    for net in &live {
        if !desired.addresses.contains(net) {
            kernel
                .delete_address(link.index, *net)
                .map_err(fail("delete_address"))?;
            applied.addresses_removed.push(*net);
        }
    }
    if !applied.addresses_removed.is_empty() {
        let remaining: Vec<IpNet> = kernel
            .addresses(link.index)
            .map_err(fail("read_addresses"))?
            .into_iter()
            .filter(|net| !net.is_link_local())
            .collect();
        for net in &desired.addresses {
            if !remaining.contains(net) {
                kernel
                    .add_address(link.index, *net)
                    .map_err(fail("add_address"))?;
                if !applied.addresses_added.contains(net) {
                    applied.addresses_added.push(*net);
                }
            }
        }
    }

    if !link.up {
        kernel.set_up(link.index).map_err(fail("link_up"))?;
        applied.brought_up = true;
    }

    // Routes for allowed IPs outside the interface's own subnets, as wg-quick adds them. The kernel's prefix route
    // already covers the rest. A default route is never installed.
    let subnets: Vec<IpNet> = desired.addresses.iter().map(IpNet::network).collect();
    let mut routes: Vec<Route> = desired
        .peers
        .iter()
        .flat_map(|peer| peer.allowed_ips.iter())
        .filter(|ip| ip.prefix > 0 && !subnets.iter().any(|subnet| subnet.covers(ip)))
        .map(|ip| Route::orbit(*ip))
        .collect();
    routes.sort();
    routes.dedup();
    let live = kernel.routes(link.index).map_err(fail("read_routes"))?;
    for route in &live {
        let ours = route.protocol == RTPROT_BOOT && route.kind == super::kernel::RTN_UNICAST;
        if ours && !routes.iter().any(|r| r.destination == route.destination) {
            kernel
                .delete_route(link.index, route)
                .map_err(fail("delete_route"))?;
            applied.routes_removed.push(route.destination);
        }
    }
    for route in &routes {
        if live.iter().any(|r| r.destination == route.destination) {
            continue;
        }
        match kernel.add_route(link.index, route) {
            Ok(()) => applied.routes_added.push(route.destination),
            // Another route to the same network exists: it is the host's, and stays.
            Err(error) if error.raw_os_error() == Some(libc::EEXIST) => {
                tracing::warn!(destination = %route.destination, "a route to a WireGuard peer network already exists");
            }
            Err(error) => return Err(fail("add_route")(error)),
        }
    }

    // The device must run the node's key now.
    let after = kernel
        .device(name)
        .map_err(fail("read_device"))?
        .and_then(|device| device.public_key);
    if after != Some(public) {
        return Err(Failure {
            step: "key_mismatch",
            detail: format!("{name} does not run the node's key"),
        });
    }
    Ok(())
}

/// Applies diffs for ONLY the peers in `managed_keys` (such as Cluster LAN peers) without touching
/// the hub peer, any unmanaged peer, `listen_port`, addresses, routes, or link state.
///
/// Answers whether any managed peer was added, changed, or removed.
pub(crate) fn apply_peer_subset(
    kernel: &dyn KernelWg,
    name: &str,
    private_key: &Zeroizing<Key>,
    device: &super::kernel::DeviceState,
    managed_keys: &BTreeSet<Key>,
    wanted: &[Peer],
) -> Result<bool, Failure> {
    let mut changes = Vec::new();
    let mut wanted_keys = BTreeSet::new();
    for peer in wanted {
        if !managed_keys.contains(&peer.public_key) {
            continue;
        }
        wanted_keys.insert(peer.public_key);
        if device
            .peer(&peer.public_key)
            .is_some_and(|live| same(live, peer))
        {
            continue;
        }
        let endpoint = match device.peer(&peer.public_key) {
            Some(live)
                if live
                    .endpoint
                    .is_some_and(|endpoint| peer.endpoint.contains(&endpoint)) =>
            {
                None
            }
            _ => peer.endpoint.first().copied(),
        };
        changes.push(PeerConfig {
            public_key: peer.public_key,
            endpoint,
            keepalive: Some(peer.keepalive),
            replace_allowed_ips: true,
            allowed_ips: sorted(peer.allowed_ips.clone()),
            ..PeerConfig::default()
        });
    }
    for key in managed_keys {
        if !wanted_keys.contains(key) && device.peer(key).is_some() {
            changes.push(PeerConfig {
                public_key: *key,
                remove: true,
                ..PeerConfig::default()
            });
        }
    }
    if changes.is_empty() {
        return Ok(false);
    }
    kernel
        .configure(
            name,
            &DeviceConfig {
                private_key: private_key.clone(),
                listen_port: None,
                peers: changes,
            },
        )
        .map_err(fail("configure_device"))?;
    Ok(true)
}

/// Deletes the link, if it is a WireGuard link. Answers whether one was there.
pub fn delete(kernel: &dyn KernelWg, name: &str) -> Result<bool, Failure> {
    match kernel.link(name).map_err(fail("read_link"))? {
        Some(link) if link.kind.as_deref() == Some("wireguard") => {
            kernel
                .delete_link(link.index)
                .map_err(fail("delete_link"))?;
            Ok(true)
        }
        Some(_) => Err(Failure {
            step: "interface_conflict",
            detail: format!("{name} is not a wireguard link"),
        }),
        None => Ok(false),
    }
}
