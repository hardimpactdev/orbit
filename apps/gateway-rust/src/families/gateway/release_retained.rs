use std::{path::Path, time::Duration};

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    release::{KIND, PLAN},
    release_layout::is_sha,
};
use crate::{
    activity_http::{Answer, error},
    engine,
};

const JOURNAL: &str = "/var/lib/orbit/gateway-release-switch/";
const INVENTORY: &str = "/home/orbit/.orbit/gateway-containers.json";

pub(super) async fn qualify(
    checkout: &Path,
    commit: &str,
    previous: &str,
    node: i64,
) -> Result<Value, Answer> {
    let unavailable = || {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "gateway.release_prepare_failed",
            "The retained refusal worker or its bound release generation is unavailable.",
            json!({}),
        )
    };
    let path = checkout
        .ancestors()
        .nth(3)
        .ok_or_else(unavailable)?
        .join(".orbit/gateway-containers.json");
    let bytes = tokio::fs::read(path)
        .await
        .ok()
        .filter(|bytes| bytes.len() <= 4096)
        .ok_or_else(unavailable)?;
    let document: Value = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
    let live = document["live"]
        .as_str()
        .filter(|sha| is_sha(sha) && &sha[..12] == previous)
        .ok_or_else(unavailable)?;
    if document["old"] != commit
        || !document["pending"].is_null()
        || !document["earlier"].is_null()
        || !std::env::var("ORBIT_RUST_RECEIPT_PLANS")
            .is_ok_and(|plans| plans.split(',').any(|kind| kind == KIND))
        || !engine::supports_local_plan(PLAN).await
    {
        return Err(unavailable());
    }
    let report = tokio::time::timeout(Duration::from_secs(2), engine::node_report(node))
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(unavailable)?;
    let supports = |field: &str, values: &[&str]| {
        report[field].as_array().is_some_and(|supported| {
            values
                .iter()
                .all(|value| supported.iter().any(|entry| entry == *value))
        })
    };
    let actions = [
        "file.read",
        "incus.instance.read",
        "git.blob.read",
        "http.probe",
    ];
    if !supports("actions", &actions)
        || !supports("node_targets", &actions)
        || !supports("features", &["http.probe.body", "http.probe.expect"])
    {
        return Err(unavailable());
    }
    Ok(json!({"live": live, "inventory": hex::encode(Sha256::digest(&bytes)), "node": node}))
}

pub(super) async fn bind(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    record: i64,
    node: i64,
    input: &Value,
    at: &str,
) -> laravel::Result<()> {
    let sha = input["sha"]
        .as_str()
        .ok_or_else(|| engine::fail("Retained revision unavailable"))?;
    let live = input["retained_refusal"]["live"]
        .as_str()
        .ok_or_else(|| engine::fail("Serving revision unavailable"))?;
    let digest = input["retained_refusal"]["inventory"]
        .as_str()
        .ok_or_else(|| engine::fail("Release inventory digest unavailable"))?;
    let file = |path: String, expect| json!({"action":"file.read","input":{"path":path},"expect":expect,"node":node});
    let container = |name: String, expect| {
        json!({"action":"incus.instance.read",
        "input":{"project":"orbit-releases","name":name,"timeout_seconds":3},"expect":expect,"capture":true,"node":node})
    };
    let blob = |path: &str, offset| {
        json!({"action":"git.blob.read",
        "input":{"repository":"/home/orbit/shared/orbit.git","commit":sha,"path":path,"offset":offset,"max_bytes":4096,"budget_ms":3000},
        "expect":[],"capture":true,"node":node})
    };
    let http = |path: &str| {
        json!({"action":"http.probe",
        "input":{"url":format!("https://gateway.orbit{path}"),"budget_ms":3000,"answer":"body","ca":"/etc/caddy/orbit-cert-current/root-ca.pem"},
        "expect":[],"capture":true,"node":node})
    };
    let lease = format!("r2 {id} {record} {live} {sha} {digest}\n");
    let lease = file(
        format!("{JOURNAL}retained-refusal"),
        json!({"state":"present","type":"file","sha256":hex::encode(Sha256::digest(lease))}),
    );
    let inventory = file(
        INVENTORY.into(),
        json!({"state":"present","type":"file","sha256":digest}),
    );
    let mut steps = vec![
        ("lease".into(), lease.clone()),
        ("inventory".into(), inventory.clone()),
    ];
    for marker in [
        "operation",
        "operation.next",
        "rollback",
        "rollback.next",
        "prep-owed",
        "reconcile",
        "publication",
    ] {
        steps.push((
            format!("journal-{marker}"),
            file(format!("{JOURNAL}{marker}"), json!({"state":"absent"})),
        ));
    }
    steps.extend([
        (
            "old".into(),
            container(
                format!("gateway-{}", &sha[..12]),
                json!({"state":"present","status":"Stopped"}),
            ),
        ),
        (
            "live".into(),
            container(
                format!("gateway-{}", &live[..12]),
                json!({"state":"present","status":"Running"}),
            ),
        ),
        (
            "preparation".into(),
            container("prepare-gateway".into(), json!([])),
        ),
        (
            "controller".into(),
            blob("swamp/scripts/gateway-release-container.sh", 0),
        ),
    ]);
    for offset in (0..16_384).step_by(4096) {
        steps.push((
            format!("activation-workflow-{offset}"),
            blob(
                "swamp/workflows/workflow-production-release-activate.yaml",
                offset,
            ),
        ));
    }
    steps.extend([
        ("public-up".into(), http("/up")),
        ("public-status".into(), http("/api/v1/gateway/status")),
        ("inventory-final".into(), inventory),
        ("lease-final".into(), lease),
    ]);
    let mut plan = serde_json::Map::new();
    let mut after = json!([]);
    for (name, spec) in steps {
        tx.query("insert into operation_engine_steps (operation_id,name,node_id,action,target,after,status,sends,
            budget_ms,resend_ms,optional,success,created_at,updated_at)
            values (?,?,?,?,?,?,'pending',0,180000,10000,0,'output',?,?)")
            .bind(id).bind(&name).bind(node).bind(spec["action"].as_str()).bind(node.to_string()).bind(after.to_string())
            .bind(at).bind(at).statement().await?;
        after = json!([name]);
        plan.insert(name, spec);
    }
    let admitted = engine::now_ms();
    let state = json!({"swamp_run_id":format!("engine-{id}"),"engine":{
        "owner":"rust","start_pending":true,"admitted_ms":admitted,"budget_seconds":3600,
        "deadline_ms":admitted+3_600_000,
        "receipt_plan":{"kind":KIND,"fence":"gateway-release","steps":plan}
    }});
    tx.query("update operations set sequence = sequence + 1, state = ? where id = ?")
        .bind(state.to_string())
        .bind(id)
        .statement()
        .await?;
    crate::firewall_notices::operation(tx, id, false, false).await?;
    Ok(())
}
