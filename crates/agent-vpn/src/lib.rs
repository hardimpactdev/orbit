//! The fleet's WireGuard network and private DNS (`docs/concepts/vpn.mdx`).
//!
//! - `vpn.converge`, on the node with the `vpn` role: the hub interface and every peer ([`hub`]). An older Hub, or a
//!   Hub talking to an agent that does not report `dns.converge`, also sends the private DNS zone in it ([`dns`],
//!   [`zone`]); otherwise the zone comes in `dns.converge`, on the `dns` role holder, independent of this crate's hub.
//! - `node.wireguard_converge`, on every other node, as a phase of node converge: the node's own tunnel to the hub and
//!   its split DNS ([`peer`], [`peer_dns`]). A node without its private key gets a new key pair and reports the public
//!   key.
//!
//! - A hub relocation, on any node: the staged WireGuard switch ([`handoff`]), and on the former hub its fence
//!   ([`fence_hub`]) and retirement ([`retire_hub`]), which leave the private DNS as it is.
//!
//! The interface is the Linux kernel's own WireGuard, driven over netlink ([`netlink`]): no `wg`, `wg-quick` or
//! `wireguard-tools`. A change applies in place, so neither a converge nor an agent restart drops the tunnel. The
//! `orbit-vpn@<interface>` unit brings it back at boot (`orbit-agent wireguard-up`).
//!
//! The interface, its files and its unit take the name prefix, which defaults to `orbit`. Use a separate prefix
//! on a shared node to keep the other installation’s WireGuard interface intact.

#![cfg(target_os = "linux")]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::dbg_macro,
        clippy::todo,
        clippy::undocumented_unsafe_blocks,
        clippy::panic_in_result_fn
    )
)]

mod boot;
mod config;
pub mod dns;
#[cfg(any(test, feature = "test-util"))]
pub mod fixture;
pub mod handoff;
pub mod health;
mod host;
mod hub;
pub mod kernel;
mod keys;
mod live;
mod net;
pub mod netlink;
mod peer;
mod peer_dns;
mod unit;
mod zone;

use std::net::IpAddr;

use orbit_proto::firewall::TransportPorts;
use orbit_proto::state::{WireGuardPeerState, wireguard_peer_input_digest};
use serde::Deserialize;
use serde_json::{Value, json};

pub use host::Host;
pub use netlink::RouteMonitor;
pub use orbit_proto::lan_route::{LAN_PROBE_DEADLINE, ProbeOutcome, SettleOutcome};
pub use peer::Input as PeerInput;
use zone::Zone;

/// The WireGuard peers, transport ports and, from a Hub that publishes DNS through the hub, the private DNS zone for
/// `vpn.converge`.
#[derive(Debug, Deserialize)]
pub struct HubInput {
    #[serde(flatten)]
    wireguard: hub::Input,
    /// The zone, when the Hub still publishes DNS inside `vpn.converge` (an agent it has not seen report
    /// `dns.converge`). Absent, the hub converge leaves the private DNS as it is.
    #[serde(default)]
    dns: Option<Zone>,
    transport_ports: TransportPorts,
}

impl HubInput {
    /// Decodes the action and validates its WireGuard configuration.
    pub fn parse(params: &Value) -> Result<Self, String> {
        let input: Self = parse(params, "vpn.input_invalid")?;
        input.wireguard.validate()?;
        Ok(input)
    }

    /// Checks the private DNS zone, when one came, before any host changes.
    pub fn validate_dns(&self) -> Result<(), String> {
        self.dns.as_ref().map_or(Ok(()), Zone::validate)
    }

    /// Publishes the private DNS zone, when one came, for the hub address in `<state>/vpn/dns.json`, which
    /// `orbit-dns.service` answers from; the agent never binds port 53. `None` when the order carried none.
    pub fn publish_dns(self, dns: &dns::ZoneFile) -> Result<Option<Value>, String> {
        self.dns
            .map(|zone| {
                dns.apply(dns::Published {
                    listen: IpAddr::V4(self.wireguard.address.ip),
                    lan: None,
                    zone,
                })
            })
            .transpose()
    }
}

/// Gets the node's WireGuard host after checking the Linux interface name. `prefix` names the agent installation the
/// boot unit runs.
pub fn host(interface: &str, prefix: &str) -> Result<Host, String> {
    if !net::valid_interface(interface) {
        return Err(format!(
            "wireguard.interface_invalid: {interface:?} is longer than a Linux interface name"
        ));
    }
    Ok(Host::system(interface, prefix))
}

fn parse<T: for<'de> Deserialize<'de>>(params: &Value, code: &str) -> Result<T, String> {
    T::deserialize(params).map_err(|e| format!("{code}: {e}"))
}

fn locked<T>(host: &Host, run: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let _lock = host::hold(host)
        .map_err(|_| "wireguard.busy")?
        .ok_or("wireguard.busy")?;
    run()
}

/// Marks the boot unit active once the lock is released: its `wireguard-up` takes the lock and applies the same file
/// in place.
fn activated(host: &Host, mut out: Value, code: &str) -> Result<Value, String> {
    let started = unit::activate(host).map_err(|error| format!("{code}: {error}"))?;
    out["unit"]["started"] = json!(started);
    Ok(out)
}

/// Converges the hub and applies its transport firewall settings under the WireGuard lock.
pub fn converge_hub(
    host: &Host,
    input: &HubInput,
    configure_firewall: impl FnOnce(TransportPorts) -> Result<(), String>,
) -> Result<Value, String> {
    let out = locked(host, || {
        hub::converge(host, &input.wireguard, || {
            configure_firewall(input.transport_ports)
        })
    })?;
    activated(host, out, "vpn.hub_start_failed")
}

/// Decodes and validates a node's tunnel and split DNS settings.
pub fn parse_peer(params: &Value) -> Result<PeerInput, String> {
    let input: PeerInput = parse(params, "wireguard.input_invalid")?;
    input.validate()?;
    Ok(input)
}

/// Applies a peer's tunnel settings and records the digest of the original action input.
pub fn converge_peer(host: &Host, input: &PeerInput, params: &Value) -> Result<Value, String> {
    let digest = wireguard_peer_input_digest(params)
        .map_err(|_| "wireguard.input_invalid: could not hash the peer input")?;
    let out = locked(host, || peer::converge(host, input, digest))?;
    let out = activated(host, out, "wireguard.peer_start_failed")?;
    // If `wireguard-up` ran on first activation, it applied only the persisted hub config; re-add
    // the probing LAN peers so the caller's one-shot settle deadline sees their handshakes.
    if out["unit"]["started"].as_bool() == Some(true)
        && !input.lan_peers.is_empty()
        && let Err(error) = locked(host, || peer::probe_lan_peers_at(host, peer::unix_now()))
    {
        tracing::warn!(%error, "could not re-apply LAN WireGuard peer probes after boot unit activation");
    }
    Ok(out)
}

/// Phase 1 of Cluster LAN peer path selection: adds non-promoted or expired LAN peers with empty
/// `AllowedIPs` and `PersistentKeepalive = 25` under the WireGuard lock.
pub fn probe_lan_peers(host: &Host) -> Result<ProbeOutcome, String> {
    locked(host, || peer::probe_lan_peers_at(host, peer::unix_now()))
}

/// Phase 2 of Cluster LAN peer path selection: promotes LAN peers with a fresh handshake to `/32`
/// and removes LAN peers without one under the WireGuard lock. Reports changes and any new probe window.
pub fn settle_lan_peers(host: &Host) -> Result<SettleOutcome, String> {
    locked(host, || peer::settle_lan_peers_at(host, peer::unix_now()))
}

/// Reads the peer input currently applied on this node's `interface`, for the agent installed under `prefix`.
pub fn observe(interface: &str, prefix: &str) -> Option<WireGuardPeerState> {
    peer::observe(&Host::system(interface, prefix))
}

/// Reads the live state of this node's `interface` (handshakes and traffic of every peer) without changing it. An
/// error means the kernel could not be read.
pub fn tunnel(interface: &str, prefix: &str) -> std::io::Result<health::Tunnel> {
    health::tunnel(&Host::system(interface, prefix))
}

/// `orbit-agent wireguard-up`: applies the stored interface, key and split DNS to the kernel in place.
pub fn wireguard_up(host: &Host) -> Result<Value, String> {
    locked(host, || boot::up(host))
}

/// `orbit-agent wireguard-down`: reverts the link's split DNS and deletes the link. It takes no lock: it runs when the
/// unit stops, also while hub removal holds the lock and stops the unit.
pub fn wireguard_down(host: &Host) -> Result<Value, String> {
    boot::down(host)
}

/// Stops the hub and deletes its files. The key stays unless `purge`. The `vpn` role leaves the node, so a relocation's
/// fence goes too: a later `vpn` role may make a hub here again. Takes no DNS: the private DNS belongs to the `dns`
/// role, which retires it on its own removal.
pub fn remove_hub(host: &Host, purge: bool) -> Result<Value, String> {
    let stopped = locked(host, || {
        let stopped = hub::remove(host, purge);
        host::remove(&host.fence()).map_err(|error| format!("vpn.hub_remove_failed: {error}"))?;
        Ok(stopped)
    })?;
    Ok(json!({"hub_stopped": stopped}))
}

/// Fences the former hub of a relocation: persists the fence, then stops its boot unit and deletes its interface,
/// checked gone, so no peer reaches its listener and no rollback, boot or `vpn.converge` brings it back. A former hub
/// that already switched to a peer keeps that tunnel. Takes no DNS: the private DNS zone (`vpn/dns.json`) and its
/// server stay as they are.
pub fn fence_hub(host: &Host) -> Result<Value, String> {
    handoff::fence(host)
}

/// Retires the fenced former hub of a relocation: deletes its interface, file, forwarding and boot unit, and succeeds
/// only once each is checked gone. Takes no DNS: the private DNS zone (`vpn/dns.json`) and its server stay as they
/// are. The key and the fence stay.
pub fn retire_hub(host: &Host) -> Result<Value, String> {
    handoff::retire(host)
}
