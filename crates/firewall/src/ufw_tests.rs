use std::cell::{Cell, RefCell};

use super::*;
use crate::rules::Transport;

fn hex(text: &str) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    String::from_utf8(
        text.bytes()
            .flat_map(|b| [DIGITS[usize::from(b >> 4)], DIGITS[usize::from(b & 15)]])
            .collect(),
    )
    .expect("hex")
}

fn tuple_line(record: &Record) -> String {
    let comment = if record.comment.is_empty() {
        String::new()
    } else {
        format!(" comment={}", hex(&record.comment))
    };
    let action = if record.route {
        format!("route:{}", record.action)
    } else {
        record.action.clone()
    };
    let action = if record.log.is_empty() {
        action
    } else {
        format!("{action}_{}", record.log)
    };
    format!(
        "### tuple ### {action} {} {} {} {} {} {}{comment}",
        record.protocol,
        record.port,
        record.destination,
        record.source_port,
        record.source,
        record.interfaces
    )
}

fn render_file(records: &[Record], family: IpFamily) -> String {
    let body: String = records
        .iter()
        .filter(|r| r.family == family)
        .map(|r| format!("\n{}\n-A ufw-user-input -j ACCEPT\n", tuple_line(r)))
        .collect();
    format!("*filter\n### RULES ###\n{body}\n### END RULES ###\nCOMMIT\n")
}

struct MockUfw {
    backend: Cell<Result<Backend, &'static str>>,
    ipv6: Cell<bool>,
    fail_apply: Cell<bool>,
    records: RefCell<Vec<Record>>,
    applied: RefCell<Vec<Vec<String>>>,
}

impl MockUfw {
    fn active(ipv6: bool) -> Self {
        Self {
            backend: Cell::new(Ok(Backend::Active)),
            ipv6: Cell::new(ipv6),
            fail_apply: Cell::new(false),
            records: RefCell::new(Vec::new()),
            applied: RefCell::new(Vec::new()),
        }
    }

    fn inactive() -> Self {
        Self {
            backend: Cell::new(Ok(Backend::Inactive)),
            ipv6: Cell::new(true),
            fail_apply: Cell::new(false),
            records: RefCell::new(Vec::new()),
            applied: RefCell::new(Vec::new()),
        }
    }

    fn unreadable() -> Self {
        Self {
            backend: Cell::new(Err("firewall.ufw_read_failed")),
            ipv6: Cell::new(true),
            fail_apply: Cell::new(false),
            records: RefCell::new(Vec::new()),
            applied: RefCell::new(Vec::new()),
        }
    }
}

impl Ufw for &MockUfw {
    fn status(&self) -> Result<Backend, Failure> {
        self.backend.get().map_err(Failure::from)
    }

    fn records(&self, family: IpFamily) -> Result<String, Failure> {
        Ok(render_file(&self.records.borrow(), family))
    }

    fn ipv6(&self) -> Result<bool, Failure> {
        Ok(self.ipv6.get())
    }

    fn apply(&self, args: &[String]) -> Result<(), Failure> {
        if self.fail_apply.get() {
            return Err(Failure::new("firewall.ufw_apply_failed", "refused"));
        }
        self.applied.borrow_mut().push(args.to_vec());
        let is_delete =
            args.first().map(String::as_str) == Some("--force") && args.get(1).map(String::as_str) == Some("delete");
        let rule = if is_delete { &args[2..] } else { args };
        // [action, "in", "proto", proto, "from", src, "to", dst, "port", port, "comment", comment]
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
            destination: family.any_cidr().to_owned(),
            source_port: "any".to_owned(),
            source,
            apps: String::new(),
            interfaces: "in".to_owned(),
            comment,
        };
        let mut records = self.records.borrow_mut();
        if is_delete {
            records.retain(|r| !same_traffic(r, &rec));
        } else {
            records.retain(|r| !same_traffic(r, &rec));
            records.push(rec);
        }
        Ok(())
    }
}

fn allow_rule(id: u64, port: &str, protocol: Transport, source: &str) -> FirewallRule {
    FirewallRule {
        id,
        action: Verdict::Allow,
        port: port.to_owned(),
        protocol,
        source: source.to_owned(),
    }
}

fn deny_rule(id: u64, port: &str, protocol: Transport, source: &str) -> FirewallRule {
    FirewallRule {
        id,
        action: Verdict::Deny,
        port: port.to_owned(),
        protocol,
        source: source.to_owned(),
    }
}

#[test]
fn parse_status_requires_one_exact_status_line() {
    assert_eq!(parse_status("Status: active\n"), Some(Backend::Active));
    assert_eq!(parse_status("Status: inactive\n"), Some(Backend::Inactive));
    assert_eq!(
        parse_status("Status: active\n\nTo Action From\n22/tcp ALLOW Anywhere\n"),
        Some(Backend::Active)
    );
    assert_eq!(parse_status(""), None);
    assert_eq!(parse_status("ERROR: not enough privileges\n"), None);
    assert_eq!(parse_status("Status: active\nStatus: inactive\n"), None);
}

#[test]
fn parse_ipv6_setting_reads_later_value() {
    assert!(parse_ipv6_setting(&["# comment\nIPV6=yes\n", ""]));
    assert!(!parse_ipv6_setting(&["IPV6=yes\n", "IPV6=no\n"]));
    assert!(parse_ipv6_setting(&["IPV6=\"yes\"\n"]));
    assert!(!parse_ipv6_setting(&["ENABLED=yes\n"]));
}

#[test]
fn owned_rule_id_matches_only_exact_marker() {
    assert_eq!(owned_rule_id("orbit-omega:rule-12", "orbit-omega:rule-"), Some(12));
    assert_eq!(owned_rule_id("orbit:rule-1", "orbit:rule-"), Some(1));
    for other in [
        "orbit:rule-12",
        "orbit-omega:rule-0",
        "orbit-omega:rule-01",
        "orbit-omega:rule-12-extra",
        "orbit-omega:rule-",
        "orbit:wireguard-members",
        "orbit",
        "",
    ] {
        assert_eq!(
            owned_rule_id(other, "orbit-omega:rule-"),
            None,
            "should not own {other:?}"
        );
    }
}

#[test]
fn parse_record_decodes_hex_comment_and_normalizes_addresses() {
    let line = format!(
        "### tuple ### allow tcp 5173 0.0.0.0/0 any 10.6.0.0/24 in comment={}",
        hex("orbit-omega:rule-7")
    );
    let rec = parse_record(&line, IpFamily::Four).unwrap();
    assert_eq!(rec.action, "allow");
    assert_eq!(rec.protocol, "tcp");
    assert_eq!(rec.port, "5173");
    assert_eq!(rec.source, "10.6.0.0/24");
    assert_eq!(rec.comment, "orbit-omega:rule-7");
    assert!(rec.is_mirror_shape());

    let line6 = format!(
        "### tuple ### allow tcp 5173 ::/0 any 2001:0db8::/64 in comment={}",
        hex("orbit-omega:rule-8")
    );
    let rec6 = parse_record(&line6, IpFamily::Six).unwrap();
    assert_eq!(rec6.source, "2001:db8::/64");
    assert!(rec6.is_mirror_shape());
}

#[test]
fn active_ufw_mirrors_allows_only_and_never_touches_foreign_rules() {
    let ufw = MockUfw::active(true);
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

    let rules = vec![
        allow_rule(1, "5173", Transport::Tcp, "10.6.0.0/24"),
        deny_rule(2, "5432", Transport::Tcp, "any"),
    ];
    let state = inspect(&&ufw).unwrap();
    let plan = plan_sync(&state, &rules, "orbit-omega:rule-").unwrap();
    assert!(apply_plan(&&ufw, &plan, "orbit-omega:rule-").unwrap());
    assert_eq!(
        *ufw.applied.borrow(),
        vec![vec![
            "allow",
            "in",
            "proto",
            "tcp",
            "from",
            "10.6.0.0/24",
            "to",
            "any",
            "port",
            "5173",
            "comment",
            "orbit-omega:rule-1",
        ]]
    );
    assert!(ufw.records.borrow().contains(&foreign), "foreign rule kept");

    // Repeat is a no-op.
    let state = inspect(&&ufw).unwrap();
    let plan = plan_sync(&state, &rules, "orbit-omega:rule-").unwrap();
    assert!(!apply_plan(&&ufw, &plan, "orbit-omega:rule-").unwrap());

    // Destroy removes only the owned allow; foreign stays untouched.
    let state = inspect(&&ufw).unwrap();
    let plan = plan_sync(&state, &[deny_rule(2, "5432", Transport::Tcp, "any")], "orbit-omega:rule-").unwrap();
    assert!(apply_plan(&&ufw, &plan, "orbit-omega:rule-").unwrap());
    assert_eq!(ufw.records.borrow().as_slice(), &[foreign]);
}

#[test]
fn foreign_rule_on_same_tuple_refuses_before_writing() {
    let ufw = MockUfw::active(false);
    ufw.records.borrow_mut().push(Record {
        family: IpFamily::Four,
        route: false,
        action: "allow".to_owned(),
        log: String::new(),
        protocol: "tcp".to_owned(),
        port: "5173".to_owned(),
        destination: "0.0.0.0/0".to_owned(),
        source_port: "any".to_owned(),
        source: "10.6.0.0/24".to_owned(),
        apps: String::new(),
        interfaces: "in".to_owned(),
        comment: "operator-manual".to_owned(),
    });
    let state = inspect(&&ufw).unwrap();
    let err = plan_sync(
        &state,
        &[allow_rule(1, "5173", Transport::Tcp, "10.6.0.0/24")],
        "orbit-omega:rule-",
    )
    .unwrap_err();
    assert_eq!(err.code, "firewall.rule_foreign");
    assert!(ufw.applied.borrow().is_empty());
}

#[test]
fn unreadable_ufw_refuses_and_inactive_ufw_is_noop() {
    let bad = MockUfw::unreadable();
    assert_eq!(inspect(&&bad).unwrap_err().code, "firewall.ufw_read_failed");

    let off = MockUfw::inactive();
    let state = inspect(&&off).unwrap();
    let plan = plan_sync(
        &state,
        &[allow_rule(1, "5173", Transport::Tcp, "10.6.0.0/24")],
        "orbit-omega:rule-",
    )
    .unwrap();
    assert!(!apply_plan(&&off, &plan, "orbit-omega:rule-").unwrap());
    assert!(off.applied.borrow().is_empty());
}
