//! The fleet's WireGuard network and private DNS (`docs/concepts/vpn.mdx`).
//!
//! - `vpn.converge`, on the node with the `vpn` role: the hub interface and every peer, and the private DNS zone the
//!   agent serves itself ([`hub`], [`dns`], [`zone`]).
//! - `node.wireguard_converge`, on every other node, as a phase of node converge: the node's own tunnel to the hub and
//!   its split DNS ([`peer`], [`peer_dns`]). A node without its private key gets a new key pair and reports the public
//!   key.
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

pub mod dns;
#[cfg(any(test, feature = "test-util"))]
pub mod fixture;
mod host;
mod hub;
mod net;
mod peer;
mod peer_dns;
mod zone;

use std::net::IpAddr;

use orbit_proto::firewall::TransportPorts;
use orbit_proto::state::{WireGuardPeerState, wireguard_peer_input_digest};
use serde::Deserialize;
use serde_json::{Value, json};

pub use host::Host;
pub use peer::Input as PeerInput;
use zone::Zone;

/// The WireGuard peers, private DNS zone and transport ports for `vpn.converge`.
#[derive(Debug, Deserialize)]
pub struct HubInput {
    #[serde(flatten)]
    wireguard: hub::Input,
    dns: Zone,
    transport_ports: TransportPorts,
}

impl HubInput {
    /// Decodes the action and validates its WireGuard configuration.
    pub fn parse(params: &Value) -> Result<Self, String> {
        let input: Self = parse(params, "vpn.input_invalid")?;
        input.wireguard.validate()?;
        Ok(input)
    }

    /// Checks the private DNS zone before any host changes.
    pub fn validate_dns(&self) -> Result<(), String> {
        self.dns.validate()
    }

    /// Publishes the private DNS zone on the hub address.
    pub fn publish_dns(self, dns: &dns::Dns) -> Result<Value, String> {
        dns.apply(dns::Published {
            listen: IpAddr::V4(self.wireguard.address.ip),
            zone: self.dns,
        })
    }
}

/// Gets the node's WireGuard host after checking the Linux interface name.
pub fn host(prefix: &str) -> Result<Host, String> {
    if !net::valid_interface(prefix) {
        return Err(format!(
            "wireguard.interface_invalid: {prefix:?} is longer than a Linux interface name"
        ));
    }
    Ok(Host::system(prefix))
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

/// Converges the hub and applies its transport firewall settings under the WireGuard lock.
pub fn converge_hub(
    host: &Host,
    input: &HubInput,
    configure_firewall: impl FnOnce(TransportPorts) -> Result<(), String>,
) -> Result<Value, String> {
    locked(host, || {
        hub::converge(host, &input.wireguard, || {
            configure_firewall(input.transport_ports)
        })
    })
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
    locked(host, || peer::converge(host, input, digest))
}

/// Reads the peer input currently applied on this node.
pub fn observe(prefix: &str) -> Option<WireGuardPeerState> {
    peer::observe(&Host::system(prefix))
}

/// Stops the hub and its DNS and deletes their files. The key stays unless `purge`.
pub fn remove_hub(host: &Host, dns: &dns::Dns, purge: bool) -> Result<Value, String> {
    let stopped = locked(host, || Ok(hub::remove(host, purge)))?;
    let dns = dns.withdraw()?;
    Ok(json!({"hub_stopped": stopped, "dns_withdrawn": dns}))
}
