use std::cell::{Cell, RefCell};

use serde_json::json;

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
            .map(|t| Live {
                present: true,
                comment: Some(t.comment.clone()),
                rules: t
                    .rules
                    .iter()
                    .map(|r| LiveRule {
                        chain: r.chain.clone(),
                        comment: r.comment.clone(),
                        exprs: r.exprs.clone(),
                    })
                    .collect(),
            })
            .unwrap_or_default())
    }
}

fn dir() -> PathBuf {
    std::env::temp_dir().join(format!(
        "orbit-firewall-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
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

fn smtp(id: u64) -> Value {
    json!({"id": id, "port": "25", "protocol": "tcp", "source": "any"})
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
    fw.ensure(Verdict::Deny, &smtp(1)).unwrap();
    let before = fs::read(fw.dir.join(RULES_FILE)).unwrap();

    let error = fw
        .ensure(
            Verdict::Allow,
            &json!({"id": 2, "port": "2525", "protocol": "tcp", "source": "any"}),
        )
        .unwrap_err();

    assert_eq!(error.code, "firewall.allow_unavailable");
    assert_eq!(fs::read(fw.dir.join(RULES_FILE)).unwrap(), before);
    assert_eq!(kernel.replaces.get(), 1);
    let removed = fw
        .remove(&json!({"port": "25", "protocol": "tcp", "source": "any"}))
        .unwrap();
    assert_eq!(removed["removed"], true);
    assert!(kernel.tables.borrow().is_empty());
    fs::remove_dir_all(fw.dir.parent().unwrap()).unwrap();
}

#[test]
fn allow_and_deny_load_in_orbits_order_on_a_default_drop_node() {
    let kernel = Kernel::default();
    let fw = enforce_firewall(&kernel, policy::HostPolicy::enforce());
    let out = fw.ensure(Verdict::Deny, &smtp(1)).unwrap();
    assert_eq!(
        out,
        json!({"table": "orbit_firewall", "changed": true, "rules": 1})
    );
    let out = fw
        .ensure(
            Verdict::Allow,
            &json!({"id": 2, "port": "25", "protocol": "tcp", "source": "203.0.113.9"}),
        )
        .unwrap();
    assert_eq!(out["changed"], true);
    let err = fw.ensure(Verdict::Allow, &smtp(3)).unwrap_err();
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
    let out = fw.ensure(Verdict::Deny, &smtp(1)).unwrap();
    assert_eq!(out["changed"], false, "a repeat loads nothing");
    assert_eq!(kernel.replaces.get(), 2);
    let _ = fs::remove_dir_all(fw.dir.parent().unwrap());
}

#[test]
fn a_repeat_repairs_a_table_that_was_lost() {
    let kernel = Kernel::default();
    let fw = firewall(&kernel);
    fw.ensure(Verdict::Deny, &smtp(1)).unwrap();
    kernel.tables.borrow_mut().clear();
    let out = fw.ensure(Verdict::Deny, &smtp(1)).unwrap();
    assert_eq!(out["changed"], true);
    assert_eq!(comments(&kernel, "input").last().unwrap(), "orbit:rule-1");
    let _ = fs::remove_dir_all(fw.dir.parent().unwrap());
}

#[test]
fn a_refused_rule_changes_neither_the_table_nor_the_file() {
    let kernel = Kernel::default();
    let fw = firewall(&kernel);
    fw.ensure(Verdict::Deny, &smtp(1)).unwrap();
    let before = fs::read(fw.dir.join(RULES_FILE)).unwrap();
    kernel.refuse.set(true);
    let err = fw
        .ensure(
            Verdict::Deny,
            &json!({"id": 3, "port": "26", "protocol": "tcp", "source": "any"}),
        )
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
    fw.ensure(Verdict::Deny, &smtp(1)).unwrap();
    fw.ensure(
        Verdict::Deny,
        &json!({"id": 2, "port": "443", "protocol": "any", "source": "10.0.0.0/8"}),
    )
    .unwrap();
    let identity = json!({"port": "25", "protocol": "tcp", "source": "any"});
    let out = fw.remove(&identity).unwrap();
    assert_eq!(
        out,
        json!({"table": "orbit_firewall", "removed": true, "changed": true, "rules": 1})
    );
    let out = fw.remove(&identity).unwrap();
    assert_eq!(
        (out["removed"].clone(), out["changed"].clone()),
        (json!(false), json!(false)),
        "already gone"
    );
    fw.remove(&json!({"port": "443", "protocol": "any", "source": "10.0.0.0/8"}))
        .unwrap();
    assert!(kernel.tables.borrow().is_empty(), "no rules, no table");
    assert_eq!(kernel.removes.get(), 1);
    let _ = fs::remove_dir_all(fw.dir.parent().unwrap());
}

#[test]
fn restore_loads_the_file_and_touches_nothing_without_one() {
    let kernel = Kernel::default();
    let fw = firewall(&kernel);
    assert_eq!(fw.restore().unwrap(), None);
    assert_eq!((kernel.replaces.get(), kernel.removes.get()), (0, 0));
    fw.ensure(Verdict::Deny, &smtp(1)).unwrap();
    // A reboot: the kernel forgets the table, the file stays.
    kernel.tables.borrow_mut().clear();
    assert_eq!(fw.restore().unwrap(), Some(true));
    assert_eq!(fw.restore().unwrap(), Some(false));
    assert_eq!(comments(&kernel, "input").last().unwrap(), "orbit:rule-1");
    let _ = fs::remove_dir_all(fw.dir.parent().unwrap());
}

#[test]
fn list_shows_the_rules_in_order_and_whether_the_table_matches() {
    let kernel = Kernel::default();
    let fw = enforce_firewall(&kernel, policy::HostPolicy::enforce());
    let out = fw.list().unwrap();
    assert_eq!(
        out,
        json!({"table": "orbit_firewall", "present": false, "in_sync": false, "rules": [], "live": []})
    );
    fw.ensure(Verdict::Deny, &smtp(1)).unwrap();
    fw.ensure(
        Verdict::Allow,
        &json!({"id": 2, "port": "25", "protocol": "tcp", "source": "203.0.113.9"}),
    )
    .unwrap();
    let out = fw.list().unwrap();
    assert_eq!(out["in_sync"], true);
    let ids: Vec<_> = out["rules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].clone())
        .collect();
    assert_eq!(ids, [json!(2), json!(1)]);
    assert_eq!(out["live"][0]["source"], "203.0.113.9");
    assert_eq!(out["live"][1]["action"], "deny");
    assert_eq!(
        out["live"].as_array().unwrap().len(),
        2,
        "no floor, no forward twins"
    );
    kernel.tables.borrow_mut()[0].rules.pop();
    assert_eq!(fw.list().unwrap()["in_sync"], false);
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
    fw.ensure(Verdict::Deny, &smtp(1)).unwrap();
    fw.remove(&json!({"port": "25", "protocol": "tcp", "source": "any"}))
        .unwrap();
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
    fw.ensure(Verdict::Deny, &smtp(1)).unwrap();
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
    assert_eq!(fw.restore().unwrap(), Some(true));
    assert_eq!(fw.restore().unwrap(), Some(false));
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
        listed,
        json!({"table": "orbit_firewall", "present": true, "in_sync": true, "rules": [], "live": []})
    );

    // Adding then removing the only operator rule keeps the default-drop table present.
    fw.ensure(
        Verdict::Allow,
        &json!({"id": 1, "port": "5432", "protocol": "tcp", "source": "198.51.100.4"}),
    )
    .unwrap();
    let out = fw
        .remove(&json!({"port": "5432", "protocol": "tcp", "source": "198.51.100.4"}))
        .unwrap();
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
