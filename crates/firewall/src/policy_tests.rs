// Ported from the old Orbit agent's crates/firewall/src/policy_tests.rs; the whole-policy, shadow and would-drop cases
// went with the code they tested.

use serde_json::json;

use super::*;
use crate::nft::Verdict as V;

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
        rule(
            json!({"iifname": "orbit", "saddr": "10.45.0.0/24", "protocol": "tcp", "dport": "6000:6100"})
        )
    ));
    assert!(ok(
        Hook::INPUT,
        rule(json!({"saddr": "fd00::/8", "daddr": "fd00::1"}))
    ));
    assert!(ok(Hook::INPUT, rule(json!({"saddr": "0.0.0.0/0"}))));
    assert!(ok(
        Hook::FORWARD,
        rule(json!({"oifname": "br-*", "not_iifname": ["docker0", "br-*"]}))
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
        rule(json!({"iifname": "much-too-long-name"})),
        rule(json!({"iifname": "bad name"})),
        rule(json!({"oifname": "eth0"})),
        rule(json!({"dport": "22"})),
        rule(json!({"protocol": "tcp", "dport": "0"})),
        rule(json!({"protocol": "tcp", "dport": "022"})),
        rule(json!({"protocol": "tcp", "dport": "9:9"})),
        rule(json!({"protocol": "tcp", "dport": "70000"})),
        rule(json!({"protocol": "icmp"})),
        rule(json!({"saddr": "10.45.0.1/24"})),
        rule(json!({"saddr": "10.45.0.0/"})),
        rule(json!({"saddr": "10.45.0.0/0"})),
        rule(json!({"saddr": "10.0.0.1", "daddr": "fd00::1"})),
        rule(json!({"original": {"protocol": "tcp", "dport": "80"}})),
        rule(json!({"unknown": 1})),
        rule(json!({"family": "ip6", "saddr": "10.0.0.0/8"})),
        rule(json!({"family": "inet"})),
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
    assert_eq!(rs.sets, vec![]);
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
        "action": "drop", "iifname": "eth0", "not_iifname": ["br-*"], "saddr": "203.0.113.0/24", "protocol": "udp", "sport": "53", "dport": "1000:2000",
    })));
    let mut eth0 = vec![0u8; 16];
    eth0[..4].copy_from_slice(b"eth0");
    assert_eq!(
        matches(&r),
        vec![
            meta(MetaKey::IIFNAME),
            cmp(CmpOp::EQ, eth0),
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
                offset: 0,
                len: 2
            },
            cmp(CmpOp::EQ, 53u16.to_be_bytes()),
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
fn a_family_without_addresses_matches_that_family_only() {
    let r = parsed(rule(
        json!({"family": "ip", "iifname": "orbitinst0", "protocol": "udp", "dport": "67"}),
    ));
    let e = matches(&r);
    assert_eq!(&e[2..4], &[meta(MetaKey::NFPROTO), cmp(CmpOp::EQ, [2])]);
    let with_address = parsed(rule(json!({"family": "ip", "saddr": "10.0.0.0/8"})));
    assert_eq!(
        matches(&with_address)
            .iter()
            .filter(|x| **x == meta(MetaKey::NFPROTO))
            .count(),
        1,
        "no second family match"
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
        "action": "drop", "iifname": "eth0", "saddr": "203.0.113.0/24", "daddr": "10.45.0.2", "protocol": "udp", "sport": "53", "dport": "1000:2000",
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
            destination: "10.45.0.2".into(),
            source_port: "53".into(),
            source: "203.0.113.0/24".into(),
            direction: "in".into(),
            in_interface: Some("eth0".into()),
            out_interface: None,
            family: Some("v4".into()),
            comment: "orbit:rule-9".into(),
        })
    );
    let any = parsed(rule(json!({"oifname": "br-*"})));
    let mut exprs = matches(&any);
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
