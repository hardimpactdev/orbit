//! `incus.acl.read`: one network ACL in one project. It changes nothing.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;

use crate::acl::etag_token;
use crate::api::API_FAILED;
use crate::{connect, input, Failure};

/// What the read answers, as the receipt's output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum AclRead {
    /// Incus holds no such ACL in the project. A project Incus does not hold reads the same.
    Absent,
    /// The ACL as Incus holds it.
    Present {
        /// The project that owns it. Incus must report the requested project; a shared ACL from `default` is refused.
        project: String,
        /// Its description.
        description: String,
        /// Its configuration, as a map of strings.
        config: BTreeMap<String, String>,
        /// Its ingress rules, in Incus's order.
        ingress: Vec<AclRule>,
        /// Its egress rules, in Incus's order.
        egress: Vec<AclRule>,
        /// The URL of each resource that uses it, as Incus answers them.
        used_by: Vec<String>,
        /// The `ETag` of this GET. `incus.acl.ensure` sends it back as the `PUT`'s `If-Match`.
        etag: String,
    },
}

/// One ACL rule, each field a string and empty when Incus leaves it unset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct AclRule {
    /// `allow`, `allow-stateless`, `drop` or `reject`.
    pub action: String,
    /// `enabled`, `disabled` or `logged`.
    pub state: String,
    /// The rule's description, empty when unset.
    pub description: String,
    /// The source, empty when unset.
    pub source: String,
    /// The destination, empty when unset.
    pub destination: String,
    /// The protocol, empty when unset.
    pub protocol: String,
    /// The source port, empty when unset.
    pub source_port: String,
    /// The destination port, empty when unset.
    pub destination_port: String,
    /// The ICMP type, empty when unset.
    pub icmp_type: String,
    /// The ICMP code, empty when unset.
    pub icmp_code: String,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    socket: Option<String>,
    project: String,
    name: String,
    timeout_ms: u64,
}

/// Reads one network ACL with `GET /1.0/network-acls/<name>?project=<project>`.
///
/// # Errors
///
/// `incus.input_invalid` for an input outside the admitted shape; `incus.api_failed` for an Incus error other than a
/// missing ACL, or an answer for another name or project, without an `ETag`, or without the fields read;
/// `incus.operation_timeout` past the deadline.
pub fn acl_read(raw: &Value) -> Result<AclRead, Failure> {
    let input: Input = input(raw)?;
    let client = connect(
        input.socket.as_deref(),
        input.timeout_ms,
        &[&input.project, &input.name],
    )?;
    let url = format!("/1.0/network-acls/{}?project={}", input.name, input.project);
    let Some((acl, etag)) = client.get(&url)? else {
        return Ok(AclRead::Absent);
    };
    let malformed = |what: &str| Failure::new(API_FAILED, format!("{url}: {what}"));
    if acl["name"] != input.name.as_str() {
        return Err(malformed("another ACL's name"));
    }
    // Incus fills this from the project that holds the ACL. With `features.networks` off that is `default`, so a
    // same-name ACL from `default` must not be reported as the requested project's.
    let project = match acl["project"].as_str() {
        Some(project) if !project.is_empty() => project.to_owned(),
        _ => return Err(malformed("no project")),
    };
    if project != input.project {
        return Err(malformed("another project's ACL"));
    }
    let etag = match etag {
        Some(etag) if etag_token(&etag) => etag,
        _ => return Err(malformed("no ETag")),
    };
    let description = acl["description"]
        .as_str()
        .ok_or_else(|| malformed("no description"))?
        .to_owned();
    let config = string_map(&acl["config"])
        .ok_or_else(|| malformed("a config value that is not a string"))?;
    let ingress =
        rules(&acl["ingress"]).ok_or_else(|| malformed("an ingress rule that is not strings"))?;
    let egress =
        rules(&acl["egress"]).ok_or_else(|| malformed("an egress rule that is not strings"))?;
    let used_by = match acl.get("used_by").ok_or_else(|| malformed("no used_by"))? {
        Value::Null => Vec::new(),
        users => users
            .as_array()
            .and_then(|users| {
                users
                    .iter()
                    .map(|user| user.as_str().map(str::to_owned))
                    .collect()
            })
            .ok_or_else(|| malformed("a used_by that is not a list of strings"))?,
    };
    Ok(AclRead::Present {
        project,
        description,
        config,
        ingress,
        egress,
        used_by,
        etag,
    })
}

/// A configuration object of strings, or `None` when it is not an object or a value is not a string.
pub(crate) fn string_map(value: &Value) -> Option<BTreeMap<String, String>> {
    value
        .as_object()?
        .iter()
        .map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_owned())))
        .collect()
}

fn rules(value: &Value) -> Option<Vec<AclRule>> {
    value.as_array()?.iter().map(rule).collect()
}

fn rule(value: &Value) -> Option<AclRule> {
    let field = |name: &str| {
        value.get(name).map_or(Some(String::new()), |field| {
            field.as_str().map(str::to_owned)
        })
    };
    Some(AclRule {
        action: field("action")?,
        state: field("state")?,
        description: field("description")?,
        source: field("source")?,
        destination: field("destination")?,
        protocol: field("protocol")?,
        source_port: field("source_port")?,
        destination_port: field("destination_port")?,
        icmp_type: field("icmp_type")?,
        icmp_code: field("icmp_code")?,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::acl_read;
    use crate::acl_ensure;
    use crate::fake::Fake;
    use crate::Failure;

    fn code<T>(result: Result<T, Failure>) -> Result<T, &'static str> {
        result.map_err(|failure| failure.code)
    }

    fn order(fake: &Fake) -> serde_json::Value {
        json!({"socket": fake.socket(), "project": "p1", "name": "a1", "timeout_ms": 2000})
    }

    fn stored() -> serde_json::Value {
        json!({
            "name": "a1",
            "project": "p1",
            "description": "boundary",
            "config": {"user.note": "kept"},
            "ingress": [{"action": "allow", "state": "enabled", "source": "10.0.0.1/32"}],
            "egress": [{"action": "reject", "state": "logged", "destination": "10.1.0.1/32", "protocol": "tcp", "destination_port": "443", "description": "Orbit Node service:443"}],
            "used_by": ["/1.0/instances/box?project=p1"]
        })
    }

    #[test]
    fn a_missing_acl_reads_absent_and_a_repeat_reads_it_again() {
        let fake = Fake::new();
        let target = "/1.0/network-acls/a1?project=p1";
        assert!(matches!(
            code(acl_read(&order(&fake))),
            Ok(super::AclRead::Absent)
        ));
        assert!(matches!(
            code(acl_read(&order(&fake))),
            Ok(super::AclRead::Absent)
        ));
        let calls = fake.calls();
        assert_eq!(calls.len(), 2, "a repeat is a fresh read");
        assert!(calls
            .iter()
            .all(|call| call.method == "GET" && call.target == target));
        assert!(fake.doc(target).is_none(), "a read stores nothing");
    }

    #[test]
    fn a_present_acl_reads_its_rules_config_and_users() {
        let fake = Fake::new();
        fake.insert("/1.0/network-acls/a1?project=p1", stored());
        let read = code(acl_read(&order(&fake))).expect("the read");
        let super::AclRead::Present {
            project,
            description,
            config,
            ingress,
            egress,
            used_by,
            etag,
        } = read
        else {
            panic!("present")
        };
        assert_eq!(project, "p1", "the receipt names the owning project");
        assert_eq!(etag, "\"t1\"", "the receipt returns the GET's ETag");
        assert_eq!(description, "boundary");
        assert_eq!(config.get("user.note").map(String::as_str), Some("kept"));
        assert_eq!(ingress.len(), 1);
        assert_eq!(ingress[0].source, "10.0.0.1/32");
        assert_eq!(ingress[0].destination, "");
        assert_eq!(egress[0].destination_port, "443");
        assert_eq!(egress[0].description, "Orbit Node service:443");
        assert_eq!(used_by, vec!["/1.0/instances/box?project=p1".to_owned()]);
        let rule = serde_json::to_value(&egress[0]).expect("the rule as JSON");
        let keys: std::collections::BTreeSet<&str> = rule
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        let fields: std::collections::BTreeSet<&str> =
            crate::acl::RULE_FIELDS.into_iter().collect();
        assert_eq!(
            keys, fields,
            "a read answers every field the ensure compares"
        );
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
    }

    #[test]
    fn an_answer_for_another_name_fails_and_writes_nothing() {
        let fake = Fake::new();
        let mut other = stored();
        other["name"] = json!("other");
        fake.insert("/1.0/network-acls/a1?project=p1", other);
        assert_eq!(
            code(acl_read(&order(&fake))).err(),
            Some("incus.api_failed")
        );
        assert_eq!(fake.calls().len(), 1);
        assert_eq!(
            fake.doc("/1.0/network-acls/a1?project=p1")
                .expect("untouched")["name"],
            "other"
        );
    }

    #[test]
    fn a_null_used_by_reads_as_no_users() {
        let fake = Fake::new();
        let mut acl = stored();
        acl["used_by"] = serde_json::Value::Null;
        fake.insert("/1.0/network-acls/a1?project=p1", acl);
        let super::AclRead::Present { used_by, .. } =
            code(acl_read(&order(&fake))).expect("the read")
        else {
            panic!("present")
        };
        assert_eq!(used_by, Vec::<String>::new());
    }

    #[test]
    fn an_unknown_field_or_a_bad_name_fails_before_any_request() {
        let fake = Fake::new();
        let mut order = order(&fake);
        order["command"] = json!("incus network acl show");
        assert_eq!(code(acl_read(&order)).err(), Some("incus.input_invalid"));
        order =
            json!({"socket": fake.socket(), "project": "p1", "name": "../a1", "timeout_ms": 2000});
        assert_eq!(code(acl_read(&order)).err(), Some("incus.input_invalid"));
        assert_eq!(fake.calls(), Vec::new());
    }

    #[test]
    fn a_same_name_acl_from_another_project_fails_and_is_not_relabelled() {
        let fake = Fake::new();
        let target = "/1.0/network-acls/a1?project=p1";
        let mut acl = stored();
        acl["project"] = json!("default");
        fake.insert(target, acl);
        assert_eq!(
            code(acl_read(&order(&fake))).err(),
            Some("incus.api_failed"),
            "a default-project ACL is not this project's"
        );
        assert_eq!(fake.doc(target).expect("untouched")["project"], "default");
    }

    #[test]
    fn an_answer_without_a_project_or_an_etag_fails() {
        let fake = Fake::new();
        let target = "/1.0/network-acls/a1?project=p1";
        for project in [json!(null), json!(1), json!("")] {
            let mut acl = stored();
            acl["project"] = project;
            fake.insert(target, acl);
            assert_eq!(
                code(acl_read(&order(&fake))).err(),
                Some("incus.api_failed")
            );
        }
        fake.insert(target, stored());
        fake.hide_etag(target);
        assert_eq!(
            code(acl_read(&order(&fake))).err(),
            Some("incus.api_failed"),
            "a present ACL with no ETag cannot precondition a write"
        );
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
    }

    fn endpoint(port: &str, description: &str) -> serde_json::Value {
        json!({
            "action": "allow",
            "state": "enabled",
            "description": description,
            "destination": "10.1.0.1/32",
            "protocol": "tcp",
            "destination_port": port
        })
    }

    fn document(egress: serde_json::Value) -> serde_json::Value {
        let mut acl = json!({
            "name": "a1",
            "project": "p1",
            "description": "",
            "config": {},
            "ingress": [],
            "egress": [],
            "used_by": []
        });
        acl["egress"] = egress;
        acl
    }

    fn ensure_order(fake: &Fake, etag: &str, egress: serde_json::Value) -> serde_json::Value {
        let mut order = json!({
            "socket": fake.socket(),
            "project": "p1",
            "name": "a1",
            "state": "present",
            "timeout_ms": 2000,
            "etag": etag,
            "description": "",
            "egress": []
        });
        order["egress"] = egress;
        order
    }

    fn ports(doc: &serde_json::Value) -> Vec<String> {
        doc["egress"]
            .as_array()
            .expect("egress")
            .iter()
            .map(|rule| {
                rule["destination_port"]
                    .as_str()
                    .expect("a port")
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn a_concurrent_edit_rejects_the_planned_etag_until_a_fresh_read_plans_again() {
        let fake = Fake::new();
        let target = "/1.0/network-acls/a1?project=p1";
        fake.insert(target, document(json!([endpoint("443", "kept")])));
        let super::AclRead::Present { etag, .. } =
            code(acl_read(&order(&fake))).expect("the planning read")
        else {
            panic!("present")
        };
        assert_eq!(etag, "\"t1\"");
        fake.revise(
            target,
            document(json!([
                endpoint("443", "kept"),
                endpoint("80", "concurrent")
            ])),
        );
        let stale = ensure_order(
            &fake,
            &etag,
            json!([endpoint("443", "kept"), endpoint("22", "added")]),
        );
        let before = fake.calls().len();
        assert_eq!(
            code(acl_ensure(&stale)).err(),
            Some("incus.acl_changed"),
            "ensure does not write under a newer ETag"
        );
        assert!(
            fake.calls()[before..]
                .iter()
                .all(|call| call.method == "GET"),
            "a mismatch writes nothing"
        );
        assert_eq!(
            ports(&fake.doc(target).expect("kept")),
            vec!["443".to_owned(), "80".to_owned()]
        );

        let super::AclRead::Present {
            etag: fresh,
            egress,
            ..
        } = code(acl_read(&order(&fake))).expect("the fresh read")
        else {
            panic!("present")
        };
        assert_eq!(fresh, "\"t2\"");
        assert!(
            egress.iter().any(|rule| rule.destination_port == "80"),
            "the fresh read sees the concurrent rule"
        );
        let planned = ensure_order(
            &fake,
            &fresh,
            json!([
                endpoint("443", "kept"),
                endpoint("80", "concurrent"),
                endpoint("22", "added")
            ]),
        );
        assert_eq!(code(acl_ensure(&planned)).ok(), Some(1));
        assert_eq!(
            ports(&fake.doc(target).expect("planned")),
            vec!["443".to_owned(), "80".to_owned(), "22".to_owned()]
        );
        let calls = fake.calls();
        let put = calls
            .iter()
            .find(|call| call.method == "PUT")
            .expect("one put");
        assert_eq!(
            put.if_match.as_deref(),
            Some(fresh.as_str()),
            "the PUT uses the fresh read's ETag"
        );
    }

    #[test]
    fn an_etag_on_a_delete_is_refused_before_any_delete_and_a_bad_etag_sends_nothing() {
        let fake = Fake::new();
        let target = "/1.0/network-acls/a1?project=p1";
        fake.insert(target, document(json!([])));
        fake.revise(target, document(json!([endpoint("80", "concurrent")])));
        let mut order = json!({
            "socket": fake.socket(),
            "project": "p1",
            "name": "a1",
            "state": "absent",
            "timeout_ms": 2000,
            "etag": "\"t1\""
        });
        // "t1" is the ETag from before the revise; "t2" is the live one. Both are the same input refusal.
        for etag in ["\"t1\"", "\"t2\""] {
            order["etag"] = json!(etag);
            let before = fake.calls().len();
            let failure = acl_ensure(&order).expect_err("etag on a delete");
            assert_eq!(failure.code, "incus.input_invalid");
            assert_eq!(failure.detail, "absent takes no etag");
            assert_eq!(fake.calls().len(), before, "refused before any DELETE");
        }
        assert_eq!(
            ports(&fake.doc(target).expect("not deleted")),
            vec!["80".to_owned()]
        );
        order.as_object_mut().expect("an object").remove("etag");
        assert_eq!(code(acl_ensure(&order)).ok(), Some(1));
        let calls = fake.calls();
        let delete = calls
            .iter()
            .find(|call| call.method == "DELETE")
            .expect("one delete");
        assert_eq!(delete.if_match, None, "DELETE carries no If-Match");
        assert!(fake.doc(target).is_none(), "the revised ACL is deleted");
        let bad = json!({
            "socket": fake.socket(),
            "project": "p1",
            "name": "a1",
            "state": "present",
            "timeout_ms": 2000,
            "etag": "\"t2\"\r\nX: y"
        });
        let before = fake.calls().len();
        assert_eq!(code(acl_ensure(&bad)).err(), Some("incus.input_invalid"));
        assert_eq!(fake.calls().len(), before, "a bad etag sends no request");
    }
}
