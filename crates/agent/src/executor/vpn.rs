//! Composes WireGuard and private DNS with role and firewall changes on the node.

use std::{
    ffi::OsString,
    io::{self, Read, Write},
    path::Path,
};

use orbit_agent_vpn::{
    Host, HubInput, PeerInput, converge_hub, converge_peer, host, parse_peer, remove_hub,
    wireguard_down, wireguard_up,
};
use orbit_proto::ActionError;
use serde_json::{Value, json};

use super::{Context, firewall, role};

fn has_vpn_role(ctx: &Context) -> bool {
    Path::new(&format!("{}/vpn", ctx.roles.role_marks())).exists()
}

/// `vpn.converge`: the hub from the Hub's whole peer list, and the private DNS zone when an older Hub (or a Hub
/// that has not seen this agent report `dns.converge`) still sends it here.
pub fn converge(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let input = HubInput::parse(params)?;
    let sent = firewall::Sent::of(params)?;
    let _role_lock = role::lock(&ctx.roles)?;
    input.validate_dns()?;
    if !has_vpn_role(ctx) {
        return Err("vpn.role_missing: add the vpn role first".into());
    }
    let host = host(ctx.roles.wireguard_interface(), &ctx.roles.prefix)?;
    // The ports are part of what the order sent: `sent` holds them, or the snapshot that replaces them. The listener's own
    // change goes with the step, and anything else in the snapshot waits for the Hub once the tunnel stands.
    let wireguard = move_listener(&host, &input, |step| {
        firewall::moving(&ctx.roles, &sent, step)
    })
    .map_err(firewall::step_failure)?;
    firewall::take(&ctx.roles, &sent)?;
    let mut out = json!({"wireguard": wireguard});
    if let Some(dns) = input.publish_dns(&orbit_agent_vpn::dns::ZoneFile::new(&ctx.roles.state))? {
        out["dns"] = dns;
    }
    Ok(out)
}

/// Converges the hub, with its listener as the step that `moving` runs. That step is over once the interface listens and
/// the firewall admits it. What fails later leaves the interface as it is, so the firewall stays with it.
fn move_listener(
    host: &Host,
    input: &HubInput,
    moving: impl FnOnce(
        &mut dyn FnMut(&mut dyn FnMut() -> Result<(), String>) -> Result<(), String>,
    ) -> Result<(), String>,
) -> Result<Value, String> {
    let mut converged = None;
    moving(&mut |open| {
        let mut opened = false;
        let hub = converge_hub(host, input, |_| {
            open()?;
            opened = true;
            Ok(())
        });
        if let (false, Err(error)) = (opened, &hub) {
            return Err(error.clone());
        }
        converged = Some(hub);
        Ok(())
    })?;
    converged.unwrap_or_else(|| Err("vpn.hub_apply_failed: the step did not run".into()))
}

/// `node.wireguard_converge`: this node's tunnel to the hub and its split DNS.
pub fn node_converge(ctx: &Context, params: &Value) -> Result<Value, String> {
    let input = parse_peer(params)?;
    if has_vpn_role(ctx) {
        return Err(
            "wireguard.node_is_hub: the vpn node's interface is the hub (vpn.converge)".into(),
        );
    }
    let host = host(ctx.roles.wireguard_interface(), &ctx.roles.prefix)?;
    let out = apply_peer(&host, &input, params)?;
    ctx.lan_peers_trigger.notify_one();
    Ok(out)
}

fn apply_peer(host: &Host, input: &PeerInput, params: &Value) -> Result<Value, String> {
    converge_peer(host, input, params)
}

fn prefix() -> String {
    std::env::var("ORBIT_NAME_PREFIX")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| orbit_proto::DEFAULT_NAME_PREFIX.into())
}

/// The interface of `[--interface <name>]`, or the configured one.
fn interface(args: &[OsString], usage: &str) -> Result<String, String> {
    match args {
        [] => Ok(std::env::var("ORBIT_WIREGUARD_INTERFACE")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(prefix)),
        [flag, iface] if flag == "--interface" => Ok(iface
            .to_str()
            .ok_or("WireGuard interface name must be UTF-8")?
            .to_owned()),
        _ => Err(format!("usage: orbit-agent {usage} [--interface <name>]")),
    }
}

/// Configures a peer before the agent can reach NATS.
pub fn wireguard_bootstrap(args: &[OsString]) -> Result<(), String> {
    let iface = interface(args, "wireguard-bootstrap")?;
    wireguard_bootstrap_with(io::stdin().lock(), io::stdout().lock(), |input, params| {
        apply_peer(&host(&iface, &prefix())?, input, params)
    })
}

/// `orbit-agent wireguard-up`, run by `orbit-vpn@<interface>.service` at boot: applies the stored interface, key and
/// split DNS to the kernel in place.
pub fn wireguard_up_command(args: &[OsString]) -> Result<(), String> {
    let host = host(&interface(args, "wireguard-up")?, &prefix())?;
    let out = wireguard_up(&host)?;
    tracing::info!(result = %out, "WireGuard interface up");
    Ok(())
}

/// `orbit-agent wireguard-down`, run when `orbit-vpn@<interface>.service` stops: reverts the split DNS and deletes the
/// interface.
pub fn wireguard_down_command(args: &[OsString]) -> Result<(), String> {
    let host = host(&interface(args, "wireguard-down")?, &prefix())?;
    let out = wireguard_down(&host)?;
    tracing::info!(result = %out, "WireGuard interface down");
    Ok(())
}

fn wireguard_bootstrap_with(
    input: impl Read,
    mut output: impl Write,
    converge: impl FnOnce(&PeerInput, &Value) -> Result<Value, String>,
) -> Result<(), String> {
    let params = serde_json::from_reader(input)
        .map_err(|error| format!("wireguard.input_invalid: {error}"))?;
    let input = parse_peer(&params)?;
    let result = converge(&input, &params)?;
    writeln!(output, "{result}")
        .map_err(|error| format!("write WireGuard bootstrap result: {error}"))
}

/// Stops the hub after the `vpn` role has been removed. The private DNS stays: it belongs to the `dns` role.
pub fn role_removed(ctx: &Context, purge: bool) -> Result<Value, String> {
    remove_hub(
        &host(ctx.roles.wireguard_interface(), &ctx.roles.prefix)?,
        purge,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::firewall::tests::TestKernel;
    use crate::executor::{converge::converge_with, tests::ctx};
    use orbit_agent_vpn::fixture;
    use orbit_firewall::nft::{Expr, Verdict};
    use orbit_proto::firewall::PolicyMode;

    /// The Hub's transport ports as the orders below carry them.
    fn ports(wireguard: u16) -> orbit_proto::firewall::TransportPorts {
        orbit_proto::firewall::TransportPorts {
            wireguard: std::num::NonZeroU16::new(wireguard),
            ..orbit_proto::firewall::TransportPorts::bootstrap(
                std::num::NonZeroU16::new(4223).unwrap(),
            )
        }
    }

    #[test]
    fn wireguard_bootstrap_reads_and_writes_json() {
        let fixture = fixture::Fixture::new("orbit");
        let input = json!({
            "address": "10.6.0.2/24",
            "hub": {
                "public_key": "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=",
                "endpoint": "198.51.100.1:51820",
                "allowed_ips": "10.6.0.0/24"
            },
            "dns": {"server": "10.6.0.1", "domains": ["orbit"]}
        });
        let mut output = Vec::new();
        wireguard_bootstrap_with(
            input.to_string().as_bytes(),
            &mut output,
            |input, params| apply_peer(&fixture.host, input, params),
        )
        .unwrap();
        let line = std::str::from_utf8(&output).unwrap();
        assert_eq!(line.lines().count(), 1);
        let reply: Value = serde_json::from_str(line).unwrap();
        assert_eq!(reply["public_key"], fixture::public());
        assert!(fixture.host.config().is_file());
    }

    #[test]
    fn vpn_converge_changes_the_listener_and_firewall_without_a_rule_mutation() {
        let fixture = fixture::Fixture::new("orbit");
        let dir = tempfile::tempdir().unwrap();
        let mut roles = super::super::roles::tests::settings("orbit");
        roles.state = dir.path().to_str().unwrap().into();
        TestKernel::install_vpn(&roles);
        let kernel = TestKernel::with_wireguard_config(fixture.host.config());
        kernel.restore(&roles, || Ok(PolicyMode::Enforce)).unwrap();

        let run = |port| {
            let input = HubInput::parse(&json!({
                "address": "10.6.0.1/24", "listen_port": port, "peers": [], "dns": {},
                "transport_ports": {"nats": 4222, "agent_nats": 4223, "wireguard": 51820},
            }))
            .unwrap();
            let sent = kernel.next(&roles, ports(51820));
            kernel
                .moving(&roles, &sent, |open| {
                    converge_hub(&fixture.host, &input, |_| {
                        let config = std::fs::read_to_string(fixture.host.config()).unwrap();
                        assert!(config.contains(&format!("ListenPort = {port}\n")));
                        open()
                    })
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
    }

    /// The order of a Hub that sends snapshots keeps `transport_ports`, which every agent's [`HubInput`] requires.
    #[test]
    fn vpn_converge_takes_the_snapshot_beside_the_required_ports() {
        let fixture = fixture::Fixture::new("orbit");
        let dir = tempfile::tempdir().unwrap();
        let mut roles = super::super::roles::tests::settings("orbit");
        roles.state = dir.path().to_str().unwrap().into();
        TestKernel::install_vpn(&roles);
        let kernel = TestKernel::with_wireguard_config(fixture.host.config());
        kernel.restore(&roles, || Ok(PolicyMode::Enforce)).unwrap();
        let ports = orbit_proto::firewall::TransportPorts::bootstrap(
            std::num::NonZeroU16::new(4223).unwrap(),
        );
        let snapshot = orbit_proto::firewall::Snapshot::new(3, Vec::new(), ports, Vec::new());
        let params = json!({
            "address": "10.6.0.1/24", "listen_port": 51821, "peers": [], "dns": {},
            "transport_ports": {"nats": 4999, "agent_nats": 4999, "wireguard": 51820},
            orbit_proto::firewall::SNAPSHOT_PARAM: snapshot,
        });
        let input = HubInput::parse(&params).unwrap();
        let sent = firewall::Sent::of(&params).unwrap();
        kernel
            .moving(&roles, &sent, |open| {
                converge_hub(&fixture.host, &input, |_| open())
            })
            .unwrap();
        assert_eq!(kernel.applied(&roles), None, "the step takes only its own");
        kernel.send(&roles, &sent).unwrap();
        assert_eq!(kernel.applied(&roles), Some(snapshot.applied()));
    }

    /// The boot unit fails after the interface moved to the new port. The firewall stays with the interface.
    #[test]
    fn a_converge_that_fails_after_the_listener_moved_leaves_it_open() {
        let fixture = fixture::Fixture::new("orbit");
        let dir = tempfile::tempdir().unwrap();
        let mut roles = super::super::roles::tests::settings("orbit");
        roles.state = dir.path().to_str().unwrap().into();
        TestKernel::install_vpn(&roles);
        let kernel = TestKernel::with_wireguard_config(fixture.host.config());
        kernel.restore(&roles, || Ok(PolicyMode::Enforce)).unwrap();
        let input = HubInput::parse(&json!({
            "address": "10.6.0.1/24", "listen_port": 51821, "peers": [], "dns": {},
            "transport_ports": {"nats": 4222, "agent_nats": 4223, "wireguard": 51821},
        }))
        .unwrap();
        let sent = kernel.next(&roles, ports(51821));
        let converge = || {
            move_listener(&fixture.host, &input, |step| {
                kernel.moving(&roles, &sent, step)
            })
        };
        let text = || orbit_firewall::format::ruleset(&kernel.ruleset());
        // Before it moved, a failure leaves the firewall alone.
        let before = text();
        fixture.kernel.fail("configure");
        converge().unwrap_err();
        fixture.kernel.unfail("configure");
        assert_eq!(text(), before);

        fixture.flag("start-failure");
        let error = converge().unwrap_err();
        assert!(error.starts_with("vpn.hub_start_failed"), "{error}");
        assert_eq!(fixture.kernel.listen_port("orbit"), Some(51821));
        assert!(
            text().contains("udp dport 51821 counter accept"),
            "{}",
            text()
        );
        kernel.reboot();
        kernel
            .restore(&roles, || panic!("the mode is known"))
            .unwrap();
        assert!(text().contains("udp dport 51821 counter accept"));
    }

    #[test]
    fn plain_node_converge_keeps_the_hubs_listener_open() {
        let fixture = fixture::Fixture::new("orbit");
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ctx();
        ctx.roles.state = dir.path().to_str().unwrap().into();
        TestKernel::install_vpn(&ctx.roles);
        let kernel = TestKernel::with_wireguard_config(fixture.host.config());
        kernel
            .restore(&ctx.roles, || Ok(PolicyMode::Enforce))
            .unwrap();

        let input = HubInput::parse(&json!({
            "address": "10.6.0.1/24", "listen_port": 51822, "peers": [], "dns": {},
            "transport_ports": {"nats": 4222, "agent_nats": 4223, "wireguard": 51822},
        }))
        .unwrap();
        let sent = kernel.next(&ctx.roles, ports(51822));
        kernel
            .moving(&ctx.roles, &sent, |open| {
                converge_hub(&fixture.host, &input, |_| open())
            })
            .unwrap();
        kernel.send(&ctx.roles, &sent).unwrap();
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
            |_, _| unreachable!(),
            |roles, sent| Ok(kernel.send(roles, sent)?),
        )
        .unwrap();
        assert!(listener_open(), "plain converge kept the hub's port open");
    }
}
