use std::cell::{Cell, RefCell};

use serde_json::json;

use crate::nft::Expr;
use crate::rules::{IdentityInput, RuleInput};

use super::*;

/// The kernel as a map of tables; a replace can be told to fail.
#[derive(Default)]
struct Kernel {
    tables: RefCell<Vec<Ruleset>>,
    replaces: Cell<u32>,
    removes: Cell<u32>,
    refuse: Cell<bool>,
}

impl Netfilter for &Kernel {
    fn replace(&self, ruleset: &Ruleset) -> Result<(), Failure> {
        if self.refuse.get() {
            return Err(Failure::new("firewall.apply_failed", "refused"));
        }
        self.replaces.set(self.replaces.get() + 1);
        let mut tables = self.tables.borrow_mut();
        tables.retain(|t| t.table != ruleset.table);
        tables.push(ruleset.clone());
        Ok(())
    }

    fn remove(&self, table: &str) -> Result<(), Failure> {
        self.removes.set(self.removes.get() + 1);
        self.tables.borrow_mut().retain(|t| t.table != table);
        Ok(())
    }

    fn read(&self, table: &str) -> Result<Live, Failure> {
        Ok(self
            .tables
            .borrow()
            .iter()
            .find(|t| t.table == table)
            .map_or_default(|t| Live {
                present: true,
                comment: Some(t.comment.clone()),
                chains: t.chains.clone(),
                rules: t.rules.clone(),
                packets: vec![Some(0); t.rules.len()],
            }))
    }
}

fn dir() -> PathBuf {
    tempfile::Builder::new()
        .prefix("orbit-firewall-test-")
        .tempdir()
        .expect("create a unique firewall test directory")
        .keep()
}

fn firewall(kernel: &Kernel) -> Firewall<&Kernel> {
    Firewall {
        netfilter: kernel,
        table: "orbit_firewall".into(),
        dir: dir().join("firewall"),
        policy: policy::HostPolicy::coexist(),
    }
}

fn enforce_firewall(kernel: &Kernel, policy: policy::HostPolicy) -> Firewall<&Kernel> {
    Firewall {
        netfilter: kernel,
        table: "orbit_firewall".into(),
        dir: dir().join("firewall"),
        policy,
    }
}

fn rule(action: Verdict, id: u64, port: &str, protocol: &str, source: &str) -> FirewallRule {
    rules::rule_input(
        action,
        RuleInput {
            id,
            port: port.into(),
            protocol: protocol.into(),
            source: source.into(),
        },
    )
    .unwrap()
}

fn identity(port: &str, protocol: &str, source: &str) -> Identity {
    rules::identity_input(IdentityInput {
        port: port.into(),
        protocol: protocol.into(),
        source: source.into(),
    })
    .unwrap()
}

fn smtp(action: Verdict, id: u64) -> FirewallRule {
    rule(action, id, "25", "tcp", "any")
}

fn comments(kernel: &Kernel, chain: &str) -> Vec<String> {
    kernel.tables.borrow()[0]
        .rules
        .iter()
        .filter(|r| r.chain == chain)
        .map(|r| r.comment.clone())
        .collect()
}

#[test]
fn a_shared_host_refuses_allows_without_changing_the_table_or_file() {
    let kernel = Kernel::default();
    let fw = firewall(&kernel);
    fw.ensure(smtp(Verdict::Deny, 1)).unwrap();
    let before = fs::read(fw.dir.join(RULES_FILE)).unwrap();

    let error = fw
        .ensure(rule(Verdict::Allow, 2, "2525", "tcp", "any"))
        .unwrap_err();

    assert_eq!(error.code, "firewall.allow_unavailable");
    assert_eq!(fs::read(fw.dir.join(RULES_FILE)).unwrap(), before);
    assert_eq!(kernel.replaces.get(), 1);
    let removed = fw.remove(&identity("25", "tcp", "any")).unwrap();
    assert_eq!(removed["removed"], true);
    assert!(kernel.tables.borrow().is_empty());
    fs::remove_dir_all(fw.dir.parent().unwrap()).unwrap();
}

#[test]
fn allow_and_deny_load_in_orbits_order_on_a_default_drop_node() {
    let kernel = Kernel::default();
    let fw = enforce_firewall(&kernel, policy::HostPolicy::enforce());
    let out = fw.ensure(smtp(Verdict::Deny, 1)).unwrap();
    assert_eq!(
        out,
        json!({"table": "orbit_firewall", "changed": true, "rules": 1})
    );
    let out = fw
        .ensure(rule(Verdict::Allow, 2, "25", "tcp", "203.0.113.9"))
        .unwrap();
    assert_eq!(out["changed"], true);
    let err = fw.ensure(smtp(Verdict::Allow, 3)).unwrap_err();
    assert_eq!(err.code, "firewall.rule_conflict");
    // The narrower allow sits above the broader deny, though it came later.
    let tables = kernel.tables.borrow();
    for chain in &tables[0].chains {
        assert!(chain.base.is_some_and(|(_, _, default_drop)| default_drop));
        let rules: Vec<_> = tables[0]
            .rules
            .iter()
            .filter(|rule| rule.chain == chain.name && rule.comment.starts_with("orbit:rule-"))
            .map(|rule| (rule.comment.as_str(), rule.exprs.last()))
            .collect();
        assert_eq!(
            rules,
            [
                (
                    "orbit:rule-2",
                    Some(&Expr::Verdict(crate::nft::Verdict::Accept))
                ),
                (
                    "orbit:rule-1",
                    Some(&Expr::Verdict(crate::nft::Verdict::Drop))
                ),
            ],
            "{}",
            chain.name
        );
    }
    drop(tables);
    assert_eq!(kernel.replaces.get(), 2);
    let out = fw.ensure(smtp(Verdict::Deny, 1)).unwrap();
    assert_eq!(out["changed"], false, "a repeat loads nothing");
    assert_eq!(kernel.replaces.get(), 2);
    let _ = fs::remove_dir_all(fw.dir.parent().unwrap());
}

#[test]
fn a_repeat_repairs_a_table_that_was_lost() {
    let kernel = Kernel::default();
    let fw = firewall(&kernel);
    fw.ensure(smtp(Verdict::Deny, 1)).unwrap();
    kernel.tables.borrow_mut().clear();
    let out = fw.ensure(smtp(Verdict::Deny, 1)).unwrap();
    assert_eq!(out["changed"], true);
    assert_eq!(comments(&kernel, "input").last().unwrap(), "orbit:rule-1");
    let _ = fs::remove_dir_all(fw.dir.parent().unwrap());
}

#[test]
fn matches_checks_chain_membership_and_rule_order_within_each_chain() {
    use crate::nft::{Chain, Hook};

    let kernel = Kernel::default();
    let wanted =
        policy::render_with_policy("test", &[], &[], &policy::HostPolicy::enforce()).unwrap();
    (&kernel).replace(&wanted).unwrap();
    let mut live = (&kernel).read("test").unwrap();
    live.chains.reverse();
    live.rules.sort_by(|a, b| a.chain.cmp(&b.chain)); // Different dump order, same packet order.
    assert!(matches(&live, &wanted));

    let index = live
        .chains
        .iter()
        .position(|c| c.name == "forward")
        .unwrap();
    for base in [
        None,
        Some((Hook::INPUT, -1, true)),
        Some((Hook::FORWARD, 0, true)),
    ] {
        let mut changed = live.clone();
        changed.chains[index].base = base;
        assert!(!matches(&changed, &wanted));
    }
    let mut missing = live.clone();
    missing.chains.remove(index);
    assert!(!matches(&missing, &wanted));
    let mut extra = live.clone();
    extra.chains.push(Chain {
        name: "extra".into(),
        base: None,
    });
    assert!(!matches(&extra, &wanted));

    live.rules.swap(0, 1);
    assert!(!matches(&live, &wanted));
}

#[test]
fn sync_repairs_chain_policy_and_rule_drift_without_a_comment_change() {
    let kernel = Kernel::default();
    let fw = enforce_firewall(&kernel, policy::HostPolicy::enforce());
    assert!(fw.sync().unwrap());

    kernel.tables.borrow_mut()[0].chains[1].base = Some((crate::nft::Hook::FORWARD, -1, false));
    assert!(!fw.list().unwrap().in_sync);
    assert!(fw.sync().unwrap());
    assert!(!fw.sync().unwrap());

    {
        let mut tables = kernel.tables.borrow_mut();
        let verdict = tables[0].rules[0].exprs.last_mut().unwrap();
        *verdict = Expr::Verdict(crate::nft::Verdict::Drop);
    }
    assert!(!fw.list().unwrap().in_sync);
    assert!(fw.sync().unwrap());
    assert!(!fw.sync().unwrap());
    assert_eq!(kernel.replaces.get(), 3);
    fs::remove_dir_all(fw.dir.parent().unwrap()).unwrap();
}

#[test]
fn a_refused_rule_changes_neither_the_table_nor_the_file() {
    let kernel = Kernel::default();
    let fw = firewall(&kernel);
    fw.ensure(smtp(Verdict::Deny, 1)).unwrap();
    let before = fs::read(fw.dir.join(RULES_FILE)).unwrap();
    kernel.refuse.set(true);
    let err = fw
        .ensure(rule(Verdict::Deny, 3, "26", "tcp", "any"))
        .unwrap_err();
    assert_eq!(err.code, "firewall.apply_failed");
    assert_eq!(fs::read(fw.dir.join(RULES_FILE)).unwrap(), before);
    assert_eq!(kernel.replaces.get(), 1);
    let _ = fs::remove_dir_all(fw.dir.parent().unwrap());
}

#[test]
fn remove_takes_one_rule_and_the_last_takes_the_table() {
    let kernel = Kernel::default();
    let fw = firewall(&kernel);
    fw.ensure(smtp(Verdict::Deny, 1)).unwrap();
    fw.ensure(rule(Verdict::Deny, 2, "443", "any", "10.0.0.0/8"))
        .unwrap();
    let smtp_identity = identity("25", "tcp", "any");
    let out = fw.remove(&smtp_identity).unwrap();
    assert_eq!(
        out,
        json!({"table": "orbit_firewall", "removed": true, "changed": true, "rules": 1})
    );
    let out = fw.remove(&smtp_identity).unwrap();
    assert_eq!(
        (out["removed"].clone(), out["changed"].clone()),
        (json!(false), json!(false)),
        "already gone"
    );
    fw.remove(&identity("443", "any", "10.0.0.0/8")).unwrap();
    assert!(kernel.tables.borrow().is_empty(), "no rules, no table");
    assert_eq!(kernel.removes.get(), 1);
    let _ = fs::remove_dir_all(fw.dir.parent().unwrap());
}

#[test]
fn restore_loads_the_file_and_touches_nothing_without_one() {
    let kernel = Kernel::default();
    let fw = firewall(&kernel);
    assert!(!fw.sync().unwrap());
    assert_eq!((kernel.replaces.get(), kernel.removes.get()), (0, 0));
    fw.ensure(smtp(Verdict::Deny, 1)).unwrap();
    // A reboot: the kernel forgets the table, the file stays.
    kernel.tables.borrow_mut().clear();
    assert!(fw.sync().unwrap());
    assert!(!fw.sync().unwrap());
    assert_eq!(comments(&kernel, "input").last().unwrap(), "orbit:rule-1");
    let _ = fs::remove_dir_all(fw.dir.parent().unwrap());
}

#[test]
fn list_shows_the_rules_in_order_and_whether_the_table_matches() {
    let kernel = Kernel::default();
    let fw = enforce_firewall(&kernel, policy::HostPolicy::enforce());
    let out = fw.list().unwrap();
    assert_eq!(
        json!(out),
        json!({"table": "orbit_firewall", "present": false, "in_sync": false, "rules": [], "live": []})
    );
    fw.ensure(smtp(Verdict::Deny, 1)).unwrap();
    fw.ensure(rule(Verdict::Allow, 2, "25", "tcp", "203.0.113.9"))
        .unwrap();
    let out = fw.list().unwrap();
    assert!(out.in_sync);
    let ids: Vec<_> = out.rules.iter().map(|r| r.id).collect();
    assert_eq!(ids, [2, 1]);
    assert_eq!(out.live[0].source, "203.0.113.9");
    assert_eq!(out.live[1].action, "deny");
    assert_eq!(out.live.len(), 2, "no floor, no forward twins");
    kernel.tables.borrow_mut()[0].rules.pop();
    assert!(!fw.list().unwrap().in_sync);
    let _ = fs::remove_dir_all(fw.dir.parent().unwrap());
}

#[test]
fn the_agent_touches_only_its_own_table() {
    let kernel = Kernel::default();
    kernel.tables.borrow_mut().push(Ruleset {
        table: "orbit_instance_egress".into(),
        comment: "theirs".into(),
        ..Ruleset::default()
    });
    let fw = firewall(&kernel);
    fw.ensure(smtp(Verdict::Deny, 1)).unwrap();
    fw.remove(&identity("25", "tcp", "any")).unwrap();
    let tables = kernel.tables.borrow();
    assert_eq!(tables.len(), 1);
    assert_eq!(tables[0].comment, "theirs");
    let _ = fs::remove_dir_all(fw.dir.parent().unwrap());
}

#[test]
fn the_rules_file_is_root_only() {
    use std::os::unix::fs::PermissionsExt;
    let kernel = Kernel::default();
    let fw = firewall(&kernel);
    fw.ensure(smtp(Verdict::Deny, 1)).unwrap();
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&fw.dir), 0o700);
    assert_eq!(mode(&fw.dir.join(RULES_FILE)), 0o600);
    let _ = fs::remove_dir_all(fw.dir.parent().unwrap());
}

#[test]
fn enforce_mode_keeps_default_drop_table_without_rules_and_syncs_policy_changes() {
    let kernel = Kernel::default();
    let mut pol = policy::HostPolicy::enforce();
    pol.wireguard_interface = Some("orbit".into());
    pol.incus_bridge = Some("orbitinst0".into());
    pol.bridge_input_ports = vec![3128, 1025, 8443];
    let mut fw = enforce_firewall(&kernel, pol.clone());

    // Even with no rules.json on disk, restore loads the default-drop table.
    assert!(fw.sync().unwrap());
    assert!(!fw.sync().unwrap());
    assert_eq!(kernel.tables.borrow().len(), 1);
    assert_eq!(
        kernel.tables.borrow()[0].chains[0].base,
        Some((crate::nft::Hook::INPUT, 0, true))
    );
    assert_eq!(
        kernel.tables.borrow()[0].chains[1].base,
        Some((crate::nft::Hook::FORWARD, -1, true))
    );

    // list reports present + in_sync with zero operator rules and empty live view.
    let listed = fw.list().unwrap();
    assert_eq!(
        json!(listed),
        json!({"table": "orbit_firewall", "present": true, "in_sync": true, "rules": [], "live": []})
    );

    // Adding then removing the only operator rule keeps the default-drop table present.
    fw.ensure(rule(Verdict::Allow, 1, "5432", "tcp", "198.51.100.4"))
        .unwrap();
    let out = fw.remove(&identity("5432", "tcp", "198.51.100.4")).unwrap();
    assert_eq!(out["removed"], true);
    assert_eq!(out["rules"], 0);
    assert_eq!(
        kernel.tables.borrow().len(),
        1,
        "enforce mode must keep default-drop table when last operator rule is removed"
    );
    assert_eq!(kernel.removes.get(), 0);

    // Updating HostPolicy (e.g. adding a role port) and calling sync replaces the table atomically.
    pol.role_ports.push(policy::ServicePort {
        label: "https".into(),
        protocol: policy::Protocol::Tcp,
        port: 443,
    });
    fw.policy = pol;
    assert!(fw.sync().unwrap());
    assert!(!fw.sync().unwrap());
    assert!(comments(&kernel, "input").contains(&"floor:role-https".into()));
    assert!(comments(&kernel, "forward").contains(&"floor:role-dnat-https".into()));

    let _ = fs::remove_dir_all(fw.dir.parent().unwrap());
}

#[test]
fn allows_repeat_only_ports_and_transports_open_to_any_source() {
    let kernel = Kernel::default();
    let mut host = policy::HostPolicy::enforce();
    host.role_ports = [
        ("http", policy::Protocol::Tcp, 8480),
        ("https", policy::Protocol::Tcp, 8443),
        ("https-quic", policy::Protocol::Udp, 8443),
    ]
    .map(|(label, protocol, port)| policy::ServicePort {
        label: label.into(),
        protocol,
        port,
    })
    .into();
    let fw = enforce_firewall(&kernel, host);
    for (index, (port, protocol, repeats)) in [
        ("8480", "tcp", true),
        ("8480", "udp", false),
        ("8443", "any", true),
        ("80", "tcp", false),
        ("5432", "tcp", false),
        ("53", "udp", false),
    ]
    .into_iter()
    .enumerate()
    {
        let out = fw
            .ensure(rule(
                Verdict::Allow,
                u64::try_from(index).expect("rule index") + 1,
                port,
                protocol,
                "203.0.113.10",
            ))
            .unwrap();
        assert_eq!(out["protected"] == true, repeats, "{protocol}/{port}");
    }
    assert_eq!(fw.list().unwrap().rules.len(), 4);
    fs::remove_dir_all(fw.dir.parent().unwrap()).unwrap();
}

#[test]
fn existing_rules_with_embedded_ports_are_kept_without_the_ports() {
    let kernel = Kernel::default();
    let fw = enforce_firewall(&kernel, policy::HostPolicy::enforce());
    let saved = smtp(Verdict::Deny, 1);
    fs::create_dir_all(&fw.dir).unwrap();
    let path = fw.dir.join(RULES_FILE);
    fs::write(
        &path,
        json!({"rules": [saved], "ports": {"nats": 4252, "agent_nats": 4253}}).to_string(),
    )
    .unwrap();

    fw.sync().unwrap();
    assert_eq!(fw.list().unwrap().rules, std::slice::from_ref(&saved));
    fw.ensure(saved).unwrap();
    let recorded: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert!(recorded.get("ports").is_none());
    fs::remove_dir_all(fw.dir.parent().unwrap()).unwrap();
}

#[test]
fn deny_overlapping_wireguard_floor_is_refused_without_changing_table_or_file() {
    let kernel = Kernel::default();
    let mut pol = policy::HostPolicy::enforce();
    pol.wireguard_ports = vec![51820, 34106];
    let fw = enforce_firewall(&kernel, pol);
    fw.sync().unwrap();
    let replaces = kernel.replaces.get();

    for (id, port, proto, source) in [
        (1, "34106", "udp", "any"),
        (2, "34106", "any", "10.0.0.1"),
        (3, "34106", "tcp", "any"),
        (4, "34000:35000", "any", "any"),
        (5, "51820", "udp", "any"),
    ] {
        let err = fw
            .ensure(rule(Verdict::Deny, id, port, proto, source))
            .unwrap_err();
        assert_eq!(err.code, "firewall.protected_port", "{port}/{proto}");
    }
    assert_eq!(kernel.replaces.get(), replaces);
    assert!(!fw.dir.join(RULES_FILE).exists());

    // A nearby non-overlapping port is still accepted.
    fw.ensure(rule(Verdict::Deny, 6, "34107", "udp", "any"))
        .unwrap();
    assert_eq!(fw.list().unwrap().rules.len(), 1);
    fs::remove_dir_all(fw.dir.parent().unwrap()).unwrap();
}

#[test]
fn coexist_mode_installs_cluster_lan_allows_and_keeps_operator_allows_refused() {
    use std::net::Ipv4Addr;
    use std::num::NonZeroU16;

    let kernel = Kernel::default();
    let mut fw = firewall(&kernel);
    fw.policy.cluster_lan_allows = vec![
        policy::ClusterLanAllow {
            source: Ipv4Addr::new(192, 168, 6, 40),
            protocol: policy::ClusterLanProtocol::Udp,
            port: NonZeroU16::new(51820).unwrap(),
        },
        policy::ClusterLanAllow {
            source: Ipv4Addr::new(192, 168, 6, 20),
            protocol: policy::ClusterLanProtocol::Tcp,
            port: NonZeroU16::new(8443).unwrap(),
        },
    ];

    assert!(fw.sync().unwrap());
    assert!(!fw.sync().unwrap(), "repeat sync is a no-op");
    let listed = fw.list().unwrap();
    assert!(listed.present);
    assert!(listed.in_sync);
    assert!(
        listed.live.is_empty(),
        "floor:cluster-lan stays out of operator live rules"
    );
    assert_eq!(
        comments(&kernel, "input")
            .iter()
            .filter(|c| c.as_str() == "floor:cluster-lan")
            .count(),
        2
    );

    // Operator allow rules remain refused in coexist mode.
    let err = fw
        .ensure(rule(Verdict::Allow, 1, "8080", "tcp", "any"))
        .unwrap_err();
    assert_eq!(err.code, "firewall.allow_unavailable");

    // Clearing cluster LAN allows removes the table when no operator rules exist.
    fw.policy.cluster_lan_allows.clear();
    assert!(fw.sync().unwrap());
    assert!(kernel.tables.borrow().is_empty());
    fs::remove_dir_all(fw.dir.parent().unwrap()).unwrap();
}
