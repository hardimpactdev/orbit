//! `incus.acl.read`: one network ACL in one project. It changes nothing.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;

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
/// missing ACL, or an answer for another name or without the fields read; `incus.operation_timeout` past the deadline.
pub fn acl_read(raw: &Value) -> Result<AclRead, Failure> {
    let input: Input = input(raw)?;
    let client = connect(
        input.socket.as_deref(),
        input.timeout_ms,
        &[&input.project, &input.name],
    )?;
    let url = format!("/1.0/network-acls/{}?project={}", input.name, input.project);
    let Some((acl, _)) = client.get(&url)? else {
        return Ok(AclRead::Absent);
    };
    let malformed = |what: &str| Failure::new(API_FAILED, format!("{url}: {what}"));
    if acl["name"] != input.name.as_str() {
        return Err(malformed("another ACL's name"));
    }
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
        description,
        config,
        ingress,
        egress,
        used_by,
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
            description,
            config,
            ingress,
            egress,
            used_by,
        } = read
        else {
            panic!("present")
        };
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
}
