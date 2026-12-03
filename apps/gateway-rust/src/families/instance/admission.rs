//! Instance capability checks shared by admission and worker revalidation.

use std::time::Duration;

use orbit_nats::machine::NodeCapabilities;
use serde_json::{Value, json};

use crate::engine::{ensure_node, node_report};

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
