use std::cell::{Cell, RefCell};

use serde_json::json;

use crate::nft::Expr;
use crate::rules::Transport;

use super::*;

/// The kernel as a map of tables; a replace can be told to fail.
#[derive(Default)]
struct Kernel {
    tables: RefCell<Vec<Ruleset>>,
    replaces: Cell<u32>,
    /// The elements added or removed without a new table.
    changes: Cell<usize>,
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

    fn change_elements(
        &self,
        table: &str,
        set: &str,
        add: &[Element],
        remove: &[Element],
    ) -> Result<(), Failure> {
        self.changes
            .set(self.changes.get() + add.len() + remove.len());
        let mut tables = self.tables.borrow_mut();
        let table = tables.iter_mut().find(|t| t.table == table).unwrap();
        table.elements.retain(|(name, held)| {
            name != set
                || !add
                    .iter()
                    .chain(remove)
                    .any(|changed| changed.key == held.key)
        });
        let add = add.iter().map(|element| (set.to_owned(), element.clone()));
        table.elements.extend(add);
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
                sets: t.sets.clone(),
                elements: t.elements.clone(),
                chains: t.chains.clone(),
                rules: t.rules.clone(),
                packets: vec![Some(0); t.rules.len()],
            }))
    }
}

fn firewall(kernel: &Kernel) -> Firewall<&Kernel> {
    enforce_firewall(kernel, policy::HostPolicy::coexist())
}

fn enforce_firewall(kernel: &Kernel, policy: policy::HostPolicy) -> Firewall<&Kernel> {
    Firewall {
        netfilter: kernel,
        table: "orbit_firewall".into(),
        rules: Vec::new(),
        policy,
        emergency: None,
        grants: Vec::new(),
    }
}

fn rule(action: Verdict, id: u64, port: &str, protocol: &str, source: &str) -> FirewallRule {
    FirewallRule {
        id,
        action,
        port: port.into(),
        protocol: match protocol {
            "tcp" => Transport::Tcp,
            "udp" => Transport::Udp,
            _ => Transport::Any,
        },
        source: source.into(),
    }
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
fn a_shared_host_refuses_a_new_allow_and_keeps_the_ones_it_has() {
    let kernel = Kernel::default();
    let mut fw = firewall(&kernel);
    let allow = rule(Verdict::Allow, 2, "2525", "tcp", "any");
    assert_eq!(
        fw.admission(&allow).unwrap_err().code,
        "firewall.allow_unavailable"
    );
    assert_eq!(
        fw.admission(&smtp(Verdict::Deny, 1)).unwrap(),
        Admission::Rule
    );
    // A node that turned into a shared host still renders the allows it held.
    fw.rules = vec![allow];
    assert!(fw.sync().unwrap());
    assert_eq!(comments(&kernel, "input").last().unwrap(), "orbit:rule-2");
    fw.rules.clear();
    assert!(fw.sync().unwrap());
    assert!(kernel.tables.borrow().is_empty(), "no rules, no table");
    assert_eq!(kernel.removes.get(), 1);
}

#[test]
fn allow_and_deny_load_in_orbits_order_on_a_default_drop_node() {
    let kernel = Kernel::default();
    let mut fw = enforce_firewall(&kernel, policy::HostPolicy::enforce());
    fw.rules = vec![
        smtp(Verdict::Deny, 1),
        rule(Verdict::Allow, 2, "25", "tcp", "203.0.113.9"),
    ];
    assert!(fw.sync().unwrap());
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
    assert!(!fw.sync().unwrap(), "a repeat loads nothing");
    assert_eq!(kernel.replaces.get(), 1);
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
    assert!(!fw.list(None).unwrap().in_sync);
    assert!(fw.sync().unwrap());
    assert!(!fw.sync().unwrap());

    {
        let mut tables = kernel.tables.borrow_mut();
        let verdict = tables[0].rules[0].exprs.last_mut().unwrap();
        *verdict = Expr::Verdict(crate::nft::Verdict::Drop);
    }
    assert!(!fw.list(None).unwrap().in_sync);
    assert!(fw.sync().unwrap());
    assert!(!fw.sync().unwrap());
    assert_eq!(kernel.replaces.get(), 3);
}

#[test]
fn a_refused_batch_leaves_the_table() {
    let kernel = Kernel::default();
    let mut fw = firewall(&kernel);
    fw.rules = vec![smtp(Verdict::Deny, 1)];
    fw.sync().unwrap();
    let before = comments(&kernel, "input");
    kernel.refuse.set(true);
    fw.rules.push(rule(Verdict::Deny, 3, "26", "tcp", "any"));
    assert_eq!(fw.sync().unwrap_err().code, "firewall.apply_failed");
    assert_eq!(comments(&kernel, "input"), before);
}

#[test]
fn sync_restores_a_lost_table_and_touches_nothing_without_rules() {
    let kernel = Kernel::default();
    let mut fw = firewall(&kernel);
    assert!(!fw.sync().unwrap());
    assert_eq!((kernel.replaces.get(), kernel.removes.get()), (0, 0));
    fw.rules = vec![smtp(Verdict::Deny, 1)];
    fw.sync().unwrap();
    // A reboot: the kernel forgets the table.
    kernel.tables.borrow_mut().clear();
    assert!(fw.sync().unwrap());
    assert!(!fw.sync().unwrap());
    assert_eq!(comments(&kernel, "input").last().unwrap(), "orbit:rule-1");
}

#[test]
fn list_shows_the_rules_in_order_and_whether_the_table_matches() {
    let kernel = Kernel::default();
    let mut fw = enforce_firewall(&kernel, policy::HostPolicy::enforce());
    let out = fw.list(None).unwrap();
    assert_eq!(
        json!(out),
        json!({"table": "orbit_firewall", "present": false, "in_sync": false, "rules": [], "live": [], "ssh_ports": [22]})
    );
    fw.rules = vec![
        smtp(Verdict::Deny, 1),
        rule(Verdict::Allow, 2, "25", "tcp", "203.0.113.9"),
    ];
    fw.sync().unwrap();
    let out = fw.list(None).unwrap();
    assert!(out.in_sync);
    let ids: Vec<_> = out.rules.iter().map(|r| r.id).collect();
    assert_eq!(ids, [2, 1]);
    assert_eq!(out.live[0].source, "203.0.113.9");
    assert_eq!(out.live[1].action, "deny");
    assert_eq!(out.live.len(), 2, "no floor, no forward twins");
    kernel.tables.borrow_mut()[0].rules.pop();
    assert!(!fw.list(None).unwrap().in_sync);
}

#[test]
fn the_agent_touches_only_its_own_table() {
    let kernel = Kernel::default();
    kernel.tables.borrow_mut().push(Ruleset {
        table: "orbit_instance_egress".into(),
        comment: "theirs".into(),
        ..Ruleset::default()
    });
    let mut fw = firewall(&kernel);
    fw.rules = vec![smtp(Verdict::Deny, 1)];
    fw.sync().unwrap();
    fw.rules.clear();
    fw.sync().unwrap();
    let tables = kernel.tables.borrow();
    assert_eq!(tables.len(), 1);
    assert_eq!(tables[0].comment, "theirs");
}

#[test]
fn enforce_mode_keeps_default_drop_table_without_rules_and_syncs_policy_changes() {
    let kernel = Kernel::default();
    let mut pol = policy::HostPolicy::enforce();
    pol.wireguard_interface = Some("orbit".into());
    pol.incus_bridge = Some("orbitinst0".into());
    pol.bridge_input_ports = vec![3128, 1025, 8443];
    let mut fw = enforce_firewall(&kernel, pol.clone());

    // Even without operator rules, a sync loads the default-drop table.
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
    let listed = fw.list(None).unwrap();
    assert_eq!(
        json!(listed),
        json!({"table": "orbit_firewall", "present": true, "in_sync": true, "rules": [], "live": [], "ssh_ports": [22]})
    );

    // Adding then removing the only operator rule keeps the default-drop table present.
    fw.rules = vec![rule(Verdict::Allow, 1, "5432", "tcp", "198.51.100.4")];
    fw.sync().unwrap();
    fw.rules.clear();
    fw.sync().unwrap();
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
        let added = fw
            .admission(&rule(
                Verdict::Allow,
                u64::try_from(index).expect("rule index") + 1,
                port,
                protocol,
                "203.0.113.10",
            ))
            .unwrap();
        assert_eq!(added == Admission::Protected, repeats, "{protocol}/{port}");
    }
    // A deny on the port, or the rule itself among the node's, makes the allow a rule of its own.
    for held in [
        rule(Verdict::Deny, 9, "8480", "tcp", "203.0.113.0/24"),
        rule(Verdict::Allow, 1, "8480", "tcp", "203.0.113.10"),
    ] {
        let mut fw = fw.clone();
        fw.rules = vec![held];
        assert_eq!(
            fw.admission(&rule(Verdict::Allow, 1, "8480", "tcp", "203.0.113.10"))
                .unwrap(),
            Admission::Rule
        );
    }
}

#[test]
fn deny_overlapping_wireguard_floor_is_refused() {
    let kernel = Kernel::default();
    let mut pol = policy::HostPolicy::enforce();
    pol.wireguard_ports = vec![51820, 34106];
    let fw = enforce_firewall(&kernel, pol);
    for (id, port, proto, source) in [
        (1, "34106", "udp", "any"),
        (2, "34106", "any", "10.0.0.1"),
        (3, "34106", "tcp", "any"),
        (4, "34000:35000", "any", "any"),
        (5, "51820", "udp", "any"),
    ] {
        let err = fw
            .admission(&rule(Verdict::Deny, id, port, proto, source))
            .unwrap_err();
        assert_eq!(err.code, "firewall.protected_port", "{port}/{proto}");
    }
    // A nearby non-overlapping port is still accepted.
    assert_eq!(
        fw.admission(&rule(Verdict::Deny, 6, "34107", "udp", "any"))
            .unwrap(),
        Admission::Rule
    );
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
    let listed = fw.list(None).unwrap();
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
        .admission(&rule(Verdict::Allow, 1, "8080", "tcp", "any"))
        .unwrap_err();
    assert_eq!(err.code, "firewall.allow_unavailable");

    // Clearing cluster LAN allows removes the table when no operator rules exist.
    fw.policy.cluster_lan_allows.clear();
    assert!(fw.sync().unwrap());
    assert!(kernel.tables.borrow().is_empty());
}

#[test]
fn an_element_that_expires_is_no_difference_and_one_that_stays_is() {
    let kernel = Kernel::default();
    let mut fw = enforce_firewall(&kernel, policy::HostPolicy::enforce());
    assert!(fw.sync().unwrap());
    let observed = |in_sync, emergency| Observed { in_sync, emergency };
    assert_eq!(fw.observe().unwrap(), observed(true, false));

    fw.emergency = Some(policy::emergency::Opening {
        ssh_ports: vec![22],
        interface: None,
        left: std::time::Duration::from_secs(60),
    });
    // The table matches already, so only a reload takes the opening in.
    assert!(!fw.sync().unwrap());
    fw.reload().unwrap();
    fw.emergency = None;
    assert_eq!(fw.observe().unwrap(), observed(true, true));
    assert!(!fw.sync().unwrap(), "a repair leaves the opening alone");

    kernel.tables.borrow_mut()[0].elements[0].1.expires_ms = None;
    assert_eq!(fw.observe().unwrap(), observed(false, true));
    assert!(fw.sync().unwrap());
    assert_eq!(fw.observe().unwrap(), observed(true, false));
    kernel.tables.borrow_mut()[0].sets.pop();
    assert!(!fw.observe().unwrap().in_sync);
}

/// A grant that ends `at` seconds from now, or stays.
fn granted(last: u8, at: Option<u64>) -> Grant {
    Grant {
        interface: Some("wg0".into()),
        source: [10, 44, 0, last].into(),
        destination: [10, 44, 0, 1].into(),
        port: 4460.try_into().unwrap(),
        end: at.map(|at| grants::End {
            at_ms: i64::try_from(at * 1000).unwrap(),
            left: std::time::Duration::from_secs(at),
        }),
    }
}

#[test]
fn grant_change_does_not_replace_the_table() {
    let kernel = Kernel::default();
    let mut firewall = firewall(&kernel);
    firewall.policy = policy::HostPolicy::enforce();
    assert!(firewall.sync().unwrap());
    let later = |mut grant: Grant, seconds| {
        grant.end.as_mut().unwrap().left -= std::time::Duration::from_secs(seconds);
        grant
    };
    for (grants, changes) in [
        (vec![granted(2, Some(60))], 1),
        (vec![granted(2, Some(60)), granted(3, None)], 2),
        // A repeat finds them as they are, however much of the time is over.
        (vec![later(granted(2, Some(60)), 25), granted(3, None)], 2),
        // Another end changes that one alone, a second later or earlier.
        (vec![granted(2, Some(61)), granted(3, None)], 3),
        (vec![granted(2, Some(60)), granted(3, None)], 4),
        (vec![granted(3, None)], 5),
        // One whose time is over is none.
        (vec![granted(3, None), granted(4, Some(0))], 5),
        (vec![], 6),
    ] {
        let before = kernel.changes.get();
        firewall.grants = grants;
        assert_eq!(firewall.sync_grants().unwrap(), changes > before);
        assert_eq!((kernel.changes.get(), kernel.replaces.get()), (changes, 1));
        assert!(firewall.observe().unwrap().in_sync);
    }
    // Only one that stays belongs to the table. A repair brings the others back all the same, on their own.
    firewall.grants = vec![granted(5, Some(60))];
    assert!(firewall.observe().unwrap().in_sync);
    assert!(firewall.sync().unwrap() && !firewall.sync().unwrap());
    assert_eq!((kernel.changes.get(), kernel.replaces.get()), (7, 1));
    firewall.grants = vec![granted(5, None)];
    assert!(!firewall.observe().unwrap().in_sync);
    assert!(firewall.sync().unwrap() && firewall.observe().unwrap().in_sync);
    assert_eq!((kernel.changes.get(), kernel.replaces.get()), (8, 1));
    // A table of another build has no set for them.
    kernel.tables.borrow_mut()[0].sets.clear();
    assert!(firewall.sync_grants().unwrap() && kernel.replaces.get() == 2);
}

/// An interface that could not be found out is not the same as none: what the kernel holds stays there, with its new end
/// if it has one, through a change of elements, a new table and a reload. Only a grant it does not hold waits.
#[test]
fn a_grant_with_an_unknown_interface_stays_where_the_kernel_has_it() {
    fn firewall_grants() -> Vec<Grant> {
        vec![granted(2, Some(60)), granted(3, None), granted(4, Some(60))]
    }

    let kernel = Kernel::default();
    let mut firewall = enforce_firewall(&kernel, policy::HostPolicy::enforce());
    firewall.grants = vec![granted(2, Some(60)), granted(3, None)];
    firewall.sync().unwrap();
    let held = || {
        let table = kernel.tables.borrow()[0].clone();
        let mut held = policy::grants::elements(&firewall_grants()).unwrap();
        held.retain(|element| table.elements.contains(element));
        (table.elements.len(), held.len())
    };
    assert_eq!(held(), (2, 2));
    firewall.grants = firewall_grants();
    for grant in &mut firewall.grants {
        grant.interface = None;
    }
    assert!(!firewall.sync_grants().unwrap() && !firewall.sync().unwrap());
    assert!(firewall.observe().unwrap().in_sync && !firewall.lacks_grants().unwrap());
    firewall.policy.ssh_ports.push(2222);
    assert!(firewall.sync().unwrap());
    assert_eq!(held(), (2, 2), "the new table took them along");
    firewall.reload().unwrap();
    assert_eq!(held(), (2, 2));
    // Known again, the one that waited is missed and gets its element alone.
    firewall.grants = firewall_grants();
    let replaces = kernel.replaces.get();
    assert!(firewall.observe().unwrap().in_sync && firewall.lacks_grants().unwrap());
    assert!(firewall.sync().unwrap() && !firewall.lacks_grants().unwrap());
    assert_eq!((held(), kernel.replaces.get()), ((3, 3), replaces));
}

/// A table that is judged later says the same, and a connection it let in for a while never counts as refused by it.
#[test]
fn a_live_table_is_kept_whole_and_changes_by_its_grants_alone() {
    let kernel = Kernel::default();
    let mut firewall = enforce_firewall(&kernel, policy::HostPolicy::enforce());
    firewall.grants = vec![granted(2, Some(60)), granted(3, None)];
    firewall.sync().unwrap();
    let live = firewall.netfilter.read(&firewall.table).unwrap();
    let kept: Live = serde_json::from_value(json!(live)).unwrap();
    assert_eq!(kept, live);

    let without = live.without_grants(&[granted(2, None)]).unwrap();
    assert_eq!(without.elements, live.elements[1..]);
    let again = without.with_grants(&[granted(2, None)]).unwrap();
    assert_eq!(again.elements.len(), 2);
    let mut later = without;
    later.let_in(&Live::from(&firewall.plan().unwrap().0.unwrap()));
    assert_eq!(later.elements.len(), 2);
}
