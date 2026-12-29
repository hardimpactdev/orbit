use std::num::NonZeroU16;

use chrono::Utc;
use orbit_proto::firewall::audit::Section;
use orbit_proto::firewall::exposure::Path;

use super::*;

const DEV: [u8; 4] = [10, 44, 0, 11];
const OTHER: [u8; 4] = [10, 44, 0, 12];
const ADMIN: [u8; 4] = [10, 44, 0, 7];
const OWN: [u8; 4] = [10, 44, 0, 10];

fn named(name: &str, address: [u8; 4]) -> BTreeMap<String, IpAddr> {
    BTreeMap::from([(name.to_owned(), address.into())])
}

/// PostgreSQL in a container for `dev`, and the web port for everyone on WireGuard.
fn derived() -> Derived {
    let declare = |name: &str, port, path, consumers: Option<BTreeMap<String, IpAddr>>| Declared {
        exposure: Exposure {
            name: name.into(),
            zone: Zone::Wireguard,
            source: match consumers {
                Some(_) => Source::Set(name.into()),
                None => Source::Any,
            },
            destination: Destination::Any,
            port: NonZeroU16::new(port).unwrap(),
            protocol: Protocol::Tcp,
            path,
        },
        consumers,
        reasons: BTreeSet::new(),
    };
    Derived {
        admin: named("hub", ADMIN),
        exposures: vec![
            declare("database", 5432, Path::Docker, Some(named("dev", DEV))),
            declare("web", 443, Path::Host, None),
        ],
    }
}

fn rule(id: i64, action: &str, port: &str, source: &str) -> Rule {
    Rule {
        id,
        node: "n1".into(),
        label: None,
        action: action.into(),
        source: source.into(),
        protocol: "tcp".into(),
        port: port.into(),
        status: status::ACTIVE.into(),
        error_code: None,
        drift: "in_sync".into(),
        drift_at: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        held: Some(true),
    }
}

fn flow(source: [u8; 4], port: u16, path: FlowPath) -> Flow {
    Flow {
        source: source.into(),
        destination: OWN.into(),
        port,
        protocol: Protocol::Tcp,
        interface: "orbit".into(),
        path,
        new_state_packets: 1,
        last_seen: Utc::now(),
    }
}

fn node() -> Node {
    Node {
        id: crate::node_id::NodeId::new(),
        name: "n1".into(),
        host: "h".into(),
        version: None,
        created_at: Utc::now(),
        roles: Vec::new(),
        nats_key: None,
        seal_key: None,
        platform: "linux".into(),
        wireguard_public_key: None,
        wireguard_ip: None,
        lan_ip: None,
        dns_server_override: None,
        agent: true,
        settings: Default::default(),
        offline_since: None,
        tags: Vec::new(),
        firewall: Default::default(),
    }
}

fn floor() -> Floor {
    Floor {
        ssh: BTreeSet::from([22]),
        wireguard: BTreeSet::from([51820]),
    }
}

fn effects(rules: Vec<Rule>) -> Vec<(i64, Vec<(String, String)>)> {
    let out = of(
        &node(),
        &derived(),
        rules,
        &floor(),
        Err("node.offline"),
        &BTreeMap::new(),
    );
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    let rules = out["rules"].as_array().unwrap().iter();
    rules
        .map(|rule| {
            let effects = rule["effects"].as_array().unwrap().iter();
            let effects = effects.map(|e| (text(&e["exposure"]), text(&e["effect"])));
            (rule["id"].as_i64().unwrap(), effects.collect())
        })
        .collect()
}

/// The ports of the flows strict access would close, with their sources.
fn closes(rules: Vec<Rule>, items: Vec<Flow>) -> Vec<(String, u64)> {
    let flows = Flows {
        section: Section::ok(items, false),
        observed_since: Some(Utc::now()),
        full: false,
    };
    let names = BTreeMap::from([(OTHER.into(), "other".to_owned())]);
    let out = of(&node(), &derived(), rules, &floor(), Ok(&flows), &names);
    let closed = &out["closed_flows"];
    assert_eq!(
        (&closed["status"], &closed["complete"]),
        (&json!("ok"), &json!(true))
    );
    let items = closed["items"].as_array().unwrap().iter();
    items
        .map(|item| {
            let source = item["source_node"].as_str().unwrap_or("?").to_owned();
            (source, item["port"].as_u64().unwrap())
        })
        .collect()
}

#[test]
fn a_rule_widens_or_blocks_only_what_it_reaches_first() {
    let one = |rule: Rule| effects(vec![rule]).remove(0).1;
    let effect = |exposure: &str, effect: &str| vec![(exposure.to_owned(), effect.to_owned())];
    assert_eq!(
        one(rule(1, "allow", "5432", "any")),
        effect("database", "widens")
    );
    assert_eq!(
        one(rule(1, "allow", "5000:6000", "10.44.0.0/24")),
        effect("database", "widens")
    );
    assert_eq!(
        one(rule(1, "deny", "5432", "10.44.0.0/24")),
        effect("database", "blocks")
    );
    assert_eq!(
        one(rule(1, "deny", "443", "10.44.0.12")),
        effect("web", "blocks")
    );
    // One consumer's own address lets nobody else in, and a deny for a stranger keeps no consumer out.
    assert_eq!(one(rule(1, "allow", "5432", "10.44.0.11")), []);
    assert_eq!(one(rule(1, "deny", "5432", "10.44.0.12")), []);
    assert_eq!(one(rule(1, "allow", "8080", "any")), []);
    // The table checks the narrow allow first, so the deny behind it blocks nothing.
    let rules = vec![
        rule(1, "deny", "5432", "any"),
        rule(2, "allow", "5432", "10.44.0.11"),
    ];
    assert_eq!(effects(rules), [(2, vec![]), (1, vec![])]);
}

#[test]
fn a_flow_closes_when_nothing_strict_admits_it() {
    let docker = FlowPath::Docker;
    let host = FlowPath::Host;
    let seen = vec![
        flow(DEV, 5432, docker),
        flow(OTHER, 5432, docker),
        flow(OTHER, 443, host),
        flow(OTHER, 9000, host),
        // An exposure of a container opens nothing on the node itself.
        flow(DEV, 5432, host),
        flow(ADMIN, 22, host),
        flow(OTHER, 22, host),
        // A transfer opens its port to its peer by itself.
        flow(OTHER, BULK_PEER_PORT.get(), host),
    ];
    let strangers = |ports: &[u64]| {
        let owned = ports.iter().map(|port| ("other".to_owned(), *port));
        owned.collect::<Vec<_>>()
    };
    let mut expected = strangers(&[5432, 9000]);
    expected.push(("?".into(), 5432));
    expected.extend(strangers(&[22]));
    assert_eq!(closes(Vec::new(), seen.clone()), expected);
    // Rules open what the exposures leave out, but never SSH. What a deny drops already, strict access does not end.
    let rules = vec![
        rule(1, "allow", "9000", "10.44.0.0/24"),
        rule(2, "deny", "5432", "10.44.0.12"),
        rule(3, "allow", "22", "any"),
    ];
    let expected = [("?".to_owned(), 5432), ("other".to_owned(), 22)];
    assert_eq!(closes(rules, seen), expected);
}

#[test]
fn an_unread_audit_is_unknown_and_never_an_empty_list() {
    let failed = Flows {
        section: Section::error("firewall_audit.timed_out"),
        observed_since: None,
        full: false,
    };
    for (flows, code) in [
        (Err("node.offline"), "node.offline"),
        (Ok(&failed), "firewall_audit.timed_out"),
    ] {
        let out = of(
            &node(),
            &derived(),
            Vec::new(),
            &floor(),
            flows,
            &BTreeMap::new(),
        );
        let closed = &out["closed_flows"];
        assert_eq!(closed["status"], "unknown");
        assert_eq!(closed["error_code"], code);
        assert_eq!(closed["items"], Value::Null);
        // The rest still answers.
        assert_eq!(out["exposures"].as_array().unwrap().len(), 2);
    }
    let cut = Flows {
        section: Section::ok(Vec::new(), true),
        observed_since: None,
        full: false,
    };
    let out = of(
        &node(),
        &derived(),
        Vec::new(),
        &floor(),
        Ok(&cut),
        &BTreeMap::new(),
    );
    assert_eq!(out["closed_flows"]["complete"], false);
}

#[test]
fn a_rule_the_node_does_not_hold_is_unfinished() {
    let mut failed = rule(1, "allow", "5432", "any");
    failed.status = status::FAILED.into();
    failed.error_code = Some("firewall_rule.apply_failed".into());
    failed.held = Some(false);
    let rules = vec![failed, rule(2, "allow", "9000", "any")];
    let out = of(
        &node(),
        &derived(),
        rules,
        &floor(),
        Err("node.offline"),
        &BTreeMap::new(),
    );
    assert_eq!(out["rules"].as_array().unwrap().len(), 1);
    let unfinished = &out["unfinished_rules"];
    assert_eq!(unfinished.as_array().unwrap().len(), 1);
    assert_eq!(unfinished[0]["id"], 1);
    assert_eq!(unfinished[0]["error_code"], "firewall_rule.apply_failed");
}
