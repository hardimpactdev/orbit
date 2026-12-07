//! The fleet's WireGuard network and private DNS (`docs/concepts/vpn.mdx`).
//!
//! - `vpn.converge`, on the node with the `vpn` role: the hub interface and every peer, and the private DNS zone the
//!   agent serves itself ([`hub`], [`dns`], [`zone`]).
//! - `node.wireguard_converge`, on every other node, as a phase of node converge: the node's own tunnel to the hub and
//!   its split DNS ([`peer`], [`peer_dns`]). A node without its private key gets a new key pair and reports the public
//!   key.
//!
//! The interface, its files and its unit take the name prefix: `orbit`, or `orbit-omega` on a node shared with the
//! running Orbit, whose `orbit` interface this never touches.

pub mod dns;
#[cfg(test)]
mod fixture;
mod host;
mod hub;
mod net;
mod peer;
mod peer_dns;
mod zone;

use std::{net::IpAddr, path::Path};

use serde::Deserialize;
use serde_json::{Value, json};

use super::Context;
pub use host::Host;
use zone::Zone;

/// `vpn.converge` params.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HubInput {
    #[serde(flatten)]
    wireguard: hub::Input,
    /// The private DNS zone; the agent serves it on the hub's WireGuard address.
    dns: Zone,
}

fn host(ctx: &Context) -> Result<Host, String> {
    let prefix = &ctx.roles.prefix;
    if !net::valid_interface(prefix) {
        return Err(format!(
            "wireguard.interface_invalid: {prefix:?} is longer than a Linux interface name"
        ));
    }
    Ok(Host::system(prefix))
}

fn has_role(ctx: &Context, role: &str) -> bool {
    Path::new(&format!("{}/{role}", ctx.roles.role_marks())).exists()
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

/// `vpn.converge`: the hub and the private DNS, from the Gateway's whole peer list and zone.
pub fn converge(ctx: &Context, params: &Value) -> Result<Value, String> {
    let input: HubInput = parse(params, "vpn.input_invalid")?;
    input.wireguard.validate()?;
    input.dns.validate()?;
    if !has_role(ctx, "vpn") {
        return Err("vpn.role_missing: add the vpn role first".into());
    }
    let host = host(ctx)?;
    if host.is_system() {
        super::roles::run(&[super::roles::Step::Packages(vec!["wireguard-tools".into()])])?;
    }
    let wireguard = locked(&host, || hub::converge(&host, &input.wireguard))?;
    let dns = ctx.dns.apply(dns::Published {
        listen: IpAddr::V4(input.wireguard.address.ip),
        zone: input.dns,
    })?;
    Ok(json!({"wireguard": wireguard, "dns": dns}))
}

/// `node.wireguard_converge`: this node's tunnel to the hub and its split DNS.
pub fn node_converge(ctx: &Context, params: &Value) -> Result<Value, String> {
    let input: peer::Input = parse(params, "wireguard.input_invalid")?;
    input.validate()?;
    if has_role(ctx, "vpn") {
        return Err(
            "wireguard.node_is_hub: the vpn node's interface is the hub (vpn.converge)".into(),
        );
    }
    let host = host(ctx)?;
    if host.is_system() {
        super::roles::run(&[super::roles::Step::Packages(vec!["wireguard-tools".into()])])?;
    }
    locked(&host, || peer::converge(&host, &input))
}

/// After `role.remove` of `vpn`: stops the hub and its DNS and deletes their files. The key stays unless `purge`.
pub fn role_removed(ctx: &Context, purge: bool) -> Result<Value, String> {
    let host = host(ctx)?;
    let stopped = locked(&host, || Ok(hub::remove(&host, purge)))?;
    let dns = ctx.dns.withdraw()?;
    Ok(json!({"hub_stopped": stopped, "dns_withdrawn": dns}))
}
