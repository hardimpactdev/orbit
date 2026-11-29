//! Rules owned by their exact comment, and `ufw.rule.list`, against a double of ufw's record files. The real ufw runs are
//! in the pull request's proof.

use std::cell::{Cell, RefCell};

use serde_json::{json, Value};

use super::owned::MAX_RULES;
use super::{ensure_rule, rule_list, Failure, IpFamily, Ufw};

/// ufw's two record files; each write switches them to the next scripted state.
struct Records {
    files: RefCell<[String; 2]>,
    next: RefCell<Vec<[String; 2]>>,
    active: Cell<bool>,
    ipv6: Cell<bool>,
    applied: RefCell<Vec<Vec<String>>>,
}

impl Records {
    fn new(four: &[&str], six: &[&str]) -> Self {
        Self {
            files: RefCell::new([file(four), file(six)]),
            next: RefCell::new(Vec::new()),
            active: Cell::new(true),
            ipv6: Cell::new(true),
            applied: RefCell::new(Vec::new()),
        }
    }

    fn then(self, four: &[&str], six: &[&str]) -> Self {
        self.next.borrow_mut().push([file(four), file(six)]);
        self
    }
}

fn file(records: &[&str]) -> String {
    let body = records.iter().map(|record| format!("\n{record}\n-A ufw-user-input -j ACCEPT\n")).collect::<Vec<_>>().concat();
    format!("*filter\n### RULES ###\n{body}\n### END RULES ###\nCOMMIT\n")
}

fn hex(text: &str) -> String {
    text.bytes().map(|b| ["0123456789abcdef".as_bytes()[usize::from(b >> 4)], "0123456789abcdef".as_bytes()[usize::from(b & 15)]]).map(|pair| String::from_utf8_lossy(&pair).into_owned()).collect()
}

fn with(record: &str, comment: &str) -> String {
    format!("{record} comment={}", hex(comment))
}

impl Ufw for Records {
    fn status(&self) -> Result<String, Failure> {
        Ok(if self.active.get() { "Status: active\n" } else { "Status: inactive\n" }.to_owned())
    }

    fn records(&self, family: IpFamily) -> Result<String, Failure> {
        Ok(self.files.borrow()[usize::from(family == IpFamily::Six)].clone())
    }

    fn ipv6(&self) -> Result<bool, Failure> {
        Ok(self.ipv6.get())
    }

    fn apply(&self, args: &[String]) -> Result<(), Failure> {
        self.applied.borrow_mut().push(args.to_vec());
        let mut next = self.next.borrow_mut();
        if !next.is_empty() {
            *self.files.borrow_mut() = next.remove(0);
        }
        Ok(())
    }
}

const T3: &str = "### tuple ### route:allow tcp 3773 10.253.0.12 any 0.0.0.0/0 in_wg0!out_orbitinst0";
const DATABASE: &str = "### tuple ### allow tcp 5432 10.44.0.1 any 10.253.0.12 in_orbitinst0";

fn t3(ensure: &str) -> Value {
    json!({"action": "allow", "route": true, "interface_in": "wg0", "interface_out": "orbitinst0", "source": "any",
        "destination": "10.253.0.12", "port": "3773", "protocol": "tcp", "comment": "orbit:instance-12-t3", "ensure": ensure})
}

fn words(text: &str) -> Vec<String> {
    text.split(' ').map(str::to_owned).collect()
}

#[test]
fn the_t3_route_rule_is_added_with_its_exact_comment_and_a_repeat_changes_nothing() {
    let owned = with(T3, "orbit:instance-12-t3");
    let ufw = Records::new(&[], &[]).then(&[&owned], &[]);
    assert_eq!(ensure_rule(&ufw, &t3("present")), Ok(1));
    assert_eq!(
        *ufw.applied.borrow(),
        [words("route allow in on wg0 out on orbitinst0 to 10.253.0.12 port 3773 proto tcp comment orbit:instance-12-t3")]
    );
    assert_eq!(ensure_rule(&ufw, &t3("present")), Ok(0));
    // A delete that leaves the record fails the read-back.
    assert_eq!(ensure_rule(&ufw, &t3("absent")), Err(Failure::from("firewall.remove_verify_failed")));
}

#[test]
fn a_foreign_rule_with_the_same_traffic_refuses_before_any_write_whatever_its_action_log_or_comment() {
    for foreign in [
        with("### tuple ### route:deny tcp 3773 10.253.0.12 any 0.0.0.0/0 in_wg0!out_orbitinst0", "operator"),
        with("### tuple ### route:allow_log tcp 3773 10.253.0.12 any 0.0.0.0/0 in_wg0!out_orbitinst0", "orbit:instance-12-t3"),
        with(T3, "orbit:instance-12-t3\nmore"),
        with(T3, "orbit:instance-120-t3"),
        T3.to_owned(),
    ] {
        let ufw = Records::new(&[&foreign], &[]);
        for ensure in ["present", "absent"] {
            assert_eq!(ensure_rule(&ufw, &t3(ensure)), Err(Failure::from("firewall.rule_foreign")), "{foreign} {ensure}");
        }
        assert_eq!(*ufw.applied.borrow(), Vec::<Vec<String>>::new());
    }
}

#[test]
fn absent_deletes_its_own_rule_on_an_inactive_firewall_and_present_refuses_there() {
    let owned = with(DATABASE, "orbit:instance-12-database");
    let ufw = Records::new(&[&owned], &[]).then(&[], &[]);
    ufw.active.set(false);
    let input = json!({"action": "allow", "interface_in": "orbitinst0", "source": "10.253.0.12", "destination": "10.44.0.1",
        "port": "5432", "protocol": "tcp", "comment": "orbit:instance-12-database", "ensure": "absent"});
    let mut present = input.clone();
    present["ensure"] = json!("present");
    assert_eq!(ensure_rule(&ufw, &present), Err(Failure::from("firewall.backend_inactive")));
    assert_eq!(ensure_rule(&ufw, &input), Ok(1));
    assert_eq!(
        *ufw.applied.borrow(),
        [words("--force delete allow in on orbitinst0 from 10.253.0.12 to 10.44.0.1 port 5432 proto tcp")]
    );
    assert_eq!(ensure_rule(&ufw, &input), Ok(0));
}

#[test]
fn a_rule_from_and_to_anywhere_needs_each_family_and_repairs_a_missing_half() {
    let four = with("### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 in_orbitinst0", "orbit:ssh");
    let six = with("### tuple ### allow tcp 22 ::/0 any ::/0 in_orbitinst0", "orbit:ssh");
    let input = json!({"action": "allow", "interface_in": "orbitinst0", "source": "any", "port": "22", "protocol": "tcp",
        "comment": "orbit:ssh", "ensure": "present"});
    let ufw = Records::new(&[&four], &[]).then(&[&four], &[&six]);
    assert_eq!(ensure_rule(&ufw, &input), Ok(1));
    assert_eq!(*ufw.applied.borrow(), [words("allow in on orbitinst0 to any port 22 proto tcp comment orbit:ssh")]);
    assert_eq!(ensure_rule(&ufw, &input), Ok(0));
    // A half that ufw does not repair fails the read-back.
    let stuck = Records::new(&[&four], &[]).then(&[&four], &[]);
    assert_eq!(ensure_rule(&stuck, &input), Err(Failure::from("firewall.verify_failed")));
    // Without IPv6 in ufw, the IPv4 record is the whole rule.
    let four_only = Records::new(&[&four], &[]);
    four_only.ipv6.set(false);
    assert_eq!(ensure_rule(&four_only, &input), Ok(0));
    // Absent deletes while either half is left.
    let mut absent = input;
    absent["ensure"] = json!("absent");
    let half = Records::new(&[], &[&six]).then(&[], &[]);
    assert_eq!(ensure_rule(&half, &absent), Ok(1));
}

#[test]
fn the_list_answers_every_shape_main_removes_once_per_rule_and_keeps_instance_120_out() {
    let records = [
        with(T3, "orbit:instance-12-t3"),
        with("### tuple ### route:allow tcp 3773 10.253.0.120 any 0.0.0.0/0 in_wg0!out_orbitinst0", "orbit:instance-120-t3"),
        with("### tuple ### allow_log any 80 10.44.0.1 any 10.253.0.12 in_orbitinst0", "orbit:instance-12-web"),
        with("### tuple ### reject udp 53 0.0.0.0/0 1000:2000 0.0.0.0/0 out_wg0", "orbit:instance-12-dns"),
        with("### tuple ### limit tcp 22 0.0.0.0/0 any 0.0.0.0/0 out", "orbit:instance-12-out"),
        with("### tuple ### allow tcp 22 0.0.0.0/0 any 10.0.0.0/8 OpenSSH - in", "orbit:instance-12-app"),
        with("### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 in", "orbit:instance-12-ssh\nsecond line"),
        with("### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 in", "operator"),
    ];
    let four: Vec<&str> = records.iter().map(String::as_str).collect();
    let six = with("### tuple ### limit tcp 22 ::/0 any ::/0 out", "orbit:instance-12-out");
    let ufw = Records::new(&four, &[&six]);
    ufw.active.set(false);
    let listed = rule_list(&ufw, &json!({"comment_prefix": "orbit:instance-12-"}));
    // A matching comment that is not exact is not one this primitive can own.
    assert_eq!(listed.map(|listed| listed.rules.len()), Err(Failure::from("firewall.rule_unaddressable")));
    let four: Vec<&str> = four.into_iter().filter(|record| !record.contains(&hex("second line"))).collect();
    let ufw = Records::new(&four, &[&six]);
    let listed = serde_json::to_value(rule_list(&ufw, &json!({"comment_prefix": "orbit:instance-12-"})).expect("list")).expect("json");
    assert_eq!(
        listed,
        json!({"rules": [
            {"route": true, "action": "allow", "direction": "in", "interface_in": "wg0", "interface_out": "orbitinst0",
                "source": "any", "destination": "10.253.0.12", "port": "3773", "protocol": "tcp", "comment": "orbit:instance-12-t3"},
            {"route": false, "action": "allow", "direction": "in", "log": "log", "interface_in": "orbitinst0",
                "source": "10.253.0.12", "destination": "10.44.0.1", "port": "80", "protocol": "any", "comment": "orbit:instance-12-web"},
            {"route": false, "action": "reject", "direction": "out", "interface_out": "wg0", "source": "any",
                "source_port": "1000:2000", "destination": "any", "port": "53", "protocol": "udp", "comment": "orbit:instance-12-dns"},
            {"route": false, "action": "limit", "direction": "out", "source": "any", "destination": "any", "port": "22",
                "protocol": "tcp", "comment": "orbit:instance-12-out"},
            {"route": false, "action": "allow", "direction": "in", "source": "10.0.0.0/8", "destination": "any", "port": "any",
                "destination_app": "OpenSSH", "protocol": "any", "comment": "orbit:instance-12-app"},
        ]})
    );
    // Each listed rule, sent back with `ensure: absent`, renders main's delete words.
    let expected = [
        "--force route delete allow in on wg0 out on orbitinst0 to 10.253.0.12 port 3773 proto tcp",
        "--force delete allow in on orbitinst0 log from 10.253.0.12 to 10.44.0.1 port 80",
        "--force delete reject out on wg0 from any port 1000:2000 to any port 53 proto udp",
        "--force delete limit out 22/tcp",
        "--force delete allow from 10.0.0.0/8 to any app OpenSSH",
    ];
    for (rule, words_expected) in listed["rules"].as_array().expect("rules").iter().zip(expected) {
        let mut input = rule.clone();
        input["ensure"] = json!("absent");
        let ufw = Records::new(&four, &[&six]).then(&[], &[]);
        assert_eq!(ensure_rule(&ufw, &input), Ok(1), "{rule}");
        let applied = ufw.applied.borrow();
        let last = applied.last().expect("delete");
        assert_eq!(last.join(" "), words_expected, "{rule}");
    }
}

#[test]
fn the_list_refuses_a_bad_prefix_and_too_many_rules() {
    let ufw = Records::new(&[], &[]);
    for input in [json!({"comment_prefix": "instance-12-"}), json!({"comment_prefix": "orbit:a b"}), json!({}), json!({"comment_prefix": "orbit:", "x": 1})] {
        assert_eq!(rule_list(&ufw, &input).map(|listed| listed.rules), Err(Failure::from("firewall.input_invalid")), "{input}");
    }
    let many: Vec<String> =
        (1..=MAX_RULES + 1).map(|port| with(&format!("### tuple ### allow tcp {port} 0.0.0.0/0 any 0.0.0.0/0 in"), &format!("orbit:many-{port}"))).collect();
    let refs: Vec<&str> = many.iter().map(String::as_str).collect();
    let ufw = Records::new(&refs, &[]);
    assert_eq!(rule_list(&ufw, &json!({"comment_prefix": "orbit:many-"})).map(|listed| listed.rules), Err(Failure::from("firewall.output_too_large")));
    let ufw = Records::new(&refs[..MAX_RULES], &[]);
    assert_eq!(rule_list(&ufw, &json!({"comment_prefix": "orbit:many-"})).map(|listed| listed.rules.len()), Ok(MAX_RULES));
}

#[test]
fn the_tuple_inputs_are_typed_go_with_an_exact_comment_and_null_is_never_left_out() {
    let ufw = Records::new(&[], &[]);
    let refused = |change: Value| {
        let mut input = t3("present");
        for (key, value) in change.as_object().expect("object") {
            input[key] = value.clone();
        }
        ensure_rule(&ufw, &input)
    };
    for change in [
        json!({"comment": "orbit instance-12-t3"}),
        json!({"comment": "orbit:"}),
        json!({"comment": "orbit:instance 12"}),
        json!({"comment": format!("orbit:{}", "a".repeat(59))}),
        json!({"destination": null}),
        json!({"route": null}),
        json!({"interface_in": null}),
        json!({"interface_out": null}),
        json!({"route": "yes"}),
        json!({"route": false, "interface_in": "wg0", "interface_out": "orbitinst0"}),
        json!({"direction": "out"}),
        json!({"interface_in": "-wg0"}),
        json!({"destination": "10.253.0.12/32"}),
        json!({"destination": "10.253.0.12/24"}),
        json!({"destination": "2001:DB8::1"}),
        json!({"destination": "2001:db8::1", "source": "10.0.0.1"}),
        json!({"log": "debug"}),
        json!({"destination_app": "Open'SSH"}),
        json!({"retain": true, "ensure": "absent"}),
        json!({"protocol": "icmp"}),
        json!({"argv": ["--force"]}),
    ] {
        assert_eq!(refused(change.clone()), Err(Failure::from("firewall.input_invalid")), "{change}");
    }
    assert_eq!(*ufw.applied.borrow(), Vec::<Vec<String>>::new());
}

#[test]
fn the_positional_legacy_forms_still_read_without_the_new_fields() {
    struct Table(&'static str);
    impl Ufw for Table {
        fn status(&self) -> Result<String, Failure> {
            Ok(self.0.to_owned())
        }
        fn records(&self, _: IpFamily) -> Result<String, Failure> {
            Err(Failure::from("test.records_unexpected"))
        }
        fn ipv6(&self) -> Result<bool, Failure> {
            Err(Failure::from("test.records_unexpected"))
        }
        fn apply(&self, _: &[String]) -> Result<(), Failure> {
            Ok(())
        }
    }
    let table = Table("Status: active\n\n     To                         Action      From\n     --                         ------      ----\n");
    assert_eq!(ensure_rule(&table, &json!(["allow", "22", "tcp", "any", "orbit", "absent"])), Ok(0));
    assert_eq!(ensure_rule(&table, &json!(["allow", "22", "tcp", "any", "orbit", "absent", true])), Ok(0));
    assert_eq!(ensure_rule(&table, &json!(["allow", "22", "tcp", "any", "orbit", "absent", false])), Ok(0));
    assert_eq!(ensure_rule(&table, &json!({"action": "allow", "port": "22", "protocol": "tcp", "source": "any",
        "comment": "orbit", "ensure": "absent", "destination": "any"})), Err(Failure::from("firewall.input_invalid")));
}
