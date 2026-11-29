//! Rules owned by their exact comment, and `ufw.rule.list`, against a double of `ufw show added`. The real ufw runs are in
//! the pull request's proof.

use std::cell::{Cell, RefCell};

use serde_json::{json, Value};

use super::owned::MAX_RULES;
use super::{ensure_rule, rule_list, Failure, Ufw};

const T3: &str = "route allow in on wg0 out on orbitinst0 to 10.253.0.12 port 3773 proto tcp";
const DATABASE: &str = "allow in on orbitinst0 from 10.253.0.12 to 10.44.0.1 port 5432 proto tcp";
const REMOTE: &str =
    "route allow in on orbitinst0 out on wg0 from 10.253.0.12 to 10.44.0.11 port 8094 proto tcp";

/// `ufw show added` as ufw keeps it: one line per specification, so adding a specification again only changes its comment, as
/// ufw's "Rule updated" does.
struct Added {
    lines: RefCell<Vec<(String, Option<String>)>>,
    active: Cell<bool>,
    applied: RefCell<Vec<Vec<String>>>,
}

impl Added {
    fn new(lines: &[(&str, Option<&str>)]) -> Self {
        Self {
            lines: RefCell::new(
                lines
                    .iter()
                    .map(|(spec, comment)| ((*spec).to_owned(), comment.map(str::to_owned)))
                    .collect(),
            ),
            active: Cell::new(true),
            applied: RefCell::new(Vec::new()),
        }
    }

    fn specs(&self) -> Vec<String> {
        self.lines
            .borrow()
            .iter()
            .map(|(spec, _)| spec.clone())
            .collect()
    }
}

impl Ufw for Added {
    fn status(&self) -> Result<String, Failure> {
        Ok(if self.active.get() {
            "Status: active\n"
        } else {
            "Status: inactive\n"
        }
        .to_owned())
    }

    fn added(&self) -> Result<String, Failure> {
        let lines: Vec<String> = self
            .lines
            .borrow()
            .iter()
            .map(|(spec, comment)| match comment {
                Some(comment) => format!("ufw {spec} comment '{comment}'"),
                None => format!("ufw {spec}"),
            })
            .collect();
        Ok(format!("Added user rules (see 'ufw status' for running firewall):\n{}", lines.join("\n")))
    }

    fn apply(&self, args: &[String]) -> Result<(), Failure> {
        self.applied.borrow_mut().push(args.to_vec());
        let mut lines = self.lines.borrow_mut();
        if let Some(rest) = args.strip_prefix(&["--force".to_owned()]) {
            let spec = match rest {
                [route, delete, rule @ ..] if route == "route" && delete == "delete" => {
                    format!("route {}", rule.join(" "))
                }
                [delete, rule @ ..] if delete == "delete" => rule.join(" "),
                _ => return Err(Failure::from("firewall.apply_failed")),
            };
            lines.retain(|(line, _)| *line != spec);
            return Ok(());
        }
        let [rule @ .., word, comment] = args else {
            return Err(Failure::from("firewall.apply_failed"));
        };
        if word != "comment" {
            return Err(Failure::from("firewall.apply_failed"));
        }
        let spec = rule.join(" ");
        match lines.iter_mut().find(|(line, _)| *line == spec) {
            Some(line) => line.1 = Some(comment.clone()),
            None => lines.push((spec, Some(comment.clone()))),
        }
        Ok(())
    }
}

fn t3(ensure: &str) -> Value {
    json!({"action": "allow", "route": true, "interface_in": "wg0", "interface_out": "orbitinst0", "source": "any",
        "destination": "10.253.0.12", "port": "3773", "protocol": "tcp", "comment": "orbit:instance-12-t3", "ensure": ensure})
}

fn database(ensure: &str) -> Value {
    json!({"action": "allow", "interface_in": "orbitinst0", "source": "10.253.0.12", "destination": "10.44.0.1", "port": "5432",
        "protocol": "tcp", "comment": "orbit:instance-12-database", "ensure": ensure})
}

fn words(text: &str) -> Vec<String> {
    text.split(' ').map(str::to_owned).collect()
}

#[test]
fn both_rule_shapes_are_added_with_their_exact_comment_and_a_repeat_changes_nothing() {
    let ufw = Added::new(&[("allow 22/tcp", Some("operator"))]);
    assert_eq!(ensure_rule(&ufw, &t3("present")), Ok(1));
    assert_eq!(ensure_rule(&ufw, &database("present")), Ok(1));
    let mut remote = database("present");
    remote["route"] = json!(true);
    remote["interface_out"] = json!("wg0");
    remote["destination"] = json!("10.44.0.11");
    remote["port"] = json!("8094");
    remote["comment"] = json!("orbit:instance-12-node-service-10.44.0.11-8094");
    assert_eq!(ensure_rule(&ufw, &remote), Ok(1));
    assert_eq!(
        *ufw.applied.borrow(),
        [
            [words(T3), words("comment orbit:instance-12-t3")].concat(),
            [words(DATABASE), words("comment orbit:instance-12-database")].concat(),
            [
                words(REMOTE),
                words("comment orbit:instance-12-node-service-10.44.0.11-8094")
            ]
            .concat(),
        ]
    );
    assert_eq!(ensure_rule(&ufw, &t3("present")), Ok(0));
    assert_eq!(ensure_rule(&ufw, &database("present")), Ok(0));
    assert_eq!(ufw.applied.borrow().len(), 3);
}

#[test]
fn a_rule_from_and_to_anywhere_takes_ufws_short_form_and_any_protocol_is_one_line_each() {
    let ufw = Added::new(&[]);
    let input = json!({"action": "deny", "port": "9000:9010", "protocol": "any", "source": "any", "comment": "orbit:range",
        "ensure": "present"});
    assert_eq!(ensure_rule(&ufw, &input), Ok(2));
    assert_eq!(ufw.specs(), ["deny 9000:9010/tcp", "deny 9000:9010/udp"]);
    let mut absent = input;
    absent["ensure"] = json!("absent");
    assert_eq!(ensure_rule(&ufw, &absent), Ok(2));
    assert_eq!(
        *ufw.applied.borrow().last().expect("delete"),
        words("--force delete deny 9000:9010/udp")
    );
    assert_eq!(ufw.specs(), Vec::<String>::new());
}

#[test]
fn absent_deletes_only_the_line_with_its_comment_and_works_on_an_inactive_firewall() {
    let ufw = Added::new(&[
        (T3, Some("orbit:instance-12-t3")),
        (DATABASE, Some("orbit:instance-12-database")),
    ]);
    ufw.active.set(false);
    // A present rule still needs the running firewall it is placed in.
    assert_eq!(
        ensure_rule(&ufw, &t3("present")),
        Err(Failure::from("firewall.backend_inactive"))
    );
    assert_eq!(ensure_rule(&ufw, &t3("absent")), Ok(1));
    assert_eq!(*ufw.applied.borrow(), [words("--force route delete allow in on wg0 out on orbitinst0 to 10.253.0.12 port 3773 proto tcp")]);
    assert_eq!(ufw.specs(), [DATABASE]);
    assert_eq!(ensure_rule(&ufw, &t3("absent")), Ok(0));
    assert_eq!(ensure_rule(&ufw, &database("absent")), Ok(1));
    assert_eq!(
        *ufw.applied.borrow().last().expect("delete"),
        [words("--force delete"), words(DATABASE)].concat()
    );
    assert_eq!(ufw.specs(), Vec::<String>::new());
}

#[test]
fn a_foreign_line_with_the_same_specification_is_refused_before_any_change() {
    for foreign in [Some("orbit:instance-120-t3"), Some("operator"), None] {
        let ufw = Added::new(&[
            (DATABASE, Some("orbit:instance-12-database")),
            (T3, foreign),
        ]);
        assert_eq!(
            ensure_rule(&ufw, &t3("absent")),
            Err(Failure::from("firewall.rule_foreign")),
            "{foreign:?}"
        );
        // ufw would only change the line's comment, so a present rule cannot take it over either.
        assert_eq!(
            ensure_rule(&ufw, &t3("present")),
            Err(Failure::from("firewall.rule_foreign")),
            "{foreign:?}"
        );
        assert!(ufw.applied.borrow().is_empty());
        assert_eq!(ufw.specs(), [DATABASE, T3]);
    }
}

#[test]
fn a_line_that_survives_its_delete_fails_the_read_back() {
    struct Stuck(Added);
    impl Ufw for Stuck {
        fn status(&self) -> Result<String, Failure> {
            self.0.status()
        }
        fn added(&self) -> Result<String, Failure> {
            self.0.added()
        }
        fn apply(&self, _: &[String]) -> Result<(), Failure> {
            Ok(())
        }
    }
    let ufw = Stuck(Added::new(&[(T3, Some("orbit:instance-12-t3"))]));
    assert_eq!(
        ensure_rule(&ufw, &t3("absent")),
        Err(Failure::from("firewall.remove_verify_failed"))
    );
    let empty = Stuck(Added::new(&[]));
    assert_eq!(
        ensure_rule(&empty, &t3("present")),
        Err(Failure::from("firewall.verify_failed"))
    );
}

#[test]
fn the_list_answers_the_rules_under_a_prefix_as_tuples_that_delete_them() {
    let ufw = Added::new(&[
        (T3, Some("orbit:instance-12-t3")),
        (
            "route allow in on wg0 out on orbitinst0 to 10.253.0.120 port 3773 proto tcp",
            Some("orbit:instance-120-t3"),
        ),
        (DATABASE, Some("orbit:instance-12-database")),
        ("allow 22/tcp", Some("operator")),
        ("allow 80/tcp", None),
        (
            REMOTE,
            Some("orbit:instance-12-node-service-10.44.0.11-8094"),
        ),
    ]);
    ufw.active.set(false);
    let listed = rule_list(&ufw, &json!({"comment_prefix": "orbit:instance-12-"})).expect("list");
    assert_eq!(
        serde_json::to_value(&listed).expect("json"),
        json!({"rules": [
            {"route": true, "action": "allow", "interface_in": "wg0", "interface_out": "orbitinst0", "source": "any",
                "destination": "10.253.0.12", "port": "3773", "protocol": "tcp", "comment": "orbit:instance-12-t3"},
            {"route": false, "action": "allow", "interface_in": "orbitinst0", "source": "10.253.0.12", "destination": "10.44.0.1",
                "port": "5432", "protocol": "tcp", "comment": "orbit:instance-12-database"},
            {"route": true, "action": "allow", "interface_in": "orbitinst0", "interface_out": "wg0", "source": "10.253.0.12",
                "destination": "10.44.0.11", "port": "8094", "protocol": "tcp",
                "comment": "orbit:instance-12-node-service-10.44.0.11-8094"},
        ]})
    );
    assert!(ufw.applied.borrow().is_empty(), "the list changes nothing");
    // Each answered tuple, sent back with `ensure: absent`, deletes its line on the inactive firewall.
    for rule in serde_json::to_value(&listed).expect("json")["rules"]
        .as_array()
        .expect("rules")
    {
        let mut input = rule.clone();
        input["ensure"] = json!("absent");
        assert_eq!(ensure_rule(&ufw, &input), Ok(1), "{rule}");
    }
    assert_eq!(
        rule_list(&ufw, &json!({"comment_prefix": "orbit:instance-12-"}))
            .expect("list")
            .rules,
        []
    );
    assert_eq!(
        rule_list(&ufw, &json!({"comment_prefix": "orbit:instance-120-"}))
            .expect("list")
            .rules
            .len(),
        1
    );
    assert_eq!(ufw.lines.borrow().len(), 3);
}

#[test]
fn the_list_refuses_a_matching_line_it_cannot_address_a_bad_prefix_and_too_many_rules() {
    for line in [
        "allow 80",
        "allow in on orbitinst0 to any port 80",
        "limit 22/tcp",
        "allow out 22/tcp",
        "allow from 10.0.0.1 port 53 to any port 53 proto udp",
        "allow in on orbitinst0 log to any port 80 proto tcp",
        "allow Apache",
    ] {
        let ufw = Added::new(&[(line, Some("orbit:instance-12-old"))]);
        let refused = rule_list(&ufw, &json!({"comment_prefix": "orbit:instance-12-"}))
            .map(|listed| listed.rules);
        assert_eq!(
            refused,
            Err(Failure::from("firewall.rule_unaddressable")),
            "{line}"
        );
        assert_eq!(
            rule_list(&ufw, &json!({"comment_prefix": "orbit:instance-13-"}))
                .map(|listed| listed.rules.len()),
            Ok(0)
        );
    }
    let ufw = Added::new(&[]);
    for input in [
        json!({"comment_prefix": "instance-12-"}),
        json!({"comment_prefix": "orbit:a b"}),
        json!({}),
        json!({"comment_prefix": "orbit:", "x": 1}),
    ] {
        assert_eq!(
            rule_list(&ufw, &input).map(|listed| listed.rules),
            Err(Failure::from("firewall.input_invalid")),
            "{input}"
        );
    }
    let many: Vec<(String, Option<String>)> = (1..=MAX_RULES + 1)
        .map(|port| {
            (
                format!("allow {port}/tcp"),
                Some(format!("orbit:many-{port}")),
            )
        })
        .collect();
    let ufw = Added {
        lines: RefCell::new(many),
        active: Cell::new(true),
        applied: RefCell::new(Vec::new()),
    };
    assert_eq!(
        rule_list(&ufw, &json!({"comment_prefix": "orbit:many-"})).map(|listed| listed.rules),
        Err(Failure::from("firewall.output_too_large"))
    );
    ufw.lines.borrow_mut().pop();
    assert_eq!(
        rule_list(&ufw, &json!({"comment_prefix": "orbit:many-"})).map(|listed| listed.rules.len()),
        Ok(MAX_RULES)
    );
}

#[test]
fn the_tuple_inputs_are_typed_and_only_go_with_an_exact_comment() {
    let ufw = Added::new(&[]);
    let refused = |change: Value| {
        let mut input = t3("present");
        for (key, value) in change.as_object().expect("object") {
            input[key] = value.clone();
        }
        ensure_rule(&ufw, &input)
    };
    for change in [
        // The tuple fields with a comment that is not exact: today's input refuses them, byte for byte.
        json!({"comment": "orbit instance-12-t3"}),
        json!({"comment": "orbit"}),
        json!({"comment": "orbit:"}),
        json!({"comment": "orbit:instance 12"}),
        json!({"comment": "orbit:it's"}),
        json!({"comment": format!("orbit:{}", "a".repeat(59))}),
        json!({"interface_out": "orbitinst0", "route": false}),
        json!({"interface_in": "-wg0"}),
        json!({"interface_in": "wg0 out"}),
        json!({"interface_in": "a-very-long-name0"}),
        json!({"destination": "10.253.0.12/32"}),
        json!({"destination": "10.253.0.12/24"}),
        json!({"destination": "0.0.0.0/0"}),
        json!({"destination": "010.253.0.12"}),
        json!({"destination": "2001:DB8::1"}),
        json!({"destination": "2001:db8::1", "source": "10.0.0.1"}),
        json!({"destination": "anywhere"}),
        json!({"retain": true, "ensure": "absent"}),
        json!({"route": "yes"}),
        json!({"protocol": "icmp"}),
        json!({"action": "limit"}),
        json!({"ensure": "gone"}),
        json!({"argv": ["--force"]}),
    ] {
        assert_eq!(
            refused(change.clone()),
            Err(Failure::from("firewall.input_invalid")),
            "{change}"
        );
    }
    assert!(ufw.applied.borrow().is_empty());
    // An IPv6 network written as ufw writes it is addressed.
    assert_eq!(refused(json!({"destination": "2001:db8::/64"})), Ok(1));
    assert_eq!(*ufw.applied.borrow(), [words("route allow in on wg0 out on orbitinst0 to 2001:db8::/64 port 3773 proto tcp comment orbit:instance-12-t3")]);
}
