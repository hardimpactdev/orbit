//! The firewall-rule resource: `firewall-rule:create`, `firewall-rule:destroy` and `firewall-rule:list`.
//!
//! - `POST /nodes/{node}/firewall-rules` with `{action, port, protocol, source, label}` starts `firewall.allow` or
//!   `firewall.deny`.
//! - `DELETE /nodes/{node}/firewall-rules/{firewall_rule}` starts `firewall.remove` for the rule with that id.
//! - `GET /firewall-rules` lists the rules with their stored drift, by node; `managed` and `live` need `node`.
//!
//! The Gateway normalises the input, owns the protected ports, the one-change-per-node lock, `not_found` and the label
//! (stored only here); the agent applies whole rules (`crate::operations::firewall`). Ported from Orbit's
//! `StoreFirewallRuleRequest`, `StoreFirewallRuleAction`, `RemoveFirewallRuleAction` and `ListFirewallRulesRequest`,
//! and the old Rust Gateway's `firewall.rs`, `firewall_deny.rs` and `firewall_remove.rs`.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, rejection::QueryRejection},
    http::StatusCode,
    response::Response,
};
use chrono::Utc;
use laravel::{container::Inject, routing::Router};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{ApiError, ApiResult, accepted, data, nodes::find_node};
use crate::{
    AppState,
    db::{
        self,
        firewall::{self as fdb, NewRule, status},
    },
    firewall::{self, LABEL_MAX},
    operations::{
        self,
        firewall::{self as jobs, Read, create_kind},
        is_online,
    },
};

pub fn routes(route: &mut Router) {
    route.get("/firewall-rules", list);
    route.post("/nodes/{node}/firewall-rules", create);
    route.delete("/nodes/{node}/firewall-rules/{firewall_rule}", destroy);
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
        Ok(_) => return Err(ApiError::validation("body: must be a JSON object")),
        Err(e) => return Err(ApiError::validation(format!("body: {e}"))),
    };
    let mut errors = Vec::new();
    if let Some(key) = map.keys().find(|k| !FIELDS.contains(&k.as_str())) {
        errors.push(format!(
            "{key}: unknown field; fields are {}",
            FIELDS.join(", ")
        ));
    }
    let text = |key: &str, errors: &mut Vec<String>| match map.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.trim().to_owned()),
        Some(_) => {
            errors.push(format!("The {key} field must be a string."));
            None
        }
    };
    let action = match text("action", &mut errors).as_deref() {
        Some("allow") => Some("allow"),
        Some("deny") => Some("deny"),
        None if !map.contains_key("action") => {
            errors.push("The action field is required.".into());
            None
        }
        _ => {
            errors.push("The selected action is invalid; it is allow or deny.".into());
            None
        }
    };
    let port = match text("port", &mut errors) {
        None => {
            if !matches!(map.get("port"), Some(v) if !v.is_null() && !v.is_string()) {
                errors.push("The port field is required.".into());
            }
            None
        }
        Some(p) if p.chars().count() > 11 => {
            errors.push("The port field must not be greater than 11 characters.".into());
            None
        }
        Some(p) => firewall::normalize_port(&p).or_else(|| {
            errors.push("The port must be from 1 to 65535 or an ordered bounded range.".into());
            None
        }),
    };
    let protocol_text = text("protocol", &mut errors);
    let protocol = firewall::normalize_protocol(protocol_text.as_deref()).or_else(|| {
        errors.push("The selected protocol is invalid; it is tcp, udp or any.".into());
        None
    });
    let source = match text("source", &mut errors) {
        Some(s) if s.chars().count() > 255 => {
            errors.push("The source field must not be greater than 255 characters.".into());
            None
        }
        s => firewall::normalize_source(s.as_deref().unwrap_or("any")).or_else(|| {
            errors.push("The source must be any or a valid IPv4 or IPv6 CIDR.".into());
            None
        }),
    };
    let label = match map.get("label") {
        None | Some(Value::Null) => None,
        Some(Value::String(l)) if l.chars().count() > LABEL_MAX => {
            errors.push(format!(
                "The label field must not be greater than {LABEL_MAX} characters."
            ));
            None
        }
        Some(Value::String(l)) => Some(l.trim().to_owned()).filter(|l| !l.is_empty()),
        Some(_) => {
            errors.push("The label field must be a string.".into());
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
        _ => Err(ApiError::validation(errors.join(" "))),
    }
}

fn linux(n: &db::Node) -> ApiResult<()> {
    if n.platform == "linux" {
        Ok(())
    } else {
        Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "firewall_rule.platform_unsupported",
            format!(
                "firewall rules need a Linux node; node {} runs {}",
                n.name, n.platform
            ),
        ))
    }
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

/// What a create admitted: a rule to apply, or an allow Orbit's own access already gives.
enum Admitted {
    Apply(db::Operation),
    Repeat(db::Operation),
}

async fn create(
    state: Inject<AppState>,
    Path(node): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    Ok(accepted(create_op(&state, &node, &body).await?))
}

/// firewall-rule:create on `node` with a JSON body, as the API takes it.
pub(crate) async fn create_op(
    state: &AppState,
    node: &str,
    body: &[u8],
) -> ApiResult<db::Operation> {
    let node = node.to_owned();
    let n = find_node(&node).await?;
    let rule = input(body)?;
    linux(&n)?;
    let kind = create_kind(rule.action);
    let admitted = super::transaction(async || {
        not_busy(&node).await?;
        let protected = fdb::protected(&n).await?;
        if rule.action == "deny"
            && let Some(p) = firewall::guard(&protected, &rule.port)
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
        if rule.action == "allow" && firewall::repeats(&protected, &rule.port) {
            // Orbit's own access already admits it: no rule and no order.
            let input = json!({"action": rule.action, "port": rule.port, "protocol": rule.protocol,
                               "source": rule.source, "label": rule.label});
            let mut op = operations::record(&node, kind, input).await?;
            op.status = db::Status::Succeeded;
            op.result = Some(json!({"rule_id": null, "outcome": "rule_exists", "protected": true}));
            op.finished_at = Some(Utc::now());
            db::finish_operation(&op).await?;
            return Ok(Admitted::Repeat(op));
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
                reuse = Some(other.id);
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
        let now = Utc::now();
        let id = match reuse {
            Some(id) => {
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
        Ok(Admitted::Apply(
            operations::record(&node, kind, input).await?,
        ))
    })
    .await?;
    let op = match admitted {
        Admitted::Repeat(op) => op,
        Admitted::Apply(op) => {
            let id = op.input["rule_id"].as_i64().unwrap_or_default();
            let (node, kind) = (node.clone(), kind.to_owned());
            operations::run(state, op.clone(), move |s| jobs::job(s, kind, node, id));
            op
        }
    };
    Ok(op)
}

async fn destroy(
    state: Inject<AppState>,
    Path((node, rule)): Path<(String, String)>,
) -> ApiResult<Response> {
    Ok(accepted(destroy_op(&state, &node, &rule).await?))
}

/// firewall-rule:destroy for the rule with this id on `node`.
pub(crate) async fn destroy_op(
    state: &AppState,
    node: &str,
    rule: &str,
) -> ApiResult<db::Operation> {
    let node = node.to_owned();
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
        fdb::set_status(r.id, status::REMOVING, None, Utc::now()).await?;
        let input = json!({"rule_id": r.id, "action": r.action, "port": r.port, "protocol": r.protocol,
                           "source": r.source, "label": r.label});
        Ok(operations::record(&node, jobs::REMOVE, input).await?)
    })
    .await?;
    let node2 = node.clone();
    operations::run(state, op.clone(), move |s| {
        jobs::job(s, jobs::REMOVE.into(), node2, id)
    });
    Ok(op)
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
        Some(_) => Err(ApiError::validation(format!(
            "{name} must be true or false"
        ))),
    }
}

/// The node's agent: `online`, `offline` since its last heartbeat, or `not_seen`.
fn agent(n: &db::Node) -> Value {
    match n.last_seen {
        None => json!({"state": "not_seen", "since": null}),
        Some(seen) if is_online(Some(seen), Utc::now()) => {
            json!({"state": "online", "since": null})
        }
        Some(seen) => json!({"state": "offline", "since": seen}),
    }
}

async fn list(
    state: Inject<AppState>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> ApiResult<Json<Value>> {
    let Query(q) = query?;
    let managed = flag("managed", q.managed.as_deref())?;
    let live = flag("live", q.live.as_deref())?;
    for (name, set) in [("managed", managed), ("live", live)] {
        if set && q.node.is_none() {
            return Err(ApiError::validation(format!(
                "{name} needs node: name one node to list with {name}"
            )));
        }
    }
    let nodes = match &q.node {
        Some(name) => vec![find_node(name).await?],
        None => all_nodes().await?,
    };
    let mut out = Vec::with_capacity(nodes.len());
    for n in nodes {
        let mut entry = json!({"node": n.name});
        if live {
            entry["agent"] = agent(&n);
            entry["live"] = read_live(&state, &n).await?;
        }
        let rules = firewall::ordered(fdb::list(Some(&n.name)).await?);
        entry["rules"] = json!(rules);
        if managed {
            entry["managed"] = json!(fdb::protected(&n).await?);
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
            let rules = fdb::list(Some(&n.name)).await?;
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
