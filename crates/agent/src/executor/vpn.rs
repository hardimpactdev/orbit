//! Composes WireGuard and private DNS with role and firewall changes on the node.

use std::path::Path;

use orbit_agent_vpn::{HubInput, converge_hub, converge_peer, host, parse_peer, remove_hub};
use serde_json::{Value, json};

use super::{Context, firewall, role, roles};

fn has_vpn_role(ctx: &Context) -> bool {
    Path::new(&format!("{}/vpn", ctx.roles.role_marks())).exists()
}

/// `vpn.converge`: the hub and the private DNS, from the Gateway's whole peer list and zone.
pub fn converge(ctx: &Context, params: &Value) -> Result<Value, String> {
    let input = HubInput::parse(params)?;
    let _role_lock = role::lock(&ctx.roles)?;
    input.validate_dns()?;
    if !has_vpn_role(ctx) {
        return Err("vpn.role_missing: add the vpn role first".into());
    }
    let host = host(ctx.roles.wireguard_interface())?;
    if host.is_system() {
        roles::run(&[roles::Step::Packages(vec!["wireguard-tools".into()])])?;
    }
    let wireguard = converge_hub(&host, &input, |ports| {
        firewall::sync(&ctx.roles, Some(ports))
    })?;
    let dns = input.publish_dns(&ctx.dns)?;
    Ok(json!({"wireguard": wireguard, "dns": dns}))
}

/// `node.wireguard_converge`: this node's tunnel to the hub and its split DNS.
pub fn node_converge(ctx: &Context, params: &Value) -> Result<Value, String> {
    let input = parse_peer(params)?;
    if has_vpn_role(ctx) {
        return Err(
            "wireguard.node_is_hub: the vpn node's interface is the hub (vpn.converge)".into(),
        );
    }
    let host = host(ctx.roles.wireguard_interface())?;
    if host.is_system() {
        roles::run(&[roles::Step::Packages(vec!["wireguard-tools".into()])])?;
    }
    converge_peer(&host, &input, params)
}

/// Stops the hub after the `vpn` role has been removed.
pub fn role_removed(ctx: &Context, purge: bool) -> Result<Value, String> {
    remove_hub(&host(ctx.roles.wireguard_interface())?, &ctx.dns, purge)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::firewall::tests::TestKernel;
    use crate::executor::{converge::converge_with, tests::ctx};
    use orbit_agent_vpn::fixture;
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
            let input = HubInput::parse(&json!({
                "address": "10.6.0.1/24", "listen_port": port, "peers": [], "dns": {},
                "transport_ports": {"nats": 4222, "agent_nats": 4223, "wireguard": 51820},
            }))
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

        let input = HubInput::parse(&json!({
            "address": "10.6.0.1/24", "listen_port": 51822, "peers": [], "dns": {},
            "transport_ports": {"nats": 4222, "agent_nats": 4223, "wireguard": 51822},
        }))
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
            || Ok(()),
            |roles, ports| kernel.configure(roles, ports),
        )
        .unwrap();
        assert!(listener_open(), "plain converge kept the hub's port open");
    }
}
