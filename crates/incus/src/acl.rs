//! `incus.acl.ensure`: one network ACL in one project, with exactly the given rules, description and configuration, or absent.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::api::{Answer, API_FAILED};
use crate::read::string_map;
use crate::{connect, not_converged, plain, Failure, NodeSystem, State, NAME};

/// The fields of one ACL rule, as Incus keeps them: each a string, empty when unset.
pub(crate) const RULE_FIELDS: [&str; 10] = [
    "action",
    "state",
    "description",
    "source",
    "destination",
    "protocol",
    "source_port",
    "destination_port",
    "icmp_type",
    "icmp_code",
];

/// Acl request parameters for the Incus client.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    /// Custom daemon socket path.
    #[serde(default)]
    pub socket: Option<String>,
    /// Incus project name.
    pub project: String,
    /// Incus resource name.
    pub name: String,
    /// Desired presence or running state.
    pub state: State,
    /// Deadline budget in milliseconds.
    pub timeout_ms: u64,
    /// Expected revision of the current resource.
    #[serde(default)]
    pub etag: Option<String>,
    /// Description stored on the resource.
    #[serde(default)]
    pub description: String,
    /// Configuration keys and their values.
    #[serde(default)]
    pub config: BTreeMap<String, String>,
    /// Network ingress rules.
    #[serde(default)]
    pub ingress: Vec<Rule>,
    /// Network egress rules.
    #[serde(default)]
    pub egress: Vec<Rule>,
}

/// One ingress or egress rule for an Incus network ACL.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// Action applied to matching traffic.
    pub action: String,
    /// Desired presence or running state.
    pub state: String,
    /// Description stored on the resource.
    #[serde(default)]
    pub description: String,
    /// Source of the resource or traffic.
    #[serde(default)]
    pub source: String,
    /// Destination of matching traffic.
    #[serde(default)]
    pub destination: String,
    /// Transport protocol of matching traffic.
    #[serde(default)]
    pub protocol: String,
    /// Source ports of matching traffic.
    #[serde(default)]
    pub source_port: String,
    /// Destination ports of matching traffic.
    #[serde(default)]
    pub destination_port: String,
    /// ICMP message type.
    #[serde(default)]
    pub icmp_type: String,
    /// ICMP message code.
    #[serde(default)]
    pub icmp_code: String,
}

/// What `incus.acl.read` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum AclRead {
    /// Incus holds no such network ACL.
    Absent,
    /// The network ACL as Incus holds it.
    Present {
        /// Its description.
        description: String,
        /// Its configuration, as a map of strings.
        config: BTreeMap<String, String>,
        /// Its ingress rules.
        ingress: Vec<Rule>,
        /// Its egress rules.
        egress: Vec<Rule>,
        /// The URL of each resource that uses it.
        used_by: Vec<String>,
    },
}

/// Network ACL query parameters for the Incus client.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadInput {
    /// Custom daemon socket path.
    #[serde(default)]
    pub socket: Option<String>,
    /// Incus project name.
    pub project: String,
    /// Incus resource name.
    pub name: String,
    /// Deadline budget in milliseconds.
    pub timeout_ms: u64,
}

/// Read one network ACL. It never writes.
///
/// # Errors
///
/// `incus.input_invalid`, `incus.operation_timeout` or `incus.api_failed`.
pub fn acl_read(input: &ReadInput) -> Result<AclRead, Failure> {
    let client = connect(
        input.socket.as_deref(),
        input.timeout_ms,
        &[&input.project, &input.name],
    )?;
    let path = format!("/1.0/network-acls/{}?project={}", input.name, input.project);
    let Some((acl, _)) = client.get(&path)? else {
        return Ok(AclRead::Absent);
    };
    let malformed = |what: &str| Failure::new(API_FAILED, format!("{path}: {what}"));
    if acl.get("name").and_then(Value::as_str) != Some(input.name.as_str()) {
        return Err(malformed("the ACL answer names another ACL"));
    }
    let description = match acl.get("description") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(_) => return Err(malformed("description is not a string")),
    };
    let config = match acl.get("config") {
        None | Some(Value::Null) => BTreeMap::new(),
        Some(value) => {
            string_map(value).ok_or_else(|| malformed("config is not a map of strings"))?
        }
    };
    let parse_rules = |field: &str| -> Result<Vec<Rule>, Failure> {
        match acl.get(field) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(value) => serde_json::from_value(value.clone())
                .map_err(|_| malformed("rules are not a list of ACL rules")),
        }
    };
    let ingress = parse_rules("ingress")?;
    let egress = parse_rules("egress")?;
    let used_by = match acl.get("used_by") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(users)) => users
            .iter()
            .map(|u| u.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| malformed("used_by is not a list of strings"))?,
        Some(_) => return Err(malformed("used_by is not a list of strings")),
    };
    Ok(AclRead::Present {
        description,
        config,
        ingress,
        egress,
        used_by,
    })
}

/// Ensures one network ACL.
///
/// Present: creates the ACL, or replaces its description, configuration and rules when any differs. The `PUT` uses the
/// order's `etag` when the Gateway sends the one its read planned from, and the `ETag` of this call's own read otherwise.
/// A live `ETag` that is not the order's fails `incus.acl_changed` and writes nothing. Absent deletes an unused ACL.
/// `etag` applies to the `PUT` only. A delete is not conditional on Incus 7.0.2, so an order that sets `etag` and
/// deletes fails `incus.input_invalid` before any request. Answers the number of changes, 0 on a repeat.
///
/// # Errors
///
/// `incus.input_invalid`, `incus.acl_in_use`, `incus.acl_changed`, `incus.operation_timeout`, `incus.api_failed` or
/// `incus.not_converged`.
pub fn acl_ensure(input: &Input) -> Result<u32, Failure> {
    for rule in input.ingress.iter().chain(&input.egress) {
        if !["allow", "allow-stateless", "drop", "reject"].contains(&rule.action.as_str())
            || !["enabled", "disabled", "logged"].contains(&rule.state.as_str())
        {
            return Err(Failure::new(
                "incus.input_invalid",
                "a rule's action or state is not one Incus knows",
            ));
        }
    }
    // Incus stores a rule's fields and the configuration trimmed, with an empty value as unset; a form it would store
    // otherwise never reads back equal, so it refuses before any request.
    let list = |value: &str| value.is_empty() || value.split(',').all(plain);
    let rules_plain = input.ingress.iter().chain(&input.egress).all(|rule| {
        (rule.description.is_empty() || plain(&rule.description))
            && [
                &rule.source,
                &rule.destination,
                &rule.source_port,
                &rule.destination_port,
            ]
            .into_iter()
            .all(|value| list(value))
            && [&rule.protocol, &rule.icmp_type, &rule.icmp_code]
                .into_iter()
                .all(|value| value.is_empty() || plain(value))
    });
    if !rules_plain
        || (!input.description.is_empty() && !plain(&input.description))
        || input
            .config
            .iter()
            .any(|(key, value)| !NAME.is_match(key) || !plain(value))
    {
        return Err(Failure::new(
            "incus.input_invalid",
            "a value is padded, empty in a list, or an empty config value",
        ));
    }
    if input.state == State::Absent
        && (!input.config.is_empty()
            || !input.ingress.is_empty()
            || !input.egress.is_empty()
            || !input.description.is_empty())
    {
        return Err(Failure::new(
            "incus.input_invalid",
            "absent takes no description, config or rules",
        ));
    }
    // Incus 7.0.2's DELETE never checks If-Match, so an etag here would promise a condition the backend cannot keep.
    if input.state == State::Absent && input.etag.is_some() {
        return Err(Failure::new("incus.input_invalid", "absent takes no etag"));
    }
    if input.etag.as_ref().is_some_and(|etag| !etag_token(etag)) {
        return Err(Failure::new(
            "incus.input_invalid",
            "etag is empty or not a header token",
        ));
    }
    let client = connect(
        input.socket.as_deref(),
        input.timeout_ms,
        &[&input.project, &input.name],
    )?;
    let path = format!("/1.0/network-acls/{}?project={}", input.name, input.project);
    let found = client.get(&path)?;
    match input.state {
        State::Absent => {
            let Some((acl, _)) = found else { return Ok(0) };
            if acl["used_by"]
                .as_array()
                .is_some_and(|used| !used.is_empty())
            {
                return Err(Failure::new(
                    "incus.acl_in_use",
                    format!("{} is used by {}", input.name, acl["used_by"]),
                ));
            }
            write(&client, "DELETE", &path, None, None)?;
            match client.get(&path)? {
                None => Ok(1),
                Some(_) => Err(not_converged(&input.name)),
            }
        }
        State::Present => {
            let desired = desired(input);
            let change = match &found {
                Some((acl, etag)) => {
                    if !same_version(input.etag.as_deref(), etag.as_deref()) {
                        return Err(changed(&path));
                    }
                    if same(acl, &desired) {
                        return Ok(0);
                    }
                    let held = input.etag.as_deref().or(etag.as_deref());
                    write(&client, "PUT", &path, Some(&desired), held)
                }
                None if input.etag.is_some() => return Err(changed(&path)),
                None => {
                    let mut create = desired.clone();
                    create["name"] = json!(input.name);
                    client.change(
                        "POST",
                        &format!("/1.0/network-acls?project={}", input.project),
                        Some(&create),
                        None,
                    )
                }
            };
            change?;
            match client.get(&path)? {
                Some((acl, _)) if same(&acl, &desired) => Ok(1),
                _ => Err(not_converged(&input.name)),
            }
        }
    }
}

/// Whether `found` is still the version the order named. No order `etag` keeps this call's own read.
fn same_version(expected: Option<&str>, found: Option<&str>) -> bool {
    expected.is_none_or(|wanted| found == Some(wanted))
}

/// The ACL changed since the read the order planned from. The caller writes nothing.
fn changed(path: &str) -> Failure {
    Failure::new(
        "incus.acl_changed",
        format!("{path} is not the version the order read"),
    )
}

/// One write under `If-Match` when `etag` is set. A 412 is `incus.acl_changed` and leaves the ACL as it is.
fn write(
    client: &NodeSystem,
    method: &str,
    path: &str,
    body: Option<&Value>,
    etag: Option<&str>,
) -> Result<(), Failure> {
    match client.send(method, path, body, etag)? {
        (Answer::Sync(_), _) => Ok(()),
        (Answer::Async(operation), _) => client.wait(&operation),
        (Answer::Error(412, error), _) => Err(Failure::new(
            "incus.acl_changed",
            format!("{method} {path}: {error}"),
        )),
        (Answer::Error(code, error), _) => Err(Failure::new(
            API_FAILED,
            format!("{method} {path}: {code} {error}"),
        )),
    }
}

/// An `ETag` safe to send back as one header value: printable ASCII, no control character, bounded.
pub(crate) fn etag_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value.bytes().all(|byte| (0x20..0x7f).contains(&byte))
}

fn desired(input: &Input) -> Value {
    json!({
        "description": input.description,
        "config": input.config,
        "ingress": input.ingress,
        "egress": input.egress,
    })
}

/// Whether the ACL Incus holds has the desired description, configuration and rules, each rule field by field.
fn same(acl: &Value, desired: &Value) -> bool {
    let rules = |value: &Value| -> Vec<Map<String, Value>> {
        value
            .as_array()
            .map(|rules| {
                rules
                    .iter()
                    .map(|rule| {
                        RULE_FIELDS
                            .iter()
                            .map(|field| {
                                (
                                    (*field).to_owned(),
                                    rule.get(*field).cloned().unwrap_or_else(|| json!("")),
                                )
                            })
                            .collect()
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let config = |value: &Value| value.as_object().cloned().unwrap_or_default();
    acl["description"].as_str().unwrap_or("") == desired["description"].as_str().unwrap_or("")
        && config(&acl["config"]) == config(&desired["config"])
        && rules(&acl["ingress"]) == rules(&desired["ingress"])
        && rules(&acl["egress"]) == rules(&desired["egress"])
}
