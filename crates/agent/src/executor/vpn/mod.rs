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

use orbit_proto::firewall::TransportPorts;
use orbit_proto::state::{WireGuardPeerState, wireguard_peer_input_digest};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Context, firewall, role, roles};
pub use host::Host;
use zone::Zone;

/// `vpn.converge` params.
#[derive(Debug, Deserialize)]
struct HubInput {
    #[serde(flatten)]
    wireguard: hub::Input,
    /// The private DNS zone; the agent serves it on the hub's WireGuard address.
    dns: Zone,
    /// Gateway configuration also applied to the host firewall after the hub changes its listener.
    transport_ports: TransportPorts,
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
    let _role_lock = role::lock(&ctx.roles)?;
    input.dns.validate()?;
    if !has_role(ctx, "vpn") {
        return Err("vpn.role_missing: add the vpn role first".into());
    }
    let host = host(ctx)?;
    if host.is_system() {
        roles::run(&[roles::Step::Packages(vec!["wireguard-tools".into()])])?;
    }
    let wireguard = converge_hub(&host, &input, |ports| {
        firewall::sync(&ctx.roles, Some(ports))
    })?;
    let dns = ctx.dns.apply(dns::Published {
        listen: IpAddr::V4(input.wireguard.address.ip),
        zone: input.dns,
    })?;
    Ok(json!({"wireguard": wireguard, "dns": dns}))
}

fn converge_hub(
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
        roles::run(&[roles::Step::Packages(vec!["wireguard-tools".into()])])?;
    }
    let digest = wireguard_peer_input_digest(params)
        .map_err(|_| "wireguard.input_invalid: could not hash the peer input")?;
    locked(&host, || peer::converge(&host, &input, digest))
}

/// Reads the peer input currently applied on this node.
pub(crate) fn observe(prefix: &str) -> Option<WireGuardPeerState> {
    peer::observe(&Host::system(prefix))
}

/// After `role.remove` of `vpn`: stops the hub and its DNS and deletes their files. The key stays unless `purge`.
pub fn role_removed(ctx: &Context, purge: bool) -> Result<Value, String> {
    let host = host(ctx)?;
    let stopped = locked(&host, || Ok(hub::remove(&host, purge)))?;
    let dns = ctx.dns.withdraw()?;
    Ok(json!({"hub_stopped": stopped, "dns_withdrawn": dns}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::firewall::tests::TestKernel;
    use crate::executor::{converge::converge_with, tests::ctx};
    use orbit_firewall::nft::{Expr, Verdict};
    use orbit_proto::firewall::PolicyMode;

    #[test]
    fn vpn_converge_changes_the_listener_and_firewall_without_a_rule_mutation() {
        let fixture = fixture::Fixture::new("orbit");
        let dir = tempfile::tempdir().unwrap();
        let mut roles = roles::tests::settings("orbit");
        roles.state = dir.path().to_str().unwrap().into();
        let kernel = TestKernel::with_wireguard_config(fixture.host.config());
        kernel.restore(&roles, || Ok(PolicyMode::Enforce)).unwrap();

        let run = |port| {
            let input: HubInput = parse(
                &json!({
                    "address": "10.6.0.1/24", "listen_port": port, "peers": [], "dns": {},
                    "transport_ports": {"nats": 4222, "agent_nats": 4223, "wireguard": 51820},
                }),
                "vpn.input_invalid",
            )
            .unwrap();
            converge_hub(&fixture.host, &input, |ports| {
                let config = std::fs::read_to_string(fixture.host.config()).unwrap();
                assert!(config.contains(&format!("ListenPort = {port}\n")));
                kernel.configure(&roles, Some(ports))
            })
            .unwrap();
            let table = kernel.ruleset();
            let wireguard: Vec<_> = table
                .rules
                .into_iter()
                .filter(|rule| rule.chain == "input" && rule.comment == "floor:wireguard")
                .collect();
            assert_eq!(wireguard.len(), 2);
            wireguard
        };
        assert_ne!(run(51821), run(51822));
        assert!(!dir.path().join("firewall/rules.json").exists());
    }

    #[test]
    fn plain_node_converge_keeps_the_hubs_listener_open() {
        let fixture = fixture::Fixture::new("orbit");
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ctx();
        ctx.roles.state = dir.path().to_str().unwrap().into();
        let kernel = TestKernel::with_wireguard_config(fixture.host.config());
        kernel
            .restore(&ctx.roles, || Ok(PolicyMode::Enforce))
            .unwrap();

        let input: HubInput = parse(
            &json!({
                "address": "10.6.0.1/24", "listen_port": 51822, "peers": [], "dns": {},
                "transport_ports": {"nats": 4222, "agent_nats": 4223, "wireguard": 51822},
            }),
            "vpn.input_invalid",
        )
        .unwrap();
        converge_hub(&fixture.host, &input, |ports| {
            kernel.configure(&ctx.roles, Some(ports))
        })
        .unwrap();
        let listener_open = || {
            kernel.ruleset().rules.iter().any(|rule| {
                rule.chain == "input"
                    && rule.comment == "floor:wireguard"
                    && rule.exprs.last() == Some(&Expr::Verdict(Verdict::Accept))
                    && rule.exprs.iter().any(|expr| {
                        matches!(expr, Expr::Cmp { data, .. } if data == &51822u16.to_be_bytes())
                    })
            })
        };
        assert!(listener_open(), "vpn.converge opened the hub's port");

        converge_with(
            &ctx,
            &json!({
                "roles": [],
                "transport_ports": {"nats": 4222, "agent_nats": 4223, "wireguard": 51821},
            }),
            |roles, ports| kernel.configure(roles, ports),
        )
        .unwrap();
        assert!(listener_open(), "plain converge kept the hub's port open");
    }
}
