// Ported from the old Orbit agent's crates/firewall/src/policy_tests.rs; the whole-policy, shadow and would-drop cases
// went with the code they tested.

use serde_json::json;

use super::*;
use crate::nft::Verdict as V;

#[expect(
    clippy::needless_pass_by_value,
    reason = "every caller passes a json! literal"
)]
fn rule(extra: serde_json::Value) -> serde_json::Value {
    let mut r = json!({"comment": "orbit:x", "action": "accept"});
    r.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    r
}

fn parsed(value: serde_json::Value) -> Rule {
    serde_json::from_value(value).unwrap()
}

#[test]
fn the_rule_shape_is_checked_field_by_field() {
    let ok = |hook: Hook, value: serde_json::Value| {
        serde_json::from_value::<Rule>(value).is_ok_and(|r| r.check(hook).is_ok())
    };
    // Accepted.
    assert!(ok(
        Hook::INPUT,
        rule(json!({"saddr": "10.45.0.0/24", "protocol": "tcp", "dport": "6000:6100"}))
    ));
    assert!(ok(Hook::INPUT, rule(json!({"saddr": "fd00::/8"}))));
    assert!(ok(Hook::INPUT, rule(json!({"saddr": "0.0.0.0/0"}))));
    assert!(ok(
        Hook::FORWARD,
        rule(json!({"not_iifname": ["docker0", "br-*"]}))
    ));
    assert!(ok(
        Hook::FORWARD,
        rule(
            json!({"action": "drop", "original": {"protocol": "tcp", "dport": "8080", "saddr": "203.0.113.0/24"}})
        )
    ));
    // Refused.
    for bad in [
        rule(json!({"comment": ""})),
        rule(json!({"comment": "has \"quote\""})),
        rule(json!({"comment": "x".repeat(97)})),
        rule(json!({"not_iifname": ["much-too-long-name"]})),
        rule(json!({"not_iifname": ["bad name"]})),
        rule(json!({"dport": "22"})),
        rule(json!({"protocol": "tcp", "dport": "0"})),
        rule(json!({"protocol": "tcp", "dport": "022"})),
        rule(json!({"protocol": "tcp", "dport": "9:9"})),
        rule(json!({"protocol": "tcp", "dport": "70000"})),
        rule(json!({"protocol": "icmp"})),
        rule(json!({"saddr": "10.45.0.1/24"})),
        rule(json!({"saddr": "10.45.0.0/"})),
        rule(json!({"saddr": "10.45.0.0/0"})),
        rule(json!({"original": {"protocol": "tcp", "dport": "80"}})),
        rule(json!({"unknown": 1})),
    ] {
        let shown = bad.to_string();
        assert!(!ok(Hook::INPUT, bad), "{shown}");
    }
    for table in ["", "Orbit", "1table", "with-dash", &"t".repeat(65)] {
        assert_eq!(render(table, &[], &[]), Err(INVALID), "{table}");
    }
    let many = vec![Rule::new("orbit:x", Action::Accept); MAX_RULES + 1];
    assert_eq!(render("orbit_firewall", &many, &[]), Err(INVALID));
}

#[test]
fn ports_and_cidrs_parse_only_canonical_forms() {
    assert_eq!(port_range("22"), Some((22, 22)));
    assert_eq!(port_range("1:65535"), Some((1, 65535)));
    for bad in [
        "", "0", "65536", "a", "5:4", "5:5", ":5", "5:", "1:2:3", "+5",
    ] {
        assert_eq!(port_range(bad), None, "{bad}");
    }
    assert_eq!(cidr("10.0.0.0/8").map(|(_, b)| b), Some(8));
    assert_eq!(cidr("10.0.0.7").map(|(_, b)| b), Some(32));
    assert_eq!(cidr("fe80::/10").map(|(_, b)| b), Some(10));
    assert_eq!(cidr("0.0.0.0/0").map(|(_, b)| b), Some(0));
    assert_eq!(cidr("::/0").map(|(_, b)| b), Some(0));
    for bad in [
        "10.0.0.1/8",
        "10.0.0.0/33",
        "10.0.0.0/0",
        "fe80::1/10",
        "x",
        "10.0.0.0/08x",
        "10.0.0.0/-1",
    ] {
        assert_eq!(cidr(bad), None, "{bad}");
    }
}

fn comments(rs: &Ruleset, chain: &str) -> Vec<String> {
    rs.rules
        .iter()
        .filter(|r| r.chain == chain)
        .map(|r| r.comment.clone())
        .collect()
}

#[test]
fn the_floor_comes_first_and_the_chains_accept_by_policy() {
    let input = [
        parsed(rule(
            json!({"comment": "orbit:rule-1", "action": "drop", "protocol": "tcp", "dport": "9000"}),
        )),
        parsed(rule(json!({"comment": "orbit:rule-2"}))),
    ];
    let forward = [parsed(rule(
        json!({"comment": "orbit:rule-1", "action": "drop",
        "original": {"protocol": "tcp", "dport": "9000"}}),
    ))];
    let rs = render("orbit_firewall", &input, &forward).unwrap();
    assert_eq!(
        rs.chains,
        vec![
            Chain {
                name: "input".into(),
                base: Some((Hook::INPUT, 0, false))
            },
            Chain {
                name: "forward".into(),
                base: Some((Hook::FORWARD, -1, false))
            },
        ]
    );
    assert_eq!(
        comments(&rs, "input"),
        [
            "floor:loopback",
            "floor:established",
            "orbit:rule-1",
            "orbit:rule-2"
        ]
    );
    assert_eq!(
        comments(&rs, "forward"),
        ["floor:established", "orbit:rule-1"]
    );
    let deny = rs
        .rules
        .iter()
        .find(|r| r.comment == "orbit:rule-1")
        .unwrap();
    assert_eq!(deny.exprs.last(), Some(&Expr::Verdict(V::Drop)));
    assert_eq!(rs.comment, table_comment(&hash(&input, &forward)));
}

#[test]
fn a_rule_renders_its_matches_in_a_fixed_order() {
    let r = parsed(rule(json!({
        "action": "drop", "not_iifname": ["br-*"], "saddr": "203.0.113.0/24", "protocol": "udp", "dport": "1000:2000",
    })));
    assert_eq!(
        matches(&r),
        vec![
            meta(MetaKey::IIFNAME),
            cmp(CmpOp::NEQ, b"br-".to_vec()),
            meta(MetaKey::NFPROTO),
            cmp(CmpOp::EQ, [2]),
            Expr::Payload {
                dreg: R,
                base: Base::NETWORK,
                offset: 12,
                len: 4
            },
            Expr::Bitwise {
                reg: R,
                mask: vec![255, 255, 255, 0],
                xor: vec![0; 4]
            },
            cmp(CmpOp::EQ, vec![203, 0, 113, 0]),
            meta(MetaKey::L4PROTO),
            cmp(CmpOp::EQ, [17]),
            Expr::Payload {
                dreg: R,
                base: Base::TRANSPORT,
                offset: 2,
                len: 2
            },
            cmp(CmpOp::GTE, 1000u16.to_be_bytes()),
            cmp(CmpOp::LTE, 2000u16.to_be_bytes()),
        ]
    );
}

#[test]
fn a_whole_family_source_matches_every_address_of_that_family() {
    let r = parsed(rule(json!({"saddr": "::/0"})));
    assert_eq!(
        matches(&r),
        vec![
            meta(MetaKey::NFPROTO),
            cmp(CmpOp::EQ, [10]),
            Expr::Payload {
                dreg: R,
                base: Base::NETWORK,
                offset: 8,
                len: 16
            },
            Expr::Bitwise {
                reg: R,
                mask: vec![0; 16],
                xor: vec![0; 16]
            },
            cmp(CmpOp::EQ, vec![0; 16]),
        ]
    );
}

#[test]
fn a_container_rule_matches_the_original_tuple_after_dnat() {
    let o = Original {
        protocol: Protocol::Tcp,
        dport: "8080".into(),
        saddr: Some("198.51.100.7".into()),
    };
    let e = original(&o);
    assert_eq!(
        e[0],
        Expr::Ct {
            dreg: R,
            key: CtKey::STATUS,
            direction: None
        }
    );
    assert!(e.contains(&Expr::Ct {
        dreg: R,
        key: CtKey::PROTO_DST,
        direction: Some(0)
    }));
    assert!(e.contains(&cmp(CmpOp::EQ, 8080u16.to_be_bytes())));
    assert!(e.contains(&Expr::Ct {
        dreg: R,
        key: CtKey::SRC_IP,
        direction: Some(0)
    }));
    assert_eq!(
        e.last(),
        Some(&cmp(CmpOp::EQ, vec![198, 51, 100, 7])),
        "a host address needs no mask"
    );
}

#[test]
fn the_hash_is_the_rules_identity() {
    let a = [parsed(rule(json!({})))];
    let b = [parsed(rule(json!({"action": "drop"})))];
    assert_eq!(hash(&a, &[]), hash(&a, &[]));
    assert_ne!(hash(&a, &[]), hash(&b, &[]));
    assert_ne!(hash(&a, &[]), hash(&[], &a), "the hook is part of it");
    assert_eq!(hash(&a, &[]).len(), 64);
}

#[test]
fn a_rule_reads_back_as_the_live_shape_it_was_written_from() {
    let written = parsed(rule(json!({
        "action": "drop", "saddr": "203.0.113.0/24", "protocol": "udp", "dport": "1000:2000",
    })));
    let mut exprs = matches(&written);
    exprs.push(Expr::Counter);
    exprs.push(Expr::Verdict(V::Drop));
    assert_eq!(
        describe("input", "orbit:rule-9", &exprs),
        Some(LiveRule {
            action: "deny".into(),
            protocol: "udp".into(),
            port: "1000:2000".into(),
            destination: "any".into(),
            source_port: "any".into(),
            source: "203.0.113.0/24".into(),
            direction: "in".into(),
            in_interface: None,
            out_interface: None,
            family: Some("v4".into()),
            comment: "orbit:rule-9".into(),
        })
    );
    let mut exprs = Vec::from(ifname(MetaKey::OIFNAME, "br-*", CmpOp::EQ));
    exprs.push(Expr::Verdict(V::Accept));
    let live = describe("forward", "orbit:x", &exprs).unwrap();
    assert_eq!(
        (
            live.out_interface.as_deref(),
            live.direction.as_str(),
            live.port.as_str()
        ),
        (Some("br-*"), "fwd", "any")
    );
}

#[test]
fn the_floor_and_container_twins_are_not_live_rules() {
    let forward = [parsed(rule(
        json!({"comment": "orbit:rule-3", "original": {"protocol": "tcp", "dport": "8080"}}),
    ))];
    let rs = render("orbit_firewall", &[], &forward).unwrap();
    let described: Vec<_> = rs
        .rules
        .iter()
        .filter_map(|r| describe(&r.chain, &r.comment, &r.exprs))
        .collect();
    assert!(described.is_empty(), "{described:?}");
}

#[test]
fn enforce_mode_uses_default_drop_and_docker_dnat_guardrails() {
    let mut host = HostPolicy::enforce();
    host.ssh_ports = vec![22, 2222];
    host.wireguard_interface = Some("orbit".into());
    host.wireguard_ports = vec![51820];
    host.incus_bridge = Some("orbitinst0".into());
    host.bridge_input_ports = vec![3128, 1025, 8443];
    host.role_ports = vec![
        ServicePort {
            label: "nats".into(),
            protocol: Protocol::Tcp,
            port: 4222,
        },
        ServicePort {
            label: "http".into(),
            protocol: Protocol::Tcp,
            port: 80,
        },
        ServicePort {
            label: "https".into(),
            protocol: Protocol::Tcp,
            port: 443,
        },
    ];
    let op_in = [parsed(rule(json!({
        "comment": "orbit:rule-7",
        "action": "accept",
        "saddr": "198.51.100.4",
        "protocol": "tcp",
        "dport": "5432"
    })))];
    let op_fwd = [parsed(rule(json!({
        "comment": "orbit:rule-7",
        "action": "accept",
        "not_iifname": ["docker0", "br-*"],
        "original": {"protocol": "tcp", "dport": "5432", "saddr": "198.51.100.4"}
    })))];

    let rs = render_with_policy("orbit_firewall", &op_in, &op_fwd, &host).unwrap();

    // Both base chains enforce default-drop (`drop = true`).
    assert_eq!(
        rs.chains,
        vec![
            Chain {
                name: "input".into(),
                base: Some((Hook::INPUT, 0, true)),
            },
            Chain {
                name: "forward".into(),
                base: Some((Hook::FORWARD, -1, true)),
            },
        ]
    );

    // Input ordering: lockout floor -> operator rules -> WireGuard/bridge/role floor.
    let in_comments = comments(&rs, "input");
    let op_idx = in_comments
        .iter()
        .position(|c| c == "orbit:rule-7")
        .unwrap();
    let ssh_idx = in_comments.iter().position(|c| c == "floor:ssh").unwrap();
    let wg_if_idx = in_comments
        .iter()
        .position(|c| c == "floor:wireguard-if")
        .unwrap();
    let bridge_idx = in_comments
        .iter()
        .position(|c| c == "floor:bridge-service")
        .unwrap();
    let nats_idx = in_comments
        .iter()
        .position(|c| c == "floor:role-nats")
        .unwrap();
    assert!(
        ssh_idx < op_idx,
        "lockout floor must precede operator rules"
    );
    assert!(
        op_idx < wg_if_idx && wg_if_idx < bridge_idx && bridge_idx < nats_idx,
        "operator rules must precede broad interface/role floor: {in_comments:?}"
    );
    assert!(in_comments.contains(&"floor:loopback".into()));
    assert!(in_comments.contains(&"floor:established".into()));
    assert!(in_comments.contains(&"floor:invalid".into()));
    assert!(in_comments.contains(&"floor:icmp".into()));
    assert!(in_comments.contains(&"floor:icmpv6".into()));
    assert!(in_comments.contains(&"floor:dhcp".into()));
    assert!(in_comments.contains(&"floor:dhcpv6".into()));
    assert!(in_comments.contains(&"floor:wireguard".into()));
    assert!(in_comments.contains(&"floor:bridge-dhcp".into()));
    assert_eq!(
        in_comments
            .iter()
            .filter(|c| c.as_str() == "floor:bridge-service")
            .count(),
        3,
        "orbit-proxy (3128), Mailpit (1025), and Caddy (8443)"
    );

    // Forward ordering and Docker DNAT guardrails.
    let fwd_comments = comments(&rs, "forward");
    assert_eq!(
        fwd_comments
            .iter()
            .filter(|name| !name.starts_with("floor:docker-"))
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [
            "floor:established",
            "floor:invalid",
            "floor:emergency-wireguard",
            "orbit:rule-7",
            "floor:bridge-docker",
            "floor:bridge-docker",
            "floor:bridge-private-tcp",
            "floor:bridge-private-tcp",
            "floor:bridge-private-tcp",
            "floor:bridge-wireguard",
            "floor:wireguard-docker-dnat",
            "floor:wireguard-docker-dnat",
            "floor:wireguard-forward",
            "floor:role-dnat-nats",
            "floor:role-dnat-http",
            "floor:role-dnat-https",
        ]
    );

    // Verify WireGuard -> Docker rule explicitly requires `ct status dnat` (never raw container access)
    // and that no floor rule opens port 5432 to WAN.
    let wg_docker: Vec<_> = rs
        .rules
        .iter()
        .filter(|r| r.chain == "forward" && r.comment == "floor:wireguard-docker-dnat")
        .collect();
    assert_eq!(wg_docker.len(), 2);
    for r in wg_docker {
        assert!(
            r.exprs.contains(&Expr::Ct {
                dreg: R,
                key: CtKey::STATUS,
                direction: None,
            }),
            "wireguard-docker-dnat must match ct status dnat"
        );
    }
    let db_port_bytes = 5432u16.to_be_bytes().to_vec();
    for r in rs.rules.iter().filter(|r| r.comment.starts_with("floor:")) {
        assert!(
            !r.exprs
                .iter()
                .any(|e| matches!(e, Expr::Cmp { data, .. } if data == &db_port_bytes)),
            "floor rule {} must never open DB port 5432 directly",
            r.comment
        );
    }

    // Read-back hides all `floor:*` rules and forward DNAT twins, showing only operator input rule.
    let live: Vec<_> = rs
        .rules
        .iter()
        .filter_map(|r| describe(&r.chain, &r.comment, &r.exprs))
        .collect();
    assert_eq!(live.len(), 1, "{live:?}");
    assert_eq!(live[0].comment, "orbit:rule-7");
    assert_eq!(live[0].port, "5432");
    assert_eq!(live[0].source, "198.51.100.4");

    // HostPolicy changes change the table hash so converge detects drift.
    let mut changed = host.clone();
    changed.bridge_input_ports.push(1125);
    assert_ne!(
        hash_with_policy(&op_in, &op_fwd, &host),
        hash_with_policy(&op_in, &op_fwd, &changed)
    );
}

#[test]
fn host_policy_validation_rejects_bad_interfaces_and_empty_ssh() {
    let mut no_ssh = HostPolicy::enforce();
    no_ssh.ssh_ports.clear();
    assert_eq!(
        render_with_policy("orbit_firewall", &[], &[], &no_ssh),
        Err(INVALID)
    );

    let mut bad_if = HostPolicy::enforce();
    bad_if.incus_bridge = Some("br-*".into());
    assert_eq!(
        render_with_policy("orbit_firewall", &[], &[], &bad_if),
        Err(INVALID)
    );

    let mut zero_port = HostPolicy::enforce();
    zero_port.bridge_input_ports = vec![0];
    assert_eq!(
        render_with_policy("orbit_firewall", &[], &[], &zero_port),
        Err(INVALID)
    );
}

#[test]
fn rejects_retired_operator_rule_fields() {
    for (field, value) in [
        ("family", serde_json::json!("ip")),
        ("iifname", serde_json::json!("eth0")),
        ("oifname", serde_json::json!("eth0")),
        ("not_oifname", serde_json::json!(["eth0"])),
        ("daddr", serde_json::json!("192.0.2.1")),
        ("sport", serde_json::json!("5432")),
    ] {
        let mut rule = serde_json::json!({"comment": "unmanaged", "action": "drop"});
        rule[field] = value;
        let error = serde_json::from_value::<Rule>(rule).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("unknown field `{field}`"))
        );
    }
}

#[test]
fn lan_database_forwarding_requires_original_private_destination_and_source_subnet() {
    let mut policy = HostPolicy::enforce();
    let address = std::net::Ipv4Addr::new(192, 168, 6, 40);
    policy.lan_databases.push(LanDatabase {
        address,
        port: std::num::NonZeroU16::new(5432).unwrap(),
    });
    let rules = floor_after("forward", &policy);
    let database_rules: Vec<_> = rules
        .iter()
        .filter(|(comment, _, _)| comment == "floor:lan-database")
        .collect();
    assert_eq!(database_rules.len(), 2);
    for (_, expressions, _) in database_rules {
        assert!(expressions.contains(&Expr::Ct {
            dreg: R,
            key: CtKey::DST_IP,
            direction: Some(0)
        }));
        assert!(expressions.contains(&Expr::Ct {
            dreg: R,
            key: CtKey::SRC_IP,
            direction: Some(0)
        }));
        assert!(expressions.contains(&cmp(CmpOp::EQ, address.octets())));
        assert!(expressions.contains(&cmp(CmpOp::EQ, [192, 168, 6, 0])));
        assert!(expressions.contains(&cmp(CmpOp::EQ, 5432u16.to_be_bytes())));
    }
}

#[test]
fn lan_peer_input_rule_emits_32_for_private_ipv4_and_ignores_non_private() {
    let mut policy = HostPolicy::enforce();
    let private_source = std::net::Ipv4Addr::new(192, 168, 6, 11);
    let public_source = std::net::Ipv4Addr::new(203, 0, 113, 11);
    let port = std::num::NonZeroU16::new(8444).unwrap();
    policy.lan_peers.push(LanPeerPort {
        source: private_source,
        port,
    });
    policy.lan_peers.push(LanPeerPort {
        source: public_source,
        port,
    });
    let rules = floor_after("input", &policy);
    let peer_rules: Vec<_> = rules
        .iter()
        .filter(|(comment, _, _)| comment == "floor:lan-peer")
        .collect();
    assert_eq!(peer_rules.len(), 1, "only private IPv4 peers emit a rule");
    let (_, exprs, action) = &peer_rules[0];
    assert_eq!(*action, Action::Accept);
    assert!(exprs.contains(&cmp(CmpOp::EQ, private_source.octets())));
    assert!(exprs.contains(&cmp(CmpOp::EQ, [Protocol::Tcp.number()])));
    assert!(exprs.contains(&cmp(CmpOp::EQ, 8444u16.to_be_bytes())));
    assert!(!exprs.contains(&cmp(CmpOp::EQ, public_source.octets())));
    // Exact /32 host match needs no Bitwise mask expression.
    assert!(
        !exprs.iter().any(|e| matches!(e, Expr::Bitwise { .. })),
        "exact /32 source match should not emit a subnet mask: {exprs:?}"
    );
}

/// An address no policy names.
pub(super) const SOMEONE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 9));

/// Evaluate the packet fields used by the floor against the rendered expressions, in chain order.
#[derive(Clone)]
pub(super) struct Packet<'a> {
    pub ingress: &'a str,
    pub egress: &'a str,
    /// Of the family of `destination`.
    pub source: IpAddr,
    pub destination: IpAddr,
    pub protocol: Protocol,
    pub dport: u16,
    pub state: u32,
    pub status: u32,
    pub direction: u8,
    pub mark: u32,
}

impl Packet<'_> {
    pub(super) fn verdict(&self, rs: &Ruleset, chain: &str) -> V {
        let mut network = [0; 40];
        let family = match self.destination {
            IpAddr::V4(ip) => {
                network[16..20].copy_from_slice(&ip.octets());
                crate::nft::NFPROTO_IPV4
            }
            IpAddr::V6(ip) => {
                // Bytes at the IPv4 daddr offset must never be treated as an IPv4 destination.
                network[16..20].copy_from_slice(&[169, 254, 1, 1]);
                network[24..40].copy_from_slice(&ip.octets());
                crate::nft::NFPROTO_IPV6
            }
        };
        match self.source {
            IpAddr::V4(ip) => network[12..16].copy_from_slice(&ip.octets()),
            IpAddr::V6(ip) => network[8..24].copy_from_slice(&ip.octets()),
        }
        let mut transport = [0; 4];
        transport[2..].copy_from_slice(&self.dport.to_be_bytes());
        for rule in rs.rules.iter().filter(|r| r.chain == chain) {
            let mut reg = Vec::new();
            for expr in &rule.exprs {
                match expr {
                    Expr::Meta { key, .. } => match *key {
                        MetaKey::IIFNAME | MetaKey::OIFNAME => {
                            let name = if *key == MetaKey::IIFNAME {
                                self.ingress
                            } else {
                                self.egress
                            };
                            reg = name.as_bytes().to_vec();
                            reg.resize(16, 0);
                        }
                        MetaKey::MARK => reg = self.mark.to_ne_bytes().to_vec(),
                        MetaKey::NFPROTO => reg = vec![family],
                        MetaKey::L4PROTO => reg = vec![self.protocol.number()],
                        _ => panic!("unexpected {expr:?}"),
                    },
                    Expr::Ct {
                        key: CtKey::DIRECTION,
                        ..
                    } => reg = vec![self.direction],
                    Expr::Ct {
                        key: CtKey::DST_IP, ..
                    } => reg = network[16..20].to_vec(),
                    Expr::Ct {
                        key: CtKey::SRC_IP, ..
                    } => reg = network[12..16].to_vec(),
                    Expr::Ct {
                        key: CtKey::SRC_IP6,
                        ..
                    } => reg = network[8..24].to_vec(),
                    // No test packet comes from Docker's translation of another port or protocol.
                    Expr::Ct {
                        key: CtKey::PROTOCOL,
                        ..
                    } => reg = vec![self.protocol.number()],
                    Expr::Ct {
                        key: CtKey::PROTO_DST,
                        ..
                    } => reg = transport[2..].to_vec(),
                    Expr::Ct { key, .. } => {
                        reg = match *key {
                            CtKey::STATE => self.state,
                            CtKey::STATUS => self.status,
                            _ => panic!("unexpected {expr:?}"),
                        }
                        .to_ne_bytes()
                        .to_vec();
                    }
                    Expr::Payload {
                        base, offset, len, ..
                    } => {
                        let header = if *base == Base::NETWORK {
                            network.as_slice()
                        } else {
                            transport.as_slice()
                        };
                        let start = usize::try_from(*offset).unwrap();
                        let end = start + usize::try_from(*len).unwrap();
                        reg = header[start..end].to_vec();
                    }
                    Expr::Bitwise { mask, xor, .. } => {
                        for ((b, mask), xor) in reg.iter_mut().zip(mask).zip(xor) {
                            *b = (*b & mask) ^ xor;
                        }
                    }
                    Expr::Cmp { op, data, .. } => {
                        let value = &reg[..data.len()];
                        if !match *op {
                            CmpOp::EQ => value == data,
                            CmpOp::NEQ => value != data,
                            CmpOp::GTE => value >= data.as_slice(),
                            CmpOp::LTE => value <= data.as_slice(),
                            _ => panic!("unexpected {expr:?}"),
                        } {
                            break;
                        }
                    }
                    Expr::Lookup { set, .. } => {
                        let admits = |(name, element): &(String, crate::nft::Element)| {
                            name == set && reg[..element.key.len()] == element.key
                        };
                        if !rs.elements.iter().any(admits) {
                            break;
                        }
                    }
                    Expr::Counter => {}
                    Expr::Verdict(v) => return v.clone(),
                    Expr::SetMark | Expr::Record { .. } | Expr::Other(_) => {
                        panic!("unexpected {expr:?}")
                    }
                }
            }
        }
        let (_, _, drop) = rs
            .chains
            .iter()
            .find(|c| c.name == chain)
            .unwrap()
            .base
            .unwrap();
        if drop { V::Drop } else { V::Accept }
    }
}

#[test]
fn docker_bridge_policy_allows_replies_hairpin_dns_and_public_egress() {
    let mut host = HostPolicy::enforce();
    host.incus_bridge = Some("incus0".into());
    host.wireguard_interface = Some("wg0".into());
    host.role_ports.push(ServicePort {
        label: "https".into(),
        protocol: Protocol::Tcp,
        port: 443,
    });
    let rs = render_with_policy("test", &[], &[], &host).unwrap();
    let mut packet = Packet {
        ingress: "docker0",
        egress: "eth0",
        source: SOMEONE,
        destination: "192.168.6.1".parse().unwrap(),
        protocol: Protocol::Tcp,
        dport: 53,
        state: 8,
        status: 0,
        direction: 0,
        mark: 0,
    };
    for ingress in ["docker0", "br-ci"] {
        packet.ingress = ingress;
        for (egress, ip, port, verdict) in [
            ("wg0", "8.8.8.8", 443, V::Drop),
            ("wg0", "192.168.6.1", 53, V::Drop),
            ("incus0", "192.168.6.1", 53, V::Drop),
            ("docker0", "172.18.0.2", 5432, V::Accept),
            ("br-ci", "fd00::2", 80, V::Accept),
            ("eth0", "169.254.169.254", 80, V::Drop),
            ("eth0", "169.254.169.254", 53, V::Drop),
            ("eth0", "febf::1", 53, V::Drop),
            ("eth0", "fe80::1", 80, V::Drop),
            ("eth0", "192.168.6.10", 80, V::Drop),
            ("eth0", "10.0.0.5", 5432, V::Drop),
            ("eth0", "172.31.255.255", 443, V::Drop),
            ("eth0", "172.32.0.1", 443, V::Accept),
            ("eth0", "100.64.0.1", 443, V::Drop),
            ("eth0", "100.127.255.254", 80, V::Drop),
            ("eth0", "100.63.255.254", 443, V::Accept),
            ("eth0", "100.128.0.1", 443, V::Accept),
            ("eth0", "127.0.0.1", 80, V::Drop),
            ("eth0", "0.0.0.1", 80, V::Drop),
            ("eth0", "198.18.0.1", 80, V::Drop),
            ("eth0", "198.19.255.254", 443, V::Drop),
            ("eth0", "198.20.0.1", 443, V::Accept),
            ("eth0", "fd00::5", 5432, V::Drop),
            ("eth0", "::1", 80, V::Drop),
            ("eth0", "192.168.6.1", 53, V::Accept),
            ("eth0", "100.64.0.1", 53, V::Accept),
            ("eth0", "fd12::1", 53, V::Accept),
            ("eth0", "1.1.1.1", 443, V::Accept),
            ("eth0", "2606:4700:4700::1111", 443, V::Accept),
        ] {
            packet.egress = egress;
            packet.destination = ip.parse().unwrap();
            packet.dport = port;
            for protocol in [Protocol::Tcp, Protocol::Udp] {
                packet.protocol = protocol;
                assert_eq!(
                    packet.verdict(&rs, "forward"),
                    verdict,
                    "{ingress} -> {egress} {ip} {protocol:?}/{port}"
                );
            }
        }
        packet.protocol = Protocol::Tcp;
        for port in [22, 443] {
            packet.dport = port;
            assert_eq!(
                packet.verdict(&rs, "input"),
                V::Drop,
                "{ingress} -> host:{port}"
            );
        }
    }

    packet.ingress = "eth0";
    for port in [22, 443] {
        packet.dport = port;
        assert_eq!(packet.verdict(&rs, "input"), V::Accept);
    }
    packet.egress = "br-db";
    packet.ingress = "incus0";
    packet.dport = 5432;
    assert_eq!(packet.verdict(&rs, "forward"), V::Accept);
    packet.ingress = "wg0";
    assert_eq!(packet.verdict(&rs, "forward"), V::Drop);
    packet.status = 1 << 5; // IPS_DST_NAT
    assert_eq!(packet.verdict(&rs, "forward"), V::Accept);
    packet.ingress = "br-db";
    for egress in ["wg0", "incus0", "eth0"] {
        packet.egress = egress;
        packet.destination = "192.168.6.10".parse().unwrap();
        for state in [2, 4] {
            // established, related
            packet.state = state;
            assert_eq!(packet.verdict(&rs, "forward"), V::Accept);
        }
    }
}

#[test]
fn configured_trusted_interfaces_take_precedence_over_the_docker_name_pattern() {
    let mut host = HostPolicy::enforce();
    host.incus_bridge = Some("br-incus".into());
    host.wireguard_interface = Some("br-vpn".into());
    let rs = render_with_policy("test", &[], &[], &host).unwrap();
    let mut packet = Packet {
        ingress: "br-ci",
        egress: "br-vpn",
        source: SOMEONE,
        destination: "192.168.6.1".parse().unwrap(),
        protocol: Protocol::Udp,
        dport: 53,
        state: 8,
        status: 0,
        direction: 0,
        mark: 0,
    };
    for egress in ["br-vpn", "br-incus"] {
        packet.egress = egress;
        assert_eq!(packet.verdict(&rs, "forward"), V::Drop);
    }
    packet.egress = "br-vpn";
    for ingress in ["br-incus", "br-vpn"] {
        packet.ingress = ingress;
        assert_eq!(packet.verdict(&rs, "forward"), V::Accept);
    }
}

#[test]
fn process_output_allows_only_inbound_replies_and_declared_destinations() {
    let grants =
        serde_json::from_value::<Vec<orbit_proto::docker::EgressGrant>>(serde_json::json!([
            {"protocol":"tcp","destination":"public","port":443},
            {"protocol":"tcp","destination":"10.0.0.8","port":443},
            {"protocol":"udp","destination":"10.44.0.1","port":53},
            {"protocol":"tcp","destination":"10.44.0.1","port":53}
        ]))
        .unwrap();
    let policy = process_egress::output(&grants).unwrap();
    let empty = process_egress::output(&[]).unwrap();
    let mut packet = Packet {
        ingress: "",
        egress: "eth0",
        source: SOMEONE,
        destination: "10.0.0.8".parse().unwrap(),
        protocol: Protocol::Tcp,
        dport: 443,
        state: 8,
        status: 0,
        direction: 0,
        mark: 0,
    };
    for (ip, protocol, port, verdict) in [
        ("1.1.1.1", Protocol::Tcp, 443, V::Accept),
        ("1.1.1.1", Protocol::Udp, 443, V::Drop),
        ("10.0.0.8", Protocol::Tcp, 443, V::Accept),
        ("10.0.0.8", Protocol::Tcp, 80, V::Drop),
        ("10.44.0.1", Protocol::Tcp, 53, V::Accept),
        ("10.44.0.1", Protocol::Udp, 53, V::Accept),
        ("10.44.0.2", Protocol::Udp, 53, V::Drop),
        ("172.17.0.2", Protocol::Tcp, 443, V::Drop),
        ("169.254.169.254", Protocol::Tcp, 443, V::Drop),
        ("2606:4700::1111", Protocol::Tcp, 443, V::Drop),
    ] {
        packet.destination = ip.parse().unwrap();
        packet.protocol = protocol;
        packet.dport = port;
        assert_eq!(packet.verdict(&policy, "output"), verdict, "{ip}/{port}");
        assert_eq!(packet.verdict(&empty, "output"), V::Drop);
    }
    packet.state = 2;
    assert_eq!(packet.verdict(&empty, "output"), V::Drop);
    packet.direction = 1;
    assert_eq!(packet.verdict(&empty, "output"), V::Accept);
}

#[test]
fn only_a_confined_docker_endpoint_can_use_a_private_grant_through_the_host_floor() {
    let host = HostPolicy {
        confined_process_ports: true,
        wireguard_interface: Some("wg0".into()),
        ..HostPolicy::enforce()
    };
    let policy = render_with_policy("test", &[], &[], &host).unwrap();
    let mut packet = Packet {
        ingress: "docker0",
        egress: "wg0",
        source: SOMEONE,
        destination: "10.44.0.1".parse().unwrap(),
        protocol: Protocol::Udp,
        dport: 53,
        state: 8,
        status: 0,
        direction: 0,
        mark: 0,
    };
    for (out, address, protocol, port) in [
        ("wg0", "10.44.0.1", Protocol::Udp, 53),
        ("wg0", "10.44.0.1", Protocol::Tcp, 53),
        ("eth0", "10.0.0.8", Protocol::Tcp, 443),
    ] {
        packet.egress = out;
        packet.destination = address.parse().unwrap();
        packet.protocol = protocol;
        packet.dport = port;
        packet.mark = 0;
        assert_eq!(packet.verdict(&policy, "forward"), V::Drop);
        packet.mark = process_egress::PROCESS_MARK;
        assert_eq!(packet.verdict(&policy, "forward"), V::Accept);
    }
}

#[test]
fn lan_dns_opens_udp_and_tcp_53_only_from_the_source_lan_subnet() {
    let mut policy = HostPolicy::enforce();
    let lan = std::net::Ipv4Addr::new(192, 168, 6, 10);
    policy.lan_dns.push(lan);
    policy.lan_dns.push(lan);
    policy
        .lan_dns
        .push(std::net::Ipv4Addr::new(203, 0, 113, 10));
    let rules = floor_after("input", &policy);
    let dns: Vec<_> = rules
        .iter()
        .filter(|(comment, _, _)| comment == "floor:lan-dns")
        .collect();
    assert_eq!(
        dns.len(),
        2,
        "UDP and TCP, once, and never for a public address"
    );
    for (protocol, (_, exprs, action)) in [Protocol::Udp, Protocol::Tcp].into_iter().zip(&dns) {
        assert_eq!(*action, Action::Accept);
        assert!(exprs.contains(&cmp(CmpOp::EQ, [protocol.number()])));
        assert!(exprs.contains(&cmp(CmpOp::EQ, 53u16.to_be_bytes())));
        assert!(
            exprs.contains(&cmp(CmpOp::EQ, [192, 168, 6, 0])),
            "source /24"
        );
        assert!(exprs.contains(&cmp(CmpOp::EQ, lan.octets())), "destination");
        assert!(
            exprs.iter().any(|e| matches!(e, Expr::Bitwise { .. })),
            "the source is masked to its subnet: {exprs:?}"
        );
    }
    // No other rule admits port 53: WAN stays closed.
    assert!(
        !rules
            .iter()
            .filter(|(comment, _, _)| comment != "floor:lan-dns")
            .any(|(_, exprs, _)| exprs.contains(&cmp(CmpOp::EQ, 53u16.to_be_bytes()))),
        "only the LAN subnet reaches port 53"
    );
    let round: HostPolicy = serde_json::from_value(serde_json::to_value(&policy).unwrap()).unwrap();
    assert_eq!(round, policy);
    let legacy = serde_json::to_value(HostPolicy::enforce()).unwrap();
    assert!(legacy.get("lan_dns").is_none(), "absent when empty");
}

#[test]
fn cluster_lan_allows_render_in_enforce_and_coexist_modes_only_for_private_ipv4() {
    use std::net::Ipv4Addr;
    use std::num::NonZeroU16;

    let wg_rule = ClusterLanAllow {
        source: Ipv4Addr::new(192, 168, 6, 40),
        protocol: ClusterLanProtocol::Udp,
        port: NonZeroU16::new(51820).unwrap(),
    };
    let caddy_rule = ClusterLanAllow {
        source: Ipv4Addr::new(192, 168, 6, 20),
        protocol: ClusterLanProtocol::Tcp,
        port: NonZeroU16::new(8443).unwrap(),
    };
    let public_rule = ClusterLanAllow {
        source: Ipv4Addr::new(203, 0, 113, 10),
        protocol: ClusterLanProtocol::Udp,
        port: NonZeroU16::new(51820).unwrap(),
    };

    for mut policy in [HostPolicy::coexist(), HostPolicy::enforce()] {
        policy.cluster_lan_allows = vec![wg_rule, caddy_rule, wg_rule, public_rule];
        assert!(policy.has_coexist_rules());
        let rules = floor_after("input", &policy);
        let cluster_rules: Vec<_> = rules
            .iter()
            .filter(|(comment, _, _)| comment == "floor:cluster-lan")
            .collect();
        assert_eq!(
            cluster_rules.len(),
            2,
            "deduplicated private rules only for {:?}",
            policy.mode
        );
        if policy.mode == PolicyMode::Coexist {
            assert_eq!(
                rules.len(),
                2,
                "coexist mode emits only floor:cluster-lan in floor_after"
            );
            assert_eq!(floor_after("forward", &policy).len(), 0);
        }
        assert!(cluster_rules.iter().any(|(_, exprs, action)| {
            *action == Action::Accept
                && exprs.contains(&cmp(CmpOp::EQ, wg_rule.source.octets()))
                && exprs.contains(&cmp(CmpOp::EQ, [Protocol::Udp.number()]))
                && exprs.contains(&cmp(CmpOp::EQ, 51820u16.to_be_bytes()))
        }));
        assert!(cluster_rules.iter().any(|(_, exprs, action)| {
            *action == Action::Accept
                && exprs.contains(&cmp(CmpOp::EQ, caddy_rule.source.octets()))
                && exprs.contains(&cmp(CmpOp::EQ, [Protocol::Tcp.number()]))
                && exprs.contains(&cmp(CmpOp::EQ, 8443u16.to_be_bytes()))
        }));
        assert!(
            !cluster_rules
                .iter()
                .any(|(_, exprs, _)| exprs.contains(&cmp(CmpOp::EQ, public_rule.source.octets())))
        );
    }

    let empty = HostPolicy::coexist();
    assert!(!empty.has_coexist_rules());
    assert_eq!(hash_with_policy(&[], &[], &empty), hash(&[], &[]));
    let mut with_lan = HostPolicy::coexist();
    with_lan.cluster_lan_allows = vec![wg_rule];
    assert_ne!(hash_with_policy(&[], &[], &with_lan), hash(&[], &[]));
}

/// A new connection to a public port, or from a `WireGuard` peer.
fn arrives(ingress: &'static str, protocol: Protocol, dport: u16) -> Packet<'static> {
    Packet {
        ingress,
        egress: "docker0",
        source: SOMEONE,
        destination: "192.0.2.1".parse().unwrap(),
        protocol,
        dport,
        state: 8,
        status: 1 << 5,
        direction: 0,
        mark: 0,
    }
}

/// A node with an operator deny on SSH, on a service peers reach over `WireGuard`, and on a published port.
fn denied(emergency: Option<emergency::Opening>) -> Ruleset {
    let mut policy = HostPolicy::enforce();
    policy.wireguard_interface = Some("wg0".into());
    let deny = |id, port: &str| crate::rules::FirewallRule {
        id,
        action: crate::rules::Verdict::Deny,
        port: port.into(),
        protocol: crate::rules::Transport::Any,
        source: "any".into(),
    };
    crate::store::Firewall {
        netfilter: (),
        table: "test".into(),
        rules: vec![deny(1, "22"), deny(2, "8080"), deny(3, "2222")],
        policy,
        emergency,
    }
    .plan()
    .unwrap()
    .0
    .unwrap()
}

#[test]
fn emergency_open_admits_ssh_and_wireguard_before_a_deny() {
    let closed = denied(None);
    assert_eq!(closed.elements, []);
    let open = denied(Some(emergency::Opening {
        ssh_ports: vec![22, 2222],
        interface: Some("wg0".into()),
        left: std::time::Duration::from_secs(90),
    }));
    // The table itself is the same one, open or closed: only the elements differ, and all of them expire.
    assert_eq!(
        Ruleset {
            elements: Vec::new(),
            ..open.clone()
        },
        closed
    );
    assert_eq!(open.elements.len(), 3);
    assert!(
        open.elements
            .iter()
            .all(|(_, element)| element.expires_ms == Some(90_000))
    );
    let (tcp, udp) = (Protocol::Tcp, Protocol::Udp);
    for (packet, chain) in [
        // The port sshd moved to, which the confirmed policy may not know yet.
        (arrives("eth0", tcp, 2222), "input"),
        // From anywhere: a container and an Instance bridge are no exception.
        (arrives("docker0", tcp, 22), "input"),
        (arrives("wg0", tcp, 8080), "input"),
        (arrives("wg0", udp, 8080), "input"),
        // A container's published port.
        (arrives("wg0", tcp, 8080), "forward"),
    ] {
        let name = (packet.ingress, packet.protocol, packet.dport, chain);
        assert_eq!(packet.verdict(&closed, chain), V::Drop, "{name:?}");
        assert_eq!(packet.verdict(&open, chain), V::Accept, "{name:?}");
    }
    // It opens no other public port.
    for (packet, chain) in [
        (arrives("eth0", tcp, 8080), "input"),
        (arrives("eth0", tcp, 5432), "input"),
        (arrives("eth0", udp, 22), "input"),
        (arrives("eth0", tcp, 22), "forward"),
        (arrives("eth0", tcp, 5432), "forward"),
        (arrives("wg1", tcp, 8080), "input"),
    ] {
        let name = (packet.ingress, packet.protocol, packet.dport, chain);
        assert_eq!(packet.verdict(&open, chain), V::Drop, "{name:?}");
    }
    let text = crate::format::ruleset(&open);
    for line in [
        "tcp dport @emergency_ssh counter accept comment \"floor:emergency-ssh\"",
        "iifname @emergency_wireguard counter accept comment \"floor:emergency-wireguard\"",
    ] {
        assert!(text.contains(line), "{text}");
    }
}

#[test]
fn a_shared_host_holds_no_emergency_rules_and_an_ended_opening_adds_nothing() {
    let shared = render_with_policy("test", &[], &[], &HostPolicy::coexist()).unwrap();
    assert_eq!(shared.sets, []);
    assert!(!shared.rules.iter().any(|r| r.comment.contains("emergency")));
    let ended = denied(Some(emergency::Opening {
        ssh_ports: vec![22],
        interface: None,
        left: std::time::Duration::ZERO,
    }));
    assert_eq!(ended, denied(None));
}
