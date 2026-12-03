//! Instance capability checks shared by admission and worker revalidation.

use std::time::Duration;

use laravel::db::AnyTransaction;
use orbit_nats::machine::NodeCapabilities;
use serde_json::{Map, Value, json};

use crate::engine::{ensure_node, node_report};
use crate::public_http::strict_body;

/// The capability report can arrive before the Node starts consuming orders.
pub(crate) async fn signed_power_available(node: i64, action: &str) -> laravel::Result<bool> {
    tokio::time::timeout(Duration::from_secs(2), async {
        let report = node_report(node).await?;
        if !serde_json::from_value::<NodeCapabilities>(report)
            .is_ok_and(|report| report.actions.iter().any(|name| name == action))
        {
            return Ok(false);
        }

        ensure_node(node).await?;
        Ok(true)
    })
    .await
    .map_err(std::io::Error::other)?
}

pub(crate) async fn registration_protection_available(node: i64) -> laravel::Result<bool> {
    node_supports(node, "file.ensure_metadata", &["file.ensure"]).await
}

pub(crate) async fn environment_import_available(node: i64) -> laravel::Result<bool> {
    node_supports(
        node,
        "file.read_sealed_guard",
        &["account.read", "file.read"],
    )
    .await
}

async fn node_supports(node: i64, feature: &str, actions: &[&str]) -> laravel::Result<bool> {
    let report = serde_json::from_value::<NodeCapabilities>(node_report(node).await?)
        .map_err(|_| laravel::abort_with(503, "engine.instance_plan_mismatch"))?;
    Ok(report.features.iter().any(|name| name == feature)
        && actions.iter().all(|action| {
            report.actions.iter().any(|name| name == action)
                && report.node_targets.iter().any(|name| name == action)
        }))
}

pub(crate) fn registration_protection_order(input: &Value) -> Option<Value> {
    let path = input["application"].as_str()?;
    let checkout = input["checkout"].as_str()?;
    let user = input["user"].as_str()?;
    if input["protect_environment"] != true
        || input["run_setup"] != false
        || !input.get("setup").is_some_and(Value::is_null)
        || !input["members"].as_array().is_some_and(Vec::is_empty)
        || !input.get("route_id").is_some_and(Value::is_null)
        || !input["route_create"].is_null()
        || input["facts"]["registered"] != true
        || !(path == checkout
            || path
                .strip_prefix(checkout)
                .is_some_and(|suffix| suffix.starts_with('/')))
        || !path.strip_prefix('/').is_some_and(|path| {
            path.split('/').all(|part| {
                !matches!(part, "" | "." | "..")
                    && part
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
            })
        })
    {
        return None;
    }
    Some(json!({
        "state": "metadata", "path": format!("{path}/.env"),
        "owner": {"user": user, "group": "orbit-env", "mode": "0640"}
    }))
}

/// Check the reserved checkout identity within the caller's write transaction.
pub(crate) async fn registration_reservation_matches(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    node: i64,
    input: &Value,
) -> laravel::Result<bool> {
    let invalid = || laravel::abort_with(503, "engine.instance_plan_mismatch");
    let matches = tx
        .query(
            "select count(*) from instances i join nodes n on i.node_id=n.id
             where i.id=? and i.status='reserved' and i.node_id=? and i.project_id=?
             and i.registration_request_id=? and i.registration_source_digest is ?
             and i.checkout_path=? and n.user=?",
        )
        .bind(instance)
        .bind(node)
        .bind(input["project_id"].as_i64().ok_or_else(invalid)?)
        .bind(input["registration_id"].as_str().ok_or_else(invalid)?)
        .bind(input["source_digest"].as_str())
        .bind(input["checkout"].as_str().ok_or_else(invalid)?)
        .bind(input["user"].as_str().ok_or_else(invalid)?)
        .scalar::<i64>()
        .await?;
    Ok(matches == Some(1))
}

/// The command-specific Activity input projection in the PHP Gateway.
pub(crate) fn activity_input(command: &str, body: &[u8]) -> Option<Value> {
    let fields = match command {
        "instance:register" => strict_body(
            body,
            &[
                "source_path",
                "project_id",
                "project_name",
                "project_slug",
                "default_branch",
                "instance_name",
                "root",
                "domain",
            ],
            false,
        )
        .map(|mut fields| {
            fields.remove("source_path");
            fields
        })
        .unwrap_or_default(),
        "env:import" | "instance:destroy" => {
            let key = if command == "env:import" {
                "replace"
            } else {
                "force"
            };
            strict_body(body, &[key], false)
                .ok()
                .filter(|fields| fields.get(key).is_none_or(Value::is_boolean))
                .unwrap_or_default()
        }
        "instance:setup" | "instance:deploy" => Map::new(),
        _ => return None,
    };
    Some(if fields.is_empty() {
        json!([])
    } else {
        crate::sanitizer::sanitize_properties(fields)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_activity_omits_paths_and_rejects_unexpected_or_non_boolean_input() {
        for (command, raw, expected) in [
            (
                "instance:register",
                r#"{"project_id":2,"source_path":"/private/from-body"}"#,
                json!({"project_id":2}),
            ),
            ("instance:register", r#"{"setup":false}"#, json!([])),
            ("env:import", r#"{"replace":"1"}"#, json!([])),
            (
                "env:import",
                r#"{"replace":false}"#,
                json!({"replace":false}),
            ),
            (
                "instance:destroy",
                r#"{"force":true,"token":"value"}"#,
                json!([]),
            ),
        ] {
            assert_eq!(activity_input(command, raw.as_bytes()), Some(expected));
        }
        assert_eq!(activity_input("firewall:allow", b"{}"), None);
    }
}
