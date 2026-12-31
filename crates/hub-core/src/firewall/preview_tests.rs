use std::num::NonZeroU16;

use chrono::Utc;
use orbit_proto::firewall::audit::{Flows, Grant, Section, WireguardPorts};
use orbit_proto::firewall::exposure::{Exposure, Path};

use super::*;
use crate::db::websockets::UnresolvedListener;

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
        unresolved: Vec::new(),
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
        waiting: false,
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

/// The node said all there is: no grants, and no WireGuard port that it admits.
fn audit(items: Vec<Flow>) -> Audit {
    let none = || Section::without(Status::Absent);
    Audit {
        mode: None,
        rules: Section::without(Status::Absent),
        flows: Flows {
            section: Section::ok(items, false),
            observed_since: Some(Utc::now()),
            full: false,
        },
        listeners: Section::without(Status::Absent),
        docker_ports: Section::without(Status::Absent),
        ufw_rules: none(),
        grants: Some(Section::ok(Vec::new(), false)),
        wireguard_ports: WireguardPorts::Admitted(Vec::new()),
    }
}

fn context<'a>(audit: Result<&'a Audit, &'a str>) -> Context<'a> {
    Context {
        ssh: Some(BTreeSet::from([22])),
        wireguard_ports: BTreeSet::from([51820]),
        network: "10.44.0.0/24".into(),
        names: BTreeMap::from([(OTHER.into(), "other".to_owned())]),
        audit,
    }
}

fn effects_on(derived: &Derived, rules: Vec<Rule>) -> Vec<(i64, Vec<(String, String)>)> {
    let out = of(derived, rules, &context(Err("node.offline")));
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

fn effects(rules: Vec<Rule>) -> Vec<(i64, Vec<(String, String)>)> {
    effects_on(&derived(), rules)
}

/// The flows strict access would close by source node and port, with an uncertain one marked. The answer says whether the audit
/// they come from was cut.
fn closing(rules: Vec<Rule>, audit: &Audit) -> Vec<(String, u64, bool)> {
    let out = of(&derived(), rules, &context(Ok(audit)));
    let closed = &out["closed_flows"];
    let cut = audit.grants.as_ref().is_some_and(|grants| grants.truncated);
    assert_eq!(
        (&closed["status"], &closed["complete"]),
        (&json!("ok"), &json!(!cut))
    );
    let items = closed["items"].as_array().unwrap().iter();
    items
        .map(|item| {
            let source = item["source_node"].as_str().unwrap_or("?").to_owned();
            let uncertain = item["uncertain"].as_bool().unwrap();
            (source, item["port"].as_u64().unwrap(), uncertain)
        })
        .collect()
}

fn closes(rules: Vec<Rule>, items: Vec<Flow>) -> Vec<(String, u64)> {
    let closing = closing(rules, &audit(items)).into_iter();
    closing
        .map(|(source, port, uncertain)| {
            assert!(!uncertain, "{source} {port}");
            (source, port)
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
    let mut failed = audit(Vec::new());
    failed.flows.section = Section::error("firewall_audit.timed_out");
    for (audit, code) in [
        (Err("node.offline"), "node.offline"),
        (Ok(&failed), "firewall_audit.timed_out"),
    ] {
        let out = of(&derived(), Vec::new(), &context(audit));
        let closed = &out["closed_flows"];
        assert_eq!(closed["status"], "unknown");
        assert_eq!(closed["error_code"], code);
        assert_eq!(closed["items"], Value::Null);
        // The rest still answers.
        assert_eq!(out["exposures"].as_array().unwrap().len(), 2);
    }
    let mut cut = audit(Vec::new());
    cut.flows.section.truncated = true;
    let out = of(&derived(), Vec::new(), &context(Ok(&cut)));
    assert_eq!(out["closed_flows"]["complete"], false);
}

#[test]
fn a_rule_the_node_does_not_hold_is_unfinished() {
    let mut failed = rule(1, "allow", "5432", "any");
    failed.status = status::FAILED.into();
    failed.error_code = Some("firewall_rule.apply_failed".into());
    failed.held = Some(false);
    let rules = vec![failed, rule(2, "allow", "9000", "any")];
    let out = of(&derived(), rules, &context(Err("node.offline")));
    assert_eq!(out["rules"].as_array().unwrap().len(), 1);
    let unfinished = &out["unfinished_rules"];
    assert_eq!(unfinished.as_array().unwrap().len(), 1);
    assert_eq!(unfinished[0]["id"], 1);
    assert_eq!(unfinished[0]["error_code"], "firewall_rule.apply_failed");
}

/// A grant keeps the flow of its own peer, address, interface and port, and no other one on that port.
#[test]
fn only_a_live_grant_of_the_same_tuple_keeps_a_flow() {
    let port = orbit_proto::firewall::BULK_PEER_PORT.get();
    let host = FlowPath::Host;
    let grant = |source: [u8; 4], port: u16| Grant {
        interface: "orbit".into(),
        source: source.into(),
        destination: OWN.into(),
        port,
        until: None,
    };
    let seen = vec![
        flow(DEV, port, host),
        flow(OTHER, port, host),
        // A split release's service, and a container that no grant can open.
        flow(OTHER, 13714, host),
        flow(DEV, 13714, FlowPath::Docker),
    ];
    let mut audit = audit(seen);
    let own = |source: &str, port: u16| (source.to_owned(), u64::from(port), false);
    let all = [
        own("?", port),
        own("other", port),
        own("other", 13714),
        own("?", 13714),
    ];
    // What a grant opened once is closed when the kernel holds none.
    assert_eq!(closing(Vec::new(), &audit), all);
    let differs = |change: fn(&mut Grant)| {
        let mut other = grant(OTHER, port);
        change(&mut other);
        other
    };
    let mut grants = vec![
        differs(|g| g.interface = "eth0".into()),
        differs(|g| g.source = [10, 44, 0, 13].into()),
        differs(|g| g.destination = [192, 168, 6, 10].into()),
        differs(|g| g.port += 1),
    ];
    audit.grants = Some(Section::ok(grants.clone(), false));
    assert_eq!(closing(Vec::new(), &audit), all);
    grants.extend([grant(DEV, port), grant(OTHER, 13714)]);
    audit.grants = Some(Section::ok(grants, false));
    assert_eq!(
        closing(Vec::new(), &audit),
        [all[1].clone(), all[3].clone()]
    );
    // An operator's deny comes before a grant, so strict access changes nothing there.
    let deny = vec![rule(1, "deny", &port.to_string(), "10.44.0.12")];
    assert_eq!(closing(deny, &audit), [all[3].clone()]);

    // A node that did not say, or not everything, leaves it open which flows a grant is for.
    let mut cut = Section::ok(vec![grant(DEV, port)], false);
    cut.truncated = true;
    let unread = Section::error("firewall_audit.timed_out");
    for (grants, uncertain) in [(None, 3), (Some(unread), 3), (Some(cut), 2)] {
        audit.grants = grants;
        let closing = closing(Vec::new(), &audit);
        assert_eq!(closing.len(), uncertain + 1);
        assert_eq!(closing.iter().filter(|(.., open)| *open).count(), uncertain);
    }
}

/// The flows fit and the grants do not. The one with its grant in the list stays, and nobody knows about the others, so the answer
/// is not whole. An uncut list says what there is.
#[test]
fn a_cut_list_of_grants_makes_the_answer_incomplete() {
    let host = FlowPath::Host;
    let mut audit = audit(vec![flow(DEV, 4460, host), flow(OTHER, 4460, host)]);
    let grant = Grant {
        interface: "orbit".into(),
        source: DEV.into(),
        destination: OWN.into(),
        port: 4460,
        until: None,
    };
    for cut in [true, false] {
        audit.grants = Some(Section::ok(vec![grant.clone()], cut));
        let out = of(&derived(), Vec::new(), &context(Ok(&audit)));
        let closed = &out["closed_flows"];
        assert_eq!(closed["complete"], !cut);
        let items = closed["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["source_node"], "other");
        assert_eq!(items[0]["uncertain"], cut);
    }
    // A full set of flows is incomplete with every grant there.
    audit.flows.full = true;
    let out = of(&derived(), Vec::new(), &context(Ok(&audit)));
    assert_eq!(out["closed_flows"]["complete"], false);
}

#[test]
fn wireguards_own_port_stays_only_where_the_node_admits_it() {
    let mut udp = flow(OTHER, 51820, FlowPath::Host);
    udp.protocol = Protocol::Udp;
    // No WireGuard port that the node could have, so nothing about it is uncertain.
    let mut dns = udp.clone();
    dns.port = 53;
    let mut audit = audit(vec![udp, dns]);
    let closed =
        |uncertain| [51820, 53].map(|port| ("other".to_owned(), port, uncertain && port == 51820));
    assert_eq!(
        closing(Vec::new(), &audit),
        closed(false),
        "a member admits nobody"
    );
    audit.wireguard_ports = WireguardPorts::Admitted(vec![51820]);
    assert_eq!(
        closing(Vec::new(), &audit),
        closed(false)[1..],
        "a hub, or one that is about to be"
    );
    for untold in [WireguardPorts::Unread, WireguardPorts::Unsupported] {
        audit.wireguard_ports = untold;
        assert_eq!(closing(Vec::new(), &audit), closed(true));
    }
}

/// An operator rule knows no interface: one for a public network opens a private web port to the internet.
#[test]
fn a_public_allow_widens_a_private_web_port() {
    let widened = |derived: &Derived, rules: Vec<Rule>| {
        let mut effects = effects_on(derived, rules);
        effects.pop().unwrap().1
    };
    let widens = [("web".to_owned(), "widens".to_owned())];
    for source in [
        "203.0.113.0/24",
        "203.0.113.9",
        "0.0.0.0/0",
        "10.0.0.0/8",
        "192.168.6.0/24",
    ] {
        let rules = vec![rule(1, "allow", "400:500", source)];
        assert_eq!(widened(&derived(), rules), widens, "{source}");
    }
    // The fleet's own addresses are in already, and an earlier rule decides for what it covers.
    for source in ["10.44.0.0/24", "10.44.0.12"] {
        assert_eq!(
            widened(&derived(), vec![rule(1, "allow", "443", source)]),
            []
        );
    }
    let shadowed = vec![
        rule(1, "deny", "400:500", "203.0.113.0/24"),
        rule(2, "allow", "443", "203.0.113.0/24"),
    ];
    assert_eq!(widened(&derived(), shadowed), []);
    // Several rules or consumers together can hold all of a source that none of them holds alone.
    let halves = ["203.0.113.0/25", "203.0.113.128/25"];
    let mut parts = vec![rule(1, "deny", "443", halves[0])];
    parts.push(rule(3, "allow", "443", "203.0.113.0/24"));
    assert_eq!(
        widened(&derived(), parts.clone()),
        widens,
        "one half is left"
    );
    parts.insert(1, rule(2, "deny", "443", halves[1]));
    assert_eq!(widened(&derived(), parts), []);
    let mut two = derived();
    two.exposures.truncate(1);
    two.exposures[0].consumers = Some(BTreeMap::from([
        ("dev".to_owned(), [10, 44, 0, 10].into()),
        ("other".to_owned(), [10, 44, 0, 11].into()),
    ]));
    let to = |source| vec![rule(1, "allow", "5432", source)];
    assert_eq!(widened(&two, to("10.44.0.10/31")), []);
    assert_eq!(widened(&two, to("10.44.0.11/32")), []);
    let database = [("database".to_owned(), "widens".to_owned())];
    assert_eq!(widened(&two, to("10.44.0.8/30")), database);
    // With the port open to the internet anyway, a public source adds nothing. A private one can be another network.
    let mut public = derived();
    let mut wan = public.exposures[1].clone();
    (wan.exposure.zone, wan.exposure.name) = (Zone::Wan, "web-wan".into());
    public.exposures.push(wan);
    let allow = |source| vec![rule(1, "allow", "443", source)];
    assert_eq!(widened(&public, allow("203.0.113.0/24")), []);
    assert_eq!(widened(&public, allow("192.168.6.0/24")), widens);
    // A deny for a public network keeps nobody on WireGuard out.
    let deny = vec![rule(1, "deny", "443", "203.0.113.0/24")];
    assert_eq!(widened(&derived(), deny), []);
}

/// What the table decides before the rules is out of their reach, and an address has one way in at most.
#[test]
fn a_rule_changes_nothing_that_is_decided_before_it_or_comes_from_elsewhere() {
    let mut all = derived();
    let web = all.exposures.pop().unwrap();
    all.exposures.clear();
    let mut declare = |name: &str, zone, port, protocol| {
        let mut declared = web.clone();
        let e = &mut declared.exposure;
        (e.name, e.zone, e.protocol) = (name.into(), zone, protocol);
        e.port = NonZeroU16::new(port).unwrap();
        all.exposures.push(declared);
    };
    declare("web", Zone::Wireguard, 443, Protocol::Tcp);
    declare("web-incus", Zone::Incus, 443, Protocol::Tcp);
    declare("web-wan", Zone::Wan, 443, Protocol::Tcp);
    declare("bus", Zone::Wireguard, BUS_PORT.get(), Protocol::Udp);
    declare("ssh", Zone::Wireguard, 22, Protocol::Tcp);
    let blocked = |port: &str, source: &str| {
        let mut rule = rule(1, "deny", port, source);
        rule.protocol = "any".into();
        let effects = effects_on(&all, vec![rule]).remove(0).1;
        let blocks = effects.iter().all(|(_, effect)| effect == "blocks");
        assert!(blocks, "{effects:?}");
        effects
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>()
    };
    assert_eq!(blocked("443", "any"), ["web", "web-incus", "web-wan"]);
    assert_eq!(blocked("443", "10.44.0.12"), ["web"]);
    assert_eq!(blocked("443", "203.0.113.0/24"), ["web-wan"]);
    assert_eq!(blocked("443", "10.253.0.0/24"), ["web-incus", "web-wan"]);
    assert_eq!(blocked("22", "any"), Vec::<String>::new());
    assert_eq!(blocked("4470", "any"), Vec::<String>::new());
    // On any other interface the message bus is a port like every other one.
    let mut allow = rule(1, "allow", "4470", "any");
    allow.protocol = "udp".into();
    let widens = [("bus".to_owned(), "widens".to_owned())];
    assert_eq!(effects_on(&all, vec![allow])[0].1, widens);
}

/// The node orders the rules it holds. A rule that never got there would put the third one before the second.
#[test]
fn a_rule_the_node_does_not_hold_leaves_the_order_of_the_others() {
    let mut failed = rule(1, "allow", "500", "any");
    failed.held = Some(false);
    let rules = vec![
        failed,
        rule(2, "allow", "443", "203.0.113.0/24"),
        rule(3, "deny", "443:500", "203.0.113.0/24"),
    ];
    let widens = [("web".to_owned(), "widens".to_owned())];
    let out = of(&derived(), rules.clone(), &context(Err("node.offline")));
    let unfinished = out["unfinished_rules"].as_array().unwrap();
    assert_eq!((unfinished.len(), &unfinished[0]["id"]), (1, &json!(1)));
    let effects = effects(rules);
    assert_eq!(effects, [(2, widens.to_vec()), (3, vec![])]);
}

/// A rule of an operator gives a port no consumer and no reason. What it does stands apart.
#[test]
fn reasons_are_records_operations_and_what_is_unfinished_and_never_a_rule() {
    let shown = |derived: &Derived, rules| {
        let out = of(derived, rules, &context(Err("node.offline")));
        out["exposures"].clone()
    };
    let mut derived = derived();
    let operation = uuid::Uuid::from_u128(7);
    derived.exposures[0].reasons = BTreeSet::from([
        Reason::Record("database server main".into()),
        Reason::Operation(operation),
        Reason::Unfinished(12),
    ]);
    let before = shown(&derived, Vec::new());
    let reasons = json!([
        {"kind": "record", "name": "database server main"},
        {"kind": "operation", "operation_id": operation},
        {"kind": "unfinished", "instance_id": 12},
    ]);
    assert_eq!(before[0]["reasons"], reasons);
    let marks = [&before[0]["unfinished"], &before[1]["unfinished"]];
    assert_eq!(marks, [&json!(true), &json!(false)]);
    assert_eq!(
        before[0]["consumers"],
        json!([{"node": "dev", "address": "10.44.0.11"}])
    );
    assert_eq!(before[1]["consumers"], Value::Null);
    let allow = vec![rule(1, "allow", "5432", "10.44.0.12")];
    assert_eq!(shown(&derived, allow.clone()), before);
    let widens = [("database".to_owned(), "widens".to_owned())];
    assert_eq!(effects_on(&derived, allow)[0].1, widens);
}

/// SSH ends before every rule and every exposure, so a flow to a port that may be SSH's has no certain end.
#[test]
fn a_node_that_does_not_name_its_ssh_ports_leaves_their_flows_uncertain() {
    let host = FlowPath::Host;
    let seen = vec![
        flow(ADMIN, 443, host),
        flow(OTHER, 443, host),
        flow(ADMIN, 9000, host),
        flow(OTHER, 9000, host),
        flow(ADMIN, 22, host),
        flow(OTHER, 22, host),
        flow(DEV, 5432, FlowPath::Docker),
    ];
    let audit = audit(seen);
    let ends = |ssh: Option<&[u16]>| {
        let mut context = context(Ok(&audit));
        context.ssh = ssh.map(|ports| ports.iter().copied().collect());
        let out = of(&derived(), Vec::new(), &context);
        assert_eq!(out["ssh_ports"], json!(ssh));
        let items = out["closed_flows"]["items"].as_array().unwrap().clone();
        let end = |item: Value| {
            let source = item["source"].as_str().unwrap().rsplit('.').next();
            let port = item["port"].as_u64().unwrap();
            (source.unwrap().to_owned(), port, item["uncertain"] == true)
        };
        items.into_iter().map(end).collect::<Vec<_>>()
    };
    let end = |source: &str, port, uncertain| (source.to_owned(), port, uncertain);
    let told = [
        end("7", 9000, false),
        end("12", 9000, false),
        end("12", 22, false),
    ];
    assert_eq!(ends(Some(&[22])), told);
    let moved = [
        end("12", 443, false),
        told[0].clone(),
        told[1].clone(),
        told[2].clone(),
    ];
    assert_eq!(ends(Some(&[22, 443])), moved);
    let untold = [
        end("12", 443, true),
        end("7", 9000, true),
        end("12", 9000, false),
        end("12", 22, false),
    ];
    assert_eq!(ends(None), untold);
}

/// A side that nobody can tell the listener of shows whatever the node says about its flows, and only where it is derived.
#[test]
fn an_unresolved_side_shows_without_an_audit_and_without_a_flow() {
    let mut in_doubt = derived();
    in_doubt.unresolved = vec![UnresolvedListener {
        instance_id: 12,
        side: "worker".into(),
        consumer: "dev".into(),
        running: false,
    }];
    let named = json!([{"instance_id": 12, "side": "worker", "node": "dev", "running": false}]);
    let mut unread = audit(Vec::new());
    unread.flows.section = Section::error("firewall_audit.timed_out");
    for audit in [Err("node.offline"), Ok(&unread), Ok(&audit(Vec::new()))] {
        let shown = |derived: &Derived| {
            let mut out = of(derived, Vec::new(), &context(audit));
            out["unresolved_listeners"].take()
        };
        assert_eq!(shown(&in_doubt), named);
        assert_eq!(shown(&derived()), json!([]));
    }
}
