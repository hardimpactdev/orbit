//! ToolConvergeIntent::assertIdle under the SQLite writer reservation.
use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};

use crate::activity_http::{Answer, error};

#[derive(laravel::db::FromRow)]
struct Writer {
    kind: String,
    input: String,
    lock_key: Option<String>,
}

fn manager(value: Option<&str>) -> &'static str {
    match value {
        Some("apt") => "apt",
        Some("brew" | "brew-cask") => "brew",
        Some("composer") => "composer",
        Some("vp") => "vp",
        Some("release") => "release",
        Some("conn-server") => "conn-server",
        _ => "*",
    }
}

fn entries(value: &Value) -> Option<Vec<&Value>> {
    match value {
        Value::Array(values) => Some(values.iter().collect()),
        Value::Object(map) => Some(map.values().collect()),
        _ => None,
    }
}

pub(super) fn scopes(
    kind: &str,
    input: &Value,
    lock: Option<&str>,
    node: i64,
) -> Vec<&'static str> {
    let intent = match kind {
        "fleet.conn_server_rollout" => {
            let nodes = entries(&input["intent"]["nodes"]);
            return if nodes
                .is_none_or(|nodes| nodes.iter().any(|n| n["node_id"].as_i64() == Some(node)))
            {
                vec!["conn-server"]
            } else {
                vec![]
            };
        }
        "node.converge" => &input["_converge"]["intent"],
        "tool.converge" => &input["intent"],
        _ => {
            let name = match input.get("manager") {
                None | Some(Value::Null) => {
                    lock.and_then(|key| key.rsplit_once(':').map(|(_, suffix)| suffix))
                }
                Some(value) => value.as_str(),
            };
            return vec![manager(name)];
        }
    };
    let Some(tools) = entries(&intent["tools"]) else {
        return vec!["*"];
    };
    let mut scopes: Vec<_> = tools
        .iter()
        .map(|tool| manager(tool["manager"].as_str()))
        .collect();
    if entries(&intent["repositories"]).is_some_and(|repos| !repos.is_empty()) {
        scopes.push("apt");
    }
    scopes
}

pub(super) async fn conflict(
    tx: &mut AnyTransaction<'_>,
    node: i64,
    requested: &[&str],
) -> laravel::Result<Option<Answer>> {
    if requested.is_empty() {
        return Ok(None);
    }
    let writers = tx.query(
        "select kind,input,lock_key from operations
         where (status in ('queued','running','waiting') or lock_key is not null)
         and (kind = 'fleet.conn_server_rollout' or (node_id = ?
            and (kind like 'tool.%' or (kind = 'node.converge' and
            (json_extract(input,'$._converge.tool_scope') = 1 or json_array_length(input,'$._converge.intent.tools') > 0)))))",
    ).bind(node).select_as::<Writer>().await?;
    for writer in writers {
        let input = serde_json::from_str(&writer.input)?;
        let held = scopes(&writer.kind, &input, writer.lock_key.as_deref(), node);
        if held
            .iter()
            .any(|scope| *scope == "*" || requested.contains(scope))
        {
            return Ok(Some(error(
                StatusCode::CONFLICT,
                "operation.target_busy",
                "Another Tool Operation owns a selected manager on this Node.",
                json!({}),
            )));
        }
    }
    Ok(None)
}
