use std::cell::{Cell, RefCell};

use serde_json::json;

use super::*;
use crate::ufw::{Backend, IpFamily, Record, Ufw};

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

fn hex(text: &str) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    String::from_utf8(
        text.bytes()
            .flat_map(|b| [DIGITS[usize::from(b >> 4)], DIGITS[usize::from(b & 15)]])
            .collect(),
    )
    .expect("hex")
}

fn render_ufw(records: &[Record], family: IpFamily) -> String {
    let body: String = records
        .iter()
        .filter(|r| r.family == family)
        .map(|r| {
            let comment = if r.comment.is_empty() {
                String::new()
            } else {
                format!(" comment={}", hex(&r.comment))
            };
            format!(
                "\n### tuple ### {} {} {} {} {} {} {}{comment}\n-A ufw-user-input -j ACCEPT\n",
                r.action, r.protocol, r.port, r.destination, r.source_port, r.source, r.interfaces
            )
        })
        .collect();
    format!("*filter\n### RULES ###\n{body}\n### END RULES ###\nCOMMIT\n")
}

struct FakeUfw {
    status: Cell<Result<Backend, &'static str>>,
    ipv6: Cell<bool>,
    fail_apply: Cell<bool>,
    records: RefCell<Vec<Record>>,
    applied: RefCell<Vec<Vec<String>>>,
}

impl FakeUfw {
    fn inactive() -> Self {
        Self {
            status: Cell::new(Ok(Backend::Inactive)),
            ipv6: Cell::new(true),
            fail_apply: Cell::new(false),
            records: RefCell::new(Vec::new()),
            applied: RefCell::new(Vec::new()),
        }
    }

    fn active(ipv6: bool) -> Self {
        Self {
            status: Cell::new(Ok(Backend::Active)),
            ipv6: Cell::new(ipv6),
            fail_apply: Cell::new(false),
            records: RefCell::new(Vec::new()),
            applied: RefCell::new(Vec::new()),
        }
    }

    fn unreadable() -> Self {
        Self {
            status: Cell::new(Err("firewall.ufw_read_failed")),
            ipv6: Cell::new(true),
            fail_apply: Cell::new(false),
            records: RefCell::new(Vec::new()),
            applied: RefCell::new(Vec::new()),
        }
    }
}

impl Ufw for &FakeUfw {
    fn status(&self) -> Result<Backend, Failure> {
        self.status.get().map_err(Failure::from)
    }

    fn records(&self, family: IpFamily) -> Result<String, Failure> {
        Ok(render_ufw(&self.records.borrow(), family))
    }

    fn ipv6(&self) -> Result<bool, Failure> {
        Ok(self.ipv6.get())
    }

    fn apply(&self, args: &[String]) -> Result<(), Failure> {
        if self.fail_apply.get() {
            return Err(Failure::new("firewall.ufw_apply_failed", "refused"));
        }
        self.applied.borrow_mut().push(args.to_vec());
        let is_delete = args.first().map(String::as_str) == Some("--force")
            && args.get(1).map(String::as_str) == Some("delete");
        let rule = if is_delete { &args[2..] } else { args };
        let action = rule[0].clone();
        let protocol = rule[3].clone();
        let source = rule[5].clone();
        let port = rule[9].clone();
        let comment = rule[11].clone();
        let family = if source.contains(':') {
            IpFamily::Six
        } else {
            IpFamily::Four
        };
        let rec = Record {
            family,
            route: false,
            action,
            log: String::new(),
            protocol,
            port,
            destination: match family {
                IpFamily::Four => "0.0.0.0/0".to_owned(),
                IpFamily::Six => "::/0".to_owned(),
            },
            source_port: "any".to_owned(),
            source,
            apps: String::new(),
            interfaces: "in".to_owned(),
            comment,
        };
        let mut records = self.records.borrow_mut();
        if is_delete {
            records.retain(|r| !ufw::same_traffic(r, &rec));
        } else {
            records.retain(|r| !ufw::same_traffic(r, &rec));
            records.push(rec);
        }
        Ok(())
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

fn firewall<'a>(kernel: &'a Kernel, ufw: &'a FakeUfw) -> Firewall<&'a Kernel, &'a FakeUfw> {
    Firewall {
        netfilter: kernel,
        ufw,
        table: "orbit_firewall".into(),
        comment_prefix: "orbit:rule-".into(),
        dir: dir().join("firewall"),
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
fn allow_then_deny_loads_the_table_in_orbits_order_and_a_repeat_changes_nothing() {
    let kernel = Kernel::default();
    let ufw = FakeUfw::inactive();
    let fw = firewall(&kernel, &ufw);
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
    // The narrower allow sits above the broader deny, though it came later.
    assert_eq!(
        comments(&kernel, "input"),
        [
            "floor:loopback",
            "floor:established",
            "orbit:rule-2",
            "orbit:rule-1"
        ]
    );
    assert_eq!(
        comments(&kernel, "forward"),
        ["floor:established", "orbit:rule-2", "orbit:rule-1"]
    );
    assert_eq!(kernel.replaces.get(), 2);
    let out = fw.ensure(Verdict::Deny, &smtp(1)).unwrap();
    assert_eq!(out["changed"], false, "a repeat loads nothing");
    assert_eq!(kernel.replaces.get(), 2);
    let _ = fs::remove_dir_all(fw.dir.parent().unwrap());
}

#[test]
fn a_repeat_repairs_a_table_that_was_lost() {
    let kernel = Kernel::default();
    let ufw = FakeUfw::inactive();
    let fw = firewall(&kernel, &ufw);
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
    let ufw = FakeUfw::inactive();
    let fw = firewall(&kernel, &ufw);
    fw.ensure(Verdict::Deny, &smtp(1)).unwrap();
    let before = fs::read(fw.dir.join(RULES_FILE)).unwrap();
    let err = fw.ensure(Verdict::Allow, &smtp(2)).unwrap_err();
    assert_eq!(err.code, "firewall.rule_conflict");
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
    let ufw = FakeUfw::inactive();
    let fw = firewall(&kernel, &ufw);
    fw.ensure(Verdict::Deny, &smtp(1)).unwrap();
    fw.ensure(
        Verdict::Allow,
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
    let ufw = FakeUfw::inactive();
    let fw = firewall(&kernel, &ufw);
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
    let ufw = FakeUfw::inactive();
    let fw = firewall(&kernel, &ufw);
    let out = fw.list().unwrap();
    assert_eq!(
        out,
        json!({
            "table": "orbit_firewall",
            "present": false,
            "in_sync": true,
            "rules": [],
            "live": [],
            "ufw": {"active": false, "ipv6": false, "live": []}
        })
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
fn active_ufw_mirrors_allows_detects_missing_mirror_and_removes_only_marked_rules() {
    let kernel = Kernel::default();
    let ufw = FakeUfw::active(true);
    let foreign = Record {
        family: IpFamily::Four,
        route: false,
        action: "allow".to_owned(),
        log: String::new(),
        protocol: "tcp".to_owned(),
        port: "22".to_owned(),
        destination: "0.0.0.0/0".to_owned(),
        source_port: "any".to_owned(),
        source: "0.0.0.0/0".to_owned(),
        apps: String::new(),
        interfaces: "in".to_owned(),
        comment: "orbit:public-ssh-recovery".to_owned(),
    };
    ufw.records.borrow_mut().push(foreign.clone());
    let mut fw = firewall(&kernel, &ufw);
    fw.table = "orbit_omega_firewall".into();
    fw.comment_prefix = "orbit-omega:rule-".into();

    // Allow rule mirrors into UFW with Omega's comment marker.
    let allow = json!({"id": 1, "port": "5173", "protocol": "any", "source": "10.6.0.0/24"});
    let out = fw.ensure(Verdict::Allow, &allow).unwrap();
    assert_eq!(out["changed"], true);
    assert_eq!(ufw.records.borrow().len(), 3, "foreign + tcp + udp mirror");
    assert!(
        ufw.records
            .borrow()
            .iter()
            .filter(|r| r.comment == "orbit-omega:rule-1")
            .count()
            == 2
    );

    // Deny rule is enforced in nftables only and adds no UFW rule.
    fw.ensure(Verdict::Deny, &smtp(2)).unwrap();
    assert_eq!(ufw.records.borrow().len(), 3, "deny is not mirrored to ufw");

    // List reports in_sync with both nftables and UFW mirrors present.
    let listed = fw.list().unwrap();
    assert_eq!(listed["in_sync"], true);
    assert_eq!(listed["ufw"]["active"], true);
    assert_eq!(listed["ufw"]["live"].as_array().unwrap().len(), 2);

    // Deleting a UFW mirror externally causes list to report drift (in_sync == false).
    ufw.records
        .borrow_mut()
        .retain(|r| r.comment != "orbit-omega:rule-1");
    let listed = fw.list().unwrap();
    assert_eq!(listed["in_sync"], false, "missing ufw mirror must drift");
    assert_eq!(listed["ufw"]["live"].as_array().unwrap().len(), 0);

    // Re-applying repairs the missing UFW mirror.
    let repaired = fw.ensure(Verdict::Allow, &allow).unwrap();
    assert_eq!(repaired["changed"], true);
    assert_eq!(fw.list().unwrap()["in_sync"], true);

    // Destroying the allow removes its UFW mirror and leaves foreign rules untouched.
    fw.remove(&json!({"port": "5173", "protocol": "any", "source": "10.6.0.0/24"}))
        .unwrap();
    assert_eq!(ufw.records.borrow().as_slice(), &[foreign]);
    let _ = fs::remove_dir_all(fw.dir.parent().unwrap());
}

#[test]
fn unreadable_ufw_refuses_without_mutating_nftables_or_rules_file() {
    let kernel = Kernel::default();
    let ufw = FakeUfw::unreadable();
    let fw = firewall(&kernel, &ufw);

    let err = fw
        .ensure(
            Verdict::Allow,
            &json!({"id": 1, "port": "5173", "protocol": "tcp", "source": "10.6.0.0/24"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "firewall.ufw_read_failed");
    assert!(kernel.tables.borrow().is_empty(), "nftables untouched");
    assert!(!fw.dir.join(RULES_FILE).exists(), "rules file untouched");
    assert_eq!(fw.list().unwrap_err().code, "firewall.ufw_read_failed");
    let _ = fs::remove_dir_all(fw.dir.parent().unwrap());
}

#[test]
fn ufw_apply_failure_rolls_back_nftables_and_keeps_rules_file_unchanged() {
    let kernel = Kernel::default();
    let ufw = FakeUfw::active(false);
    let fw = firewall(&kernel, &ufw);
    fw.ensure(Verdict::Deny, &smtp(1)).unwrap();
    let before = fs::read(fw.dir.join(RULES_FILE)).unwrap();

    ufw.fail_apply.set(true);
    let err = fw
        .ensure(
            Verdict::Allow,
            &json!({"id": 2, "port": "5173", "protocol": "tcp", "source": "10.6.0.0/24"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "firewall.ufw_apply_failed");
    assert_eq!(fs::read(fw.dir.join(RULES_FILE)).unwrap(), before);
    assert_eq!(
        comments(&kernel, "input"),
        ["floor:loopback", "floor:established", "orbit:rule-1"],
        "nftables rolled back to stored rules"
    );
    let _ = fs::remove_dir_all(fw.dir.parent().unwrap());
}

#[test]
fn restore_enforces_nftables_deny_rules_even_when_ufw_is_unreadable() {
    let kernel = Kernel::default();
    let ufw = FakeUfw::inactive();
    let fw = firewall(&kernel, &ufw);
    fw.ensure(Verdict::Deny, &smtp(1)).unwrap();
    kernel.tables.borrow_mut().clear();

    // UFW becomes unreadable before boot restore: nftables MUST still be restored first!
    ufw.status.set(Err("firewall.ufw_read_failed"));
    let err = fw.restore().unwrap_err();
    assert_eq!(err.code, "firewall.ufw_read_failed");
    assert_eq!(
        comments(&kernel, "input").last().map(String::as_str),
        Some("orbit:rule-1"),
        "deny rule must already be enforced in nftables"
    );
    let _ = fs::remove_dir_all(fw.dir.parent().unwrap());
}

#[test]
fn the_agent_touches_only_its_own_table() {
    let kernel = Kernel::default();
    let ufw = FakeUfw::inactive();
    kernel.tables.borrow_mut().push(Ruleset {
        table: "orbit_instance_egress".into(),
        comment: "theirs".into(),
        ..Ruleset::default()
    });
    let fw = firewall(&kernel, &ufw);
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
    let ufw = FakeUfw::inactive();
    let fw = firewall(&kernel, &ufw);
    fw.ensure(Verdict::Deny, &smtp(1)).unwrap();
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&fw.dir), 0o700);
    assert_eq!(mode(&fw.dir.join(RULES_FILE)), 0o600);
    let _ = fs::remove_dir_all(fw.dir.parent().unwrap());
}
