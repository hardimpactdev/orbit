//! The firewall-rule resource: `firewall-rule:create`, `firewall-rule:destroy` and `firewall-rule:list`.
//!
//! - `POST /nodes/{node}/firewall-rules` with `{action, port, protocol, source, label}` starts `firewall.allow` or
//!   `firewall.deny`.
//! - `DELETE /nodes/{node}/firewall-rules/{firewall_rule}` starts `firewall.remove` for the rule with that id.
//! - `GET /firewall-rules` lists the rules with their stored drift, by node; `managed` and `live` need `node`.
//!
//! An allow for a node where an active `ufw` decides starts nothing: the Hub keeps it, waiting, until somebody creates it again on a
//! node that takes it.
//!
//! The Hub normalises the input, owns the protected ports, the one-change-per-node lock, `not_found` and the label
//! (stored only here); the agent applies the node's whole snapshot (`crate::operations::firewall`). Ported from Orbit's
//! `StoreFirewallRuleRequest`, `StoreFirewallRuleAction`, `RemoveFirewallRuleAction` and `ListFirewallRulesRequest`,
//! and the old Rust Hub's `firewall.rs`, `firewall_deny.rs` and `firewall_remove.rs`.

use axum::{
    Extension, Json,
    body::Bytes,
    extract::{Path, Query, rejection::QueryRejection},
    http::StatusCode,
    response::Response,
};
use chrono::Utc;
use laravel::container::Inject;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{ApiError, ApiResult, accepted, data, nodes::find_node};
use crate::{
    AppState,
    access::{Caller, Scope},
    db::{
        self,
        firewall::{self as fdb, NewRule, Rule, status},
    },
    firewall::{self, LABEL_MAX},
    operations::{
        self,
        firewall::{self as jobs, Read, create_kind},
    },
};

pub fn routes(route: &mut super::Api<'_>) {
    route.get("firewall-rule:list", "/firewall-rules", list);
    route.post(
        "firewall-rule:create",
        "/nodes/{node}/firewall-rules",
        create,
    );
    route.delete(
        "firewall-rule:destroy",
        "/nodes/{node}/firewall-rules/{firewall_rule}",
        destroy,
    );
}

/// A create, checked and in canonical form.
#[derive(Debug, PartialEq)]
struct Input {
    action: &'static str,
    port: String,
    protocol: &'static str,
    source: String,
    label: Option<String>,
}

const FIELDS: &[&str] = &["action", "port", "protocol", "source", "label"];

/// `StoreFirewallRuleRequest`: every field's own message, then the normalizers', as one 422.
fn input(body: &[u8]) -> ApiResult<Input> {
    let map: Map<String, Value> = match serde_json::from_slice(body) {
        Ok(Value::Object(map)) => map,
        Ok(_) => return Err(ApiError::validation("body", "must be a JSON object")),
        Err(e) => return Err(ApiError::validation("body", e.to_string())),
    };
    let mut errors: Vec<(String, String)> = Vec::new();
    if let Some(key) = map.keys().find(|k| !FIELDS.contains(&k.as_str())) {
        errors.push((
            key.clone(),
            format!("unknown field; fields are {}", FIELDS.join(", ")),
        ));
    }
    let text = |key: &str, errors: &mut Vec<(String, String)>| match map.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.trim().to_owned()),
        Some(_) => {
            errors.push((key.to_owned(), format!("The {key} field must be a string.")));
            None
        }
    };
    let action = match text("action", &mut errors).as_deref() {
        Some("allow") => Some("allow"),
        Some("deny") => Some("deny"),
        None if !map.contains_key("action") => {
            errors.push(("action".into(), "The action field is required.".into()));
            None
        }
        _ => {
            errors.push((
                "action".into(),
                "The selected action is invalid; it is allow or deny.".into(),
            ));
            None
        }
    };
    let port = match text("port", &mut errors) {
        None => {
            if !matches!(map.get("port"), Some(v) if !v.is_null() && !v.is_string()) {
                errors.push(("port".into(), "The port field is required.".into()));
            }
            None
        }
        Some(p) if p.chars().count() > 11 => {
            errors.push((
                "port".into(),
                "The port field must not be greater than 11 characters.".into(),
            ));
            None
        }
        Some(p) => firewall::normalize_port(&p).or_else(|| {
            errors.push((
                "port".into(),
                "The port must be from 1 to 65535 or an ordered bounded range.".into(),
            ));
            None
        }),
    };
    let protocol_text = text("protocol", &mut errors);
    let protocol = firewall::normalize_protocol(protocol_text.as_deref()).or_else(|| {
        errors.push((
            "protocol".into(),
            "The selected protocol is invalid; it is tcp, udp or any.".into(),
        ));
        None
    });
    let source = match text("source", &mut errors) {
        Some(s) if s.chars().count() > 255 => {
            errors.push((
                "source".into(),
                "The source field must not be greater than 255 characters.".into(),
            ));
            None
        }
        s => firewall::normalize_source(s.as_deref().unwrap_or("any")).or_else(|| {
            errors.push((
                "source".into(),
                "The source must be any or a valid IPv4 or IPv6 CIDR.".into(),
            ));
            None
        }),
    };
    let label = match map.get("label") {
        None | Some(Value::Null) => None,
        Some(Value::String(l)) if l.chars().count() > LABEL_MAX => {
            errors.push((
                "label".into(),
                format!("The label field must not be greater than {LABEL_MAX} characters."),
            ));
            None
        }
        Some(Value::String(l)) => Some(l.trim().to_owned()).filter(|l| !l.is_empty()),
        Some(_) => {
            errors.push(("label".into(), "The label field must be a string.".into()));
            None
        }
    };
    match (action, port, protocol, source) {
        (Some(action), Some(port), Some(protocol), Some(source)) if errors.is_empty() => {
            Ok(Input {
                action,
                port,
                protocol,
                source,
                label,
            })
        }
        _ => Err(ApiError::validation_errors(errors)),
    }
}

fn linux(n: &db::Node) -> ApiResult<()> {
    super::require_linux(n, "firewall_rule.platform_unsupported", "firewall rules")
}

/// Only an agent that takes the node's whole snapshot carries out a rule change.
fn takes_changes(state: &AppState, n: &db::Node) -> ApiResult<()> {
    if firewall::snapshot::refuses(state, n) {
        return Err(ApiError::conflict(
            "firewall_rule.snapshot_unsupported",
            format!(
                "the agent of node {} takes no firewall snapshots; update it, then change the rule",
                n.name
            ),
        ));
    }
    Ok(())
}

/// 409 `operation.target_busy` while another firewall change runs on the node.
async fn not_busy(node: &str) -> ApiResult<()> {
    if fdb::change_running(node).await? {
        return Err(ApiError::conflict(
            "operation.target_busy",
            format!("another firewall Operation holds node {node}; retry after it ends"),
        ));
    }
    Ok(())
}

async fn create(
    state: Inject<AppState>,
    Path(node): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let n = find_node(&node).await?;
    let rule = input(&body)?;
    linux(&n)?;
    let kind = create_kind(rule.action);
    let op = super::transaction(async || {
        not_busy(&node).await?;
        if rule.action == "deny"
            && let Some(p) = firewall::guard(&fdb::protected(&state, &n).await?, &rule.port)
        {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "firewall_rule.protected_port",
                format!(
                    "a deny on port {} would block Orbit's port {} ({}) on node {node}",
                    rule.port, p.port, p.name
                ),
            ));
        }
        let mut reuse = None;
        for other in fdb::on_port(&node, &rule.port, &rule.source).await? {
            if other.protocol == rule.protocol {
                if other.action != rule.action {
                    return Err(ApiError::conflict(
                        "firewall_rule.conflict",
                        format!(
                            "node {node} already has a {} rule for {}/{} from {} (rule {})",
                            other.action, rule.port, rule.protocol, rule.source, other.id
                        ),
                    ));
                }
                reuse = Some(other);
            } else if other.protocol == "any" || rule.protocol == "any" {
                return Err(ApiError::conflict(
                    "firewall_rule.overlap",
                    format!(
                        "a rule for {}/{} from {} would sit beside rule {} for {}/{}",
                        rule.port, rule.protocol, rule.source, other.id, rule.port, other.protocol
                    ),
                ));
            }
        }
        takes_changes(&state, &n)?;
        // A rule that the node holds, or that nobody asked it about yet, is its own to answer for.
        let waits = rule.action == "allow"
            && jobs::ufw_decides(&state, &node)
            && reuse.as_ref().is_none_or(|rule| rule.held == Some(false));
        let now = Utc::now();
        let id = match reuse {
            Some(Rule { id, .. }) => {
                fdb::reprovision(id, rule.label.as_deref(), now).await?;
                id
            }
            None => {
                fdb::insert(
                    &NewRule {
                        node: &node,
                        action: rule.action,
                        port: &rule.port,
                        protocol: rule.protocol,
                        source: &rule.source,
                        label: rule.label.as_deref(),
                    },
                    now,
                )
                .await?
            }
        };
        let input = json!({"rule_id": id, "action": rule.action, "port": rule.port, "protocol": rule.protocol,
                           "source": rule.source, "label": rule.label});
        let recorded = if waits {
            jobs::wait(&node, id, input).await
        } else {
            operations::record(&node, kind, input).await
        };
        recorded.map_err(ApiError::from)
    })
    .await?;
    Ok(carried_out(&state, op))
}

async fn destroy(
    state: Inject<AppState>,
    Path((node, rule)): Path<(String, String)>,
) -> ApiResult<Response> {
    let n = find_node(&node).await?;
    let missing = || {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "firewall_rule.not_found",
            format!("node {node} has no firewall rule {rule}"),
        )
    };
    let id: i64 = rule.parse().ok().filter(|id| *id > 0).ok_or_else(missing)?;
    linux(&n)?;
    let op = super::transaction(async || {
        let r = fdb::get(&node, id).await?.ok_or_else(missing)?;
        not_busy(&node).await?;
        let input = json!({"rule_id": r.id, "action": r.action, "port": r.port, "protocol": r.protocol,
                           "source": r.source, "label": r.label});
        if r.waiting {
            return Ok(jobs::forget(&node, r.id, input).await?);
        }
        takes_changes(&state, &n)?;
        fdb::set_status(r.id, status::REMOVING, None, Utc::now()).await?;
        Ok(operations::record(&node, jobs::REMOVE, input).await?)
    })
    .await?;
    Ok(carried_out(&state, op))
}

/// Starts the job of the recorded `op`, unless it is over already, and answers with it.
fn carried_out(state: &AppState, op: db::Operation) -> Response {
    if op.status.is_open() {
        let change = op.clone();
        operations::run(state, op.clone(), move |s| jobs::job(s, change));
    }
    accepted(op)
}

#[derive(Deserialize)]
struct ListQuery {
    node: Option<String>,
    managed: Option<String>,
    live: Option<String>,
}

fn flag(name: &str, value: Option<&str>) -> ApiResult<bool> {
    match value {
        None | Some("false" | "0") => Ok(false),
        Some("true" | "1") => Ok(true),
        Some(_) => Err(ApiError::validation(
            name,
            format!("{name} must be true or false"),
        )),
    }
}

/// The node's agent presence as shown by node reads.
fn agent(state: &AppState, n: &db::Node) -> Value {
    state.presence.of(n).agent_json()
}

async fn list(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> ApiResult<Json<Value>> {
    let Query(q) = query?;
    let managed = flag("managed", q.managed.as_deref())?;
    let live = flag("live", q.live.as_deref())?;
    for (name, set) in [("managed", managed), ("live", live)] {
        if set && q.node.is_none() {
            return Err(ApiError::validation(
                name,
                format!("{name} needs node: name one node to list with {name}"),
            ));
        }
    }
    let nodes = match &q.node {
        Some(name) => {
            if live {
                super::require_access(&state, &caller, &Scope::Nodes(&[name])).await?;
            }
            vec![find_node(name).await?]
        }
        None => all_nodes().await?,
    };
    let mut out = Vec::with_capacity(nodes.len());
    for n in nodes {
        let mut entry = json!({"node": n.name});
        if live {
            entry["agent"] = agent(&state, &n);
            entry["live"] = read_live(&state, &n).await?;
        }
        let rules = firewall::ordered(fdb::list(Some(&n.name)).await?);
        entry["rules"] = json!(rules);
        if managed {
            entry["managed"] = json!(fdb::protected(&state, &n).await?);
        }
        out.push(entry);
    }
    Ok(data(out))
}

/// Every node, by name.
async fn all_nodes() -> ApiResult<Vec<db::Node>> {
    let mut nodes = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let batch = db::list_nodes(after.as_deref(), super::PAGE_MAX).await?;
        let Some(last) = batch.last() else { break };
        after = Some(last.name.clone());
        nodes.extend(batch);
    }
    Ok(nodes)
}

/// `live`: the node's table read now with `firewall.list`, each rule's drift recorded from it, and the lines no rule
/// explains. A node that cannot be read keeps its stored drift, marked possibly outdated.
async fn read_live(state: &AppState, n: &db::Node) -> ApiResult<Value> {
    if n.platform != "linux" {
        return Ok(
            json!({"status": "unverifiable", "possibly_outdated": false, "error_code": "firewall_rule.platform_unsupported", "unmatched": []}),
        );
    }
    let (_, read) = jobs::read_and_record(state, &n.name)
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))?;
    Ok(match read {
        Read::Listed(listed) => {
            let mut rules = fdb::list(Some(&n.name)).await?;
            rules.retain(|rule| !rule.waiting);
            json!({"status": if listed.present { "present" } else { "absent" }, "possibly_outdated": false,
                   "error_code": null, "unmatched": firewall::unmatched(&rules, &listed)})
        }
        Read::Unverifiable(code) => {
            json!({"status": "unverifiable", "possibly_outdated": true, "error_code": code, "unmatched": []})
        }
    })
}

#[cfg(test)]
#[path = "firewall_rules_tests.rs"]
mod tests;
