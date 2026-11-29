//! Rules owned by their exact comment, and `ufw.rule.list`, against a double of ufw's record files. The real ufw runs are
//! in the pull request's proof.

use std::cell::{Cell, RefCell};

use serde_json::{json, Value};

use super::owned::{exact_comment, MAX_COMMENT_BYTES, MAX_RULES, UFW_WORDS};
use super::{ensure_rule, rule_list, Failure, IpFamily, Ufw};

/// ufw's two record files; each write switches them to the next scripted state.
struct Records {
    files: RefCell<[String; 2]>,
    next: RefCell<Vec<[String; 2]>>,
    active: Cell<bool>,
    ipv6: Cell<bool>,
    applied: RefCell<Vec<String>>,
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
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    String::from_utf8(text.bytes().flat_map(|b| [DIGITS[usize::from(b >> 4)], DIGITS[usize::from(b & 15)]]).collect()).expect("hex")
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
        self.applied.borrow_mut().push(args.join(" "));
        let mut next = self.next.borrow_mut();
        if !next.is_empty() {
            *self.files.borrow_mut() = next.remove(0);
        }
        Ok(())
    }
}

const T3: &str = "### tuple ### route:allow tcp 3773 10.253.0.12 any 0.0.0.0/0 in_wg0!out_br0";
const DATABASE: &str = "### tuple ### allow tcp 5432 10.44.0.1 any 10.253.0.12 in_br0";
const SSH4: &str = "### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 in_br0";
const SSH6: &str = "### tuple ### allow tcp 22 ::/0 any ::/0 in_br0";

fn t3(ensure: &str) -> Value {
    json!({"action": "allow", "route": true, "interface_in": "wg0", "interface_out": "br0", "source": "any",
        "destination": "10.253.0.12", "port": "3773", "protocol": "tcp", "comment": "acme:x-12-t3", "ensure": ensure})
}

fn ssh(ensure: &str) -> Value {
    json!({"action": "allow", "interface_in": "br0", "source": "any", "port": "22", "protocol": "tcp",
        "comment": "acme:ssh", "ensure": ensure})
}

#[test]
fn the_t3_route_rule_is_added_with_its_exact_comment_and_a_repeat_changes_nothing() {
    let owned = with(T3, "acme:x-12-t3");
    let ufw = Records::new(&[], &[]).then(&[&owned], &[]);
    assert_eq!(ensure_rule(&ufw, &t3("present")), Ok(1));
    assert_eq!(
        *ufw.applied.borrow(),
        ["route allow in on wg0 out on br0 from any to 10.253.0.12 port 3773 proto tcp comment acme:x-12-t3"]
    );
    assert_eq!(ensure_rule(&ufw, &t3("present")), Ok(0));
    // A delete that leaves the record fails the read-back.
    assert_eq!(ensure_rule(&ufw, &t3("absent")), Err(Failure::from("firewall.remove_verify_failed")));
    assert_eq!(ufw.applied.borrow().last().map(String::as_str), Some("--force route delete allow in on wg0 out on br0 from any to 10.253.0.12 port 3773 proto tcp"));
}

#[test]
fn a_foreign_record_with_the_same_traffic_refuses_before_any_write_whatever_its_action_log_or_comment() {
    for foreign in [
        with("### tuple ### route:deny tcp 3773 10.253.0.12 any 0.0.0.0/0 in_wg0!out_br0", "operator"),
        with("### tuple ### route:allow_log tcp 3773 10.253.0.12 any 0.0.0.0/0 in_wg0!out_br0", "acme:x-12-t3"),
        with(T3, "acme:x-12-t3\nmore"),
        with(T3, "acme:x-120-t3"),
        T3.to_owned(),
    ] {
        let ufw = Records::new(&[&foreign], &[]);
        for ensure in ["present", "absent"] {
            assert_eq!(ensure_rule(&ufw, &t3(ensure)), Err(Failure::from("firewall.rule_foreign")), "{foreign} {ensure}");
        }
        assert_eq!(*ufw.applied.borrow(), Vec::<String>::new());
    }
}

#[test]
fn a_route_rule_and_an_input_rule_are_different_traffic() {
    let route = with("### tuple ### route:allow tcp 80 10.44.0.1 any 10.253.0.12 in_br0", "acme:x-12-web");
    let input = with("### tuple ### allow tcp 80 10.44.0.1 any 10.253.0.12 in_br0", "operator");
    let ufw = Records::new(&[&route, &input], &[]).then(&[&input], &[]);
    let mut absent = json!({"action": "allow", "route": true, "interface_in": "br0", "source": "10.253.0.12",
        "destination": "10.44.0.1", "port": "80", "protocol": "tcp", "comment": "acme:x-12-web", "ensure": "absent"});
    assert_eq!(ensure_rule(&ufw, &absent), Ok(1));
    assert_eq!(*ufw.applied.borrow(), ["--force route delete allow in on br0 from 10.253.0.12 to 10.44.0.1 port 80 proto tcp"]);
    absent["route"] = json!(false);
    absent["comment"] = json!("acme:x-12-input");
    assert_eq!(ensure_rule(&ufw, &absent), Err(Failure::from("firewall.rule_foreign")));
}

#[test]
fn absent_deletes_its_own_record_on_an_inactive_firewall_and_present_refuses_there() {
    let owned = with(DATABASE, "acme:x-12-database");
    let ufw = Records::new(&[&owned], &[]).then(&[], &[]);
    ufw.active.set(false);
    let input = json!({"action": "allow", "interface_in": "br0", "source": "10.253.0.12", "destination": "10.44.0.1",
        "port": "5432", "protocol": "tcp", "comment": "acme:x-12-database", "ensure": "absent"});
    let mut present = input.clone();
    present["ensure"] = json!("present");
    assert_eq!(ensure_rule(&ufw, &present), Err(Failure::from("firewall.backend_inactive")));
    assert_eq!(ensure_rule(&ufw, &input), Ok(1));
    assert_eq!(*ufw.applied.borrow(), ["--force delete allow in on br0 from 10.253.0.12 to 10.44.0.1 port 5432 proto tcp"]);
    assert_eq!(ensure_rule(&ufw, &input), Ok(0));
}

#[test]
fn a_rule_from_and_to_anywhere_adds_and_deletes_each_family_on_its_own() {
    let (four, six) = (with(SSH4, "acme:ssh"), with(SSH6, "acme:ssh"));
    // A lost IPv6 half is added alone.
    let ufw = Records::new(&[&four], &[]).then(&[&four], &[&six]);
    assert_eq!(ensure_rule(&ufw, &ssh("present")), Ok(1));
    assert_eq!(*ufw.applied.borrow(), ["allow in on br0 from ::/0 to ::/0 port 22 proto tcp comment acme:ssh"]);
    assert_eq!(ensure_rule(&ufw, &ssh("present")), Ok(0));
    // A new rule adds both families, each on its own.
    let both = Records::new(&[], &[]).then(&[&four], &[]).then(&[&four], &[&six]);
    assert_eq!(ensure_rule(&both, &ssh("present")), Ok(2));
    assert_eq!(
        *both.applied.borrow(),
        [
            "allow in on br0 from 0.0.0.0/0 to 0.0.0.0/0 port 22 proto tcp comment acme:ssh",
            "allow in on br0 from ::/0 to ::/0 port 22 proto tcp comment acme:ssh"
        ]
    );
    // A half that is not added fails the read-back.
    let stuck = Records::new(&[&four], &[]).then(&[&four], &[]);
    assert_eq!(ensure_rule(&stuck, &ssh("present")), Err(Failure::from("firewall.verify_failed")));
    // Without IPv6 in ufw, the IPv4 record is the whole rule.
    let four_only = Records::new(&[&four], &[]);
    four_only.ipv6.set(false);
    assert_eq!(ensure_rule(&four_only, &ssh("present")), Ok(0));
    // Absent deletes the half that is left alone, on an inactive firewall too.
    let half = Records::new(&[], &[&six]).then(&[], &[]);
    half.active.set(false);
    assert_eq!(ensure_rule(&half, &ssh("absent")), Ok(1));
    assert_eq!(*half.applied.borrow(), ["--force delete allow in on br0 from ::/0 to ::/0 port 22 proto tcp"]);
}

#[test]
fn the_list_answers_tuples_and_marks_every_other_shape_unaddressable_without_failing() {
    let records = [
        with(T3, "acme:x-12-t3"),
        with("### tuple ### route:allow tcp 3773 10.253.0.120 any 0.0.0.0/0 in_wg0!out_br0", "acme:x-120-t3"),
        with(DATABASE, "acme:x-12-database"),
        with(SSH4, "acme:x-12-ssh"),
        with("### tuple ### allow tcp 22 0.0.0.0/0 any 10.0.0.0/8 OpenSSH - in", "acme:x-12-app"),
        with("### tuple ### allow tcp 80,443 0.0.0.0/0 any 0.0.0.0/0 in", "acme:x-12-ports"),
        with("### tuple ### allow vrrp any 0.0.0.0/0 any 0.0.0.0/0 in", "acme:x-12-vrrp"),
        with("### tuple ### allow tcp 80 0.0.0.0/0 any 0.0.0.0/0 in_wg+", "acme:x-12-wildcard"),
        with("### tuple ### reject tcp 25 0.0.0.0/0 any 0.0.0.0/0 in", "acme:x-12-reject"),
        with("### tuple ### allow_log tcp 81 0.0.0.0/0 any 0.0.0.0/0 in", "acme:x-12-log"),
        with("### tuple ### allow tcp 82 0.0.0.0/0 any 0.0.0.0/0 in", "acme:x-12-x\nsecond line"),
        with("### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 in", "operator"),
    ];
    let four: Vec<&str> = records.iter().map(String::as_str).collect();
    let six = [with(SSH6, "acme:x-12-ssh"), with("### tuple ### allow tcp 8080 ::/0 any 2001:db8::/64 in", "acme:x-12-net6")];
    let six: Vec<&str> = six.iter().map(String::as_str).collect();
    let ufw = Records::new(&four, &six);
    ufw.active.set(false);
    let listed = serde_json::to_value(rule_list(&ufw, &json!({"comment_prefix": "acme:x-12-"})).expect("list")).expect("json");
    let unaddressable = |comment: &str| json!({"unaddressable": true, "comment": comment});
    assert_eq!(
        listed,
        json!({"rules": [
            {"route": true, "action": "allow", "interface_in": "wg0", "interface_out": "br0", "source": "any",
                "destination": "10.253.0.12", "port": "3773", "protocol": "tcp", "comment": "acme:x-12-t3"},
            {"route": false, "action": "allow", "interface_in": "br0", "source": "10.253.0.12", "destination": "10.44.0.1",
                "port": "5432", "protocol": "tcp", "comment": "acme:x-12-database"},
            {"route": false, "action": "allow", "interface_in": "br0", "source": "any", "destination": "any",
                "port": "22", "protocol": "tcp", "comment": "acme:x-12-ssh"},
            unaddressable("acme:x-12-app"),
            unaddressable("acme:x-12-ports"),
            unaddressable("acme:x-12-vrrp"),
            unaddressable("acme:x-12-wildcard"),
            unaddressable("acme:x-12-reject"),
            unaddressable("acme:x-12-log"),
            unaddressable("acme:x-12-x\nsecond line"),
            unaddressable("acme:x-12-net6"),
        ]})
    );
    assert_eq!(*ufw.applied.borrow(), Vec::<String>::new(), "the list changes nothing");
}

#[test]
fn the_list_refuses_a_bad_prefix_and_too_many_rules() {
    let ufw = Records::new(&[], &[]);
    for input in [
        json!({"comment_prefix": ""}),
        json!({"comment_prefix": "acme:x'"}),
        json!({"comment_prefix": "acme:x\n"}),
        json!({"comment_prefix": "acme#"}),
        json!({"comment_prefix": "a".repeat(256)}),
        json!({}),
        json!({"comment_prefix": "acme:", "x": 1}),
    ] {
        assert_eq!(rule_list(&ufw, &input).map(|listed| listed.rules), Err(Failure::from("firewall.input_invalid")), "{input}");
    }
    let many: Vec<String> =
        (1..=MAX_RULES + 1).map(|port| with(&format!("### tuple ### allow tcp {port} 0.0.0.0/0 any 0.0.0.0/0 in"), &format!("acme:many-{port}"))).collect();
    let refs: Vec<&str> = many.iter().map(String::as_str).collect();
    let ufw = Records::new(&refs, &[]);
    assert_eq!(rule_list(&ufw, &json!({"comment_prefix": "acme:many-"})).map(|listed| listed.rules), Err(Failure::from("firewall.output_too_large")));
    let ufw = Records::new(&refs[..MAX_RULES], &[]);
    assert_eq!(rule_list(&ufw, &json!({"comment_prefix": "acme:many-"})).map(|listed| listed.rules.len()), Ok(MAX_RULES));
}

#[test]
fn out_of_scope_and_null_inputs_refuse_before_any_read_or_write() {
    struct Untouched;
    impl Ufw for Untouched {
        fn status(&self) -> Result<String, Failure> {
            Err(Failure::from("test.read"))
        }
        fn records(&self, _: IpFamily) -> Result<String, Failure> {
            Err(Failure::from("test.read"))
        }
        fn ipv6(&self) -> Result<bool, Failure> {
            Err(Failure::from("test.read"))
        }
        fn apply(&self, _: &[String]) -> Result<(), Failure> {
            Err(Failure::from("test.write"))
        }
    }
    for change in [
        json!({"comment": ""}),
        json!({"comment": "acme:x-12-it's"}),
        json!({"comment": "acme:x-12-\"t3\""}),
        json!({"comment": "acme:x-12-#t3"}),
        json!({"comment": "acme:x-12-t3\nmore"}),
        json!({"comment": "acme:x-12-\u{e9}"}),
        json!({"comment": "a".repeat(256)}),
        json!({"comment": "log"}),
        json!({"comment": "log-all"}),
        json!({"comment": "in"}),
        json!({"comment": "OUT"}),
        json!({"comment": "delete"}),
        json!({"comment": "acme:x-12-traffic out on WAN"}),
        json!({"comment": "acme:x-12-traffic in production"}),
        json!({"comment": "acme:x-12 t3"}),
        json!({"comment": "acme:x-12-t3\t"}),
        json!({"comment": "--rootdir=/tmp"}),
        json!({"comment": "--datadir=/tmp"}),
        json!({"comment": "-x"}),
        json!({"action": "deny"}),
        json!({"action": "reject"}),
        json!({"action": "limit"}),
        json!({"log": "log"}),
        json!({"direction": "out"}),
        json!({"source_port": "1000"}),
        json!({"destination_app": "OpenSSH"}),
        json!({"port": "1000:2000"}),
        json!({"port": "80,443"}),
        json!({"port": "any"}),
        json!({"port": "03773"}),
        json!({"protocol": "any"}),
        json!({"protocol": "vrrp"}),
        json!({"interface_in": "wg+"}),
        json!({"interface_in": "-wg0"}),
        json!({"interface_in": null}),
        json!({"interface_out": null}),
        json!({"route": null}),
        json!({"route": "yes"}),
        json!({"route": false}),
        json!({"interface_in": null, "interface_out": "br0"}),
        json!({"destination": null}),
        json!({"destination": "10.253.0.0/24"}),
        json!({"source": "2001:db8::/64", "destination": "any"}),
        json!({"destination": "2001:DB8::1"}),
        json!({"destination": "2001:db8::1", "source": "10.0.0.1"}),
        json!({"retain": true, "ensure": "absent"}),
        json!({"argv": ["--force"]}),
    ] {
        let mut input = t3("present");
        for (key, value) in change.as_object().expect("object") {
            input[key] = value.clone();
        }
        if change.get("interface_in").is_some_and(Value::is_null) && change.get("interface_out").is_some() {
            input.as_object_mut().expect("object").remove("interface_in");
        }
        assert_eq!(ensure_rule(&Untouched, &input), Err(Failure::from("firewall.input_invalid")), "{change}");
    }
}

#[test]
fn the_positional_legacy_forms_still_read_without_the_new_fields() {
    struct Table;
    impl Ufw for Table {
        fn status(&self) -> Result<String, Failure> {
            Ok("Status: active\n\n     To                         Action      From\n     --                         ------      ----\n".to_owned())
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
    assert_eq!(ensure_rule(&Table, &json!(["allow", "22", "tcp", "any", "orbit", "absent"])), Ok(0));
    assert_eq!(ensure_rule(&Table, &json!(["allow", "22", "tcp", "any", "orbit", "absent", true])), Ok(0));
    assert_eq!(ensure_rule(&Table, &json!(["allow", "22", "tcp", "any", "orbit", "absent", false])), Ok(0));
    // A tuple field selects the comment-owned form, which reads ufw's records instead of its numbered table.
    assert_eq!(
        ensure_rule(&Table, &json!({"action": "allow", "port": "22", "protocol": "tcp", "source": "any", "comment": "acme:ssh",
            "ensure": "absent", "destination": "any"})),
        Err(Failure::from("test.records_unexpected"))
    );
}

#[test]
fn addresses_compare_as_parsed_values_as_ufw_rewrites_them() {
    // ufw keeps the IPv6 address `::c000:201` as `::192.0.2.1`.
    let kept = "### tuple ### allow tcp 5432 ::192.0.2.1 any ::/0 in_br0";
    let input = json!({"action": "allow", "interface_in": "br0", "source": "any", "destination": "::c000:201", "port": "5432",
        "protocol": "tcp", "comment": "acme:x-12-v6", "ensure": "present"});
    let ours = with(kept, "acme:x-12-v6");
    let ufw = Records::new(&[], &[&ours]).then(&[], &[]);
    assert_eq!(ensure_rule(&ufw, &input), Ok(0));
    let listed = serde_json::to_value(rule_list(&ufw, &json!({"comment_prefix": "acme:x-12-"})).expect("list")).expect("json");
    assert_eq!(listed["rules"][0]["destination"], json!("::c000:201"));
    let mut absent = input.clone();
    absent["ensure"] = json!("absent");
    assert_eq!(ensure_rule(&ufw, &absent), Ok(1));
    // An operator's record of the same address refuses before any write.
    let foreign = with(kept, "operator");
    let ufw = Records::new(&[], &[&foreign]);
    assert_eq!(ensure_rule(&ufw, &input), Err(Failure::from("firewall.rule_foreign")));
    assert_eq!(ensure_rule(&ufw, &absent), Err(Failure::from("firewall.rule_foreign")));
    assert_eq!(*ufw.applied.borrow(), Vec::<String>::new());
}

#[test]
fn without_usable_ipv6_ufw_manages_ipv4_alone_and_its_ipv6_records_are_not_read() {
    let (four, six) = (with(SSH4, "acme:ssh"), with(SSH6, "acme:ssh"));
    // A new rule from and to anywhere is the IPv4 record alone, and a repeat changes nothing.
    let new = Records::new(&[], &[]).then(&[&four], &[]);
    new.ipv6.set(false);
    assert_eq!(ensure_rule(&new, &ssh("present")), Ok(1));
    assert_eq!(*new.applied.borrow(), ["allow in on br0 from 0.0.0.0/0 to 0.0.0.0/0 port 22 proto tcp comment acme:ssh"]);
    assert_eq!(ensure_rule(&new, &ssh("present")), Ok(0));
    // After a dual-family add, with IPv6 no longer usable: absent deletes the IPv4 half and is done, as `ufw delete` is.
    let both = Records::new(&[&four], &[&six]).then(&[], &[&six]);
    both.ipv6.set(false);
    both.active.set(false);
    assert_eq!(ensure_rule(&both, &ssh("absent")), Ok(1));
    assert_eq!(*both.applied.borrow(), ["--force delete allow in on br0 from 0.0.0.0/0 to 0.0.0.0/0 port 22 proto tcp"]);
    assert_eq!(ensure_rule(&both, &ssh("absent")), Ok(0));
    assert_eq!(rule_list(&both, &json!({"comment_prefix": "acme:"})).map(|listed| listed.rules.len()), Ok(0));
}

#[test]
fn a_comment_or_prefix_is_one_plain_token_and_never_a_word_ufw_reads_as_syntax() {
    assert_eq!(UFW_WORDS.len(), 50);
    let ufw = Records::new(&[], &[]);
    for word in UFW_WORDS {
        for text in [(*word).to_owned(), word.to_uppercase()] {
            assert!(!exact_comment(&text), "{text}");
            let mut input = t3("present");
            input["comment"] = json!(text);
            assert_eq!(ensure_rule(&ufw, &input), Err(Failure::from("firewall.input_invalid")), "{text}");
            assert_eq!(rule_list(&ufw, &json!({"comment_prefix": text})).map(|listed| listed.rules), Err(Failure::from("firewall.input_invalid")), "{text}");
        }
    }
    assert_eq!(*ufw.applied.borrow(), Vec::<String>::new());
    // A word inside a token is plain data: ufw reads the whole argv element as the comment.
    for text in ["acme:x-12-t3", "orbit:instance-12-node-service-10.44.0.11-8094", "acme:x-12-log", "in:x", "a/b_c.d", &"a".repeat(MAX_COMMENT_BYTES)] {
        assert!(exact_comment(text), "{text}");
    }
}
