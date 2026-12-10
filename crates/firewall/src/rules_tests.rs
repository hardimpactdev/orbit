// The order and render cases are ported from the old Rust Gateway's firewall_policy_tests.rs; the admission cases follow
// the PHP Gateway's rule identity checks (ADR 0245).

use serde_json::json;

use super::*;

fn rule(id: u64, action: Verdict, port: &str, protocol: Transport, source: &str) -> FirewallRule {
    FirewallRule {
        id,
        action,
        port: port.into(),
        protocol,
        source: source.into(),
    }
}

use Transport::{Any, Tcp, Udp};
use Verdict::{Allow, Deny};

#[test]
fn operator_rules_take_firewall_rule_orders_placement() {
    // An address sits above an earlier CIDR it overlaps, a CIDR above an earlier anywhere; a later broader rule goes last.
    let rules = [
        rule(1, Deny, "8080", Tcp, "any"),
        rule(2, Allow, "8080", Tcp, "10.0.0.0/8"),
        rule(3, Allow, "8080", Tcp, "10.1.2.3"),
        rule(4, Allow, "1:65535", Any, "10.232.2.0/24"),
        rule(5, Deny, "9000", Udp, "any"),
        rule(6, Allow, "22", Udp, "10.9.9.9"),
    ];
    let ids: Vec<u64> = order(&rules).iter().map(|r| r.id).collect();
    assert_eq!(
        ids,
        [3, 4, 2, 1, 5, 6],
        "10.232.2.0/24 sits inside 10.0.0.0/8, so it goes above it too"
    );
    // The order depends on ids, not on the order the node stored the rules in.
    let mut shuffled = rules.to_vec();
    shuffled.reverse();
    assert_eq!(order(&shuffled), order(&rules));
}

#[test]
fn contains_is_strict_and_family_aware() {
    assert!(contains("any", "10.0.0.0/8"));
    assert!(contains("10.0.0.0/8", "10.1.0.0/16"));
    assert!(contains("10.0.0.0/8", "10.1.2.3"));
    assert!(!contains("10.0.0.0/8", "10.0.0.0/8"), "strict");
    assert!(!contains("10.1.0.0/16", "10.0.0.0/8"));
    assert!(!contains("10.0.0.0/8", "fd00::1"));
    assert!(!contains("10.0.0.0/8", "any"));
    assert!(contains("fd00::/8", "fd12::1"));
}

#[test]
fn an_operator_rule_renders_on_input_and_as_a_published_port_on_forward() {
    let (input, forward) = table_rules(&[rule(7, Allow, "6000", Tcp, "198.51.100.0/24")]);
    assert_eq!(
        serde_json::to_value(&input).unwrap(),
        json!([{"comment": "orbit:rule-7", "action": "accept", "saddr": "198.51.100.0/24", "protocol": "tcp", "dport": "6000"}])
    );
    assert_eq!(
        serde_json::to_value(&forward).unwrap(),
        json!([{"comment": "orbit:rule-7", "action": "accept", "not_iifname": ["docker0", "br-*"],
               "original": {"protocol": "tcp", "dport": "6000", "saddr": "198.51.100.0/24"}}])
    );
}

#[test]
fn any_protocol_renders_both_and_any_source_matches_both_families() {
    let (input, forward) = table_rules(&[rule(3, Deny, "25", Any, "any")]);
    assert_eq!(
        serde_json::to_value(&input).unwrap(),
        json!([
            {"comment": "orbit:rule-3", "action": "drop", "protocol": "tcp", "dport": "25"},
            {"comment": "orbit:rule-3", "action": "drop", "protocol": "udp", "dport": "25"},
        ])
    );
    assert_eq!(forward.len(), 2);
    assert!(
        forward
            .iter()
            .all(|r| r.original.as_ref().is_some_and(|o| o.saddr.is_none()))
    );
    // Every rendered rule passes the table's own checks.
    assert!(crate::policy::render("orbit_firewall", &input, &forward).is_ok());
}

fn read_rule(action: Verdict, value: serde_json::Value) -> Result<FirewallRule, &'static str> {
    rule_input(
        action,
        serde_json::from_value(value).map_err(|_| "firewall.input_invalid")?,
    )
}

fn read_identity(value: serde_json::Value) -> Result<Identity, &'static str> {
    identity_input(serde_json::from_value(value).map_err(|_| "firewall.input_invalid")?)
}

#[test]
fn inputs_are_checked_field_by_field() {
    let ok = json!({"id": 1, "port": "8000:8100", "protocol": "any", "source": "2001:db8::/32"});
    assert_eq!(
        read_rule(Allow, ok.clone()),
        Ok(rule(1, Allow, "8000:8100", Any, "2001:db8::/32"))
    );
    let with = |key: &str, value: serde_json::Value| {
        let mut params = ok.clone();
        params[key] = value;
        read_rule(Deny, params)
    };
    assert_eq!(with("id", json!(0)), Err("firewall.input_invalid"));
    assert_eq!(with("id", json!("1")), Err("firewall.input_invalid"));
    assert_eq!(with("label", json!("x")), Err("firewall.input_invalid"));
    for port in ["0", "65536", "smtp", "80:80", "100:90", "080", ""] {
        assert_eq!(
            with("port", json!(port)),
            Err("firewall.port_invalid"),
            "{port}"
        );
    }
    for protocol in ["icmp", "TCP", ""] {
        assert_eq!(
            with("protocol", json!(protocol)),
            Err("firewall.protocol_invalid")
        );
    }
    for source in [
        "10.0.0.1/8",
        "10.0.0.1/32",
        "2001:DB8::1",
        "2001:db8:0::1",
        "any ",
        "",
        "anywhere",
    ] {
        assert_eq!(
            with("source", json!(source)),
            Err("firewall.source_invalid"),
            "{source}"
        );
    }
    for source in [
        "any",
        "10.0.0.1",
        "10.0.0.0/8",
        "0.0.0.0/0",
        "::/0",
        "fe80::1",
    ] {
        assert!(with("source", json!(source)).is_ok(), "{source}");
    }
    assert_eq!(
        read_identity(json!({"port": "22", "protocol": "tcp", "source": "any"})),
        Ok(Identity {
            port: "22".into(),
            protocol: Tcp,
            source: "any".into()
        })
    );
    assert_eq!(
        read_identity(json!({"id": 1, "port": "22", "protocol": "tcp", "source": "any"})),
        Err("firewall.input_invalid")
    );
}

#[test]
fn admission_keeps_one_rule_per_identity() {
    let rules = vec![rule(1, Allow, "25", Tcp, "any")];
    // A repeat changes nothing.
    assert_eq!(
        admit(&rules, rule(1, Allow, "25", Tcp, "any")),
        Ok(rules.clone())
    );
    // A new id for the same identity replaces the old one in place.
    assert_eq!(
        admit(&rules, rule(4, Allow, "25", Tcp, "any")),
        Ok(vec![rule(4, Allow, "25", Tcp, "any")])
    );
    assert_eq!(
        admit(&rules, rule(2, Deny, "25", Tcp, "any")),
        Err("firewall.rule_conflict")
    );
    assert_eq!(
        admit(&rules, rule(2, Deny, "25", Any, "any")),
        Err("firewall.rule_overlap")
    );
    assert_eq!(
        admit(&rules, rule(1, Deny, "26", Tcp, "any")),
        Err("firewall.rule_id_taken")
    );
    // Overlap at another scope is how a port is restricted.
    let restricted = admit(&rules, rule(2, Deny, "25", Tcp, "203.0.113.9")).unwrap();
    assert_eq!(restricted.len(), 2);
    let full: Vec<_> = (1..=u64::try_from(MAX_RULES).expect("rule limit"))
        .map(|id| rule(id, Allow, &id.to_string(), Tcp, "any"))
        .collect();
    assert_eq!(
        admit(&full, rule(9999, Allow, "9999", Udp, "any")),
        Err("firewall.rule_limit")
    );
}
