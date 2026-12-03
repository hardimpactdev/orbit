//! Shared staged publisher input, and the private manual Caddy publication.
use std::{process::Stdio, time::Duration};

use laravel::axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use orbit_executor_core::action::Action;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    activity_http::gateway_db,
    engine,
    route_engine::{
        self, CADDY_LOCK, CADDYFILE, Outputs, Step, blob, invalid, observation, owner, text,
    },
};

pub(crate) const FEATURE: &str = "config.caddy_staged_publication";
pub(crate) const KIND: &str = "route.caddy_converge";
pub(crate) const POST_CHECK: &str = "post-check-caddy";
const CAPTURE: &str = "capture-caddy";
const GUARD: &str = "read-caddy";
const ACCOUNT: &str = "read-caddy-account";
const PUBLISH: &str = "publish-caddy";

pub(crate) enum Replace {
    Always,
    IfDifferent,
}

pub(crate) fn read_input() -> Value {
    json!({"path":CADDYFILE,"link_revision":true})
}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn publish_input(
    content: &str,
    observed: &Value,
    replace: Replace,
) -> laravel::Result<Value> {
    let guard = match (observed["state"].as_str(), observed["type"].as_str()) {
        (Some("absent"), None) => json!({"state":"absent"}),
        (Some("present"), Some("file")) => {
            let hash = text(observed, "sha256")?;
            if !digest(hash) {
                return Err(invalid("route.file_digest_invalid"));
            }
            json!({"state":"present","type":"file","sha256":hash})
        }
        (Some("present"), Some("symlink")) => {
            let hash = text(observed, "link_sha256")?;
            if !digest(hash) {
                return Err(invalid("route.file_digest_invalid"));
            }
            json!({"state":"present","type":"symlink","link_sha256":hash})
        }
        _ => return Err(invalid("route.file_type_unsupported")),
    };
    let replace = match replace {
        Replace::Always => "always",
        Replace::IfDifferent => "if_different",
    };
    Ok(json!({"caddy_publication":{
        "path":CADDYFILE,"lock":CADDY_LOCK,"content":blob(content),"guard":guard,
        "owner":owner("root","caddy","0640"),"validator_user":"caddy","unit":"caddy.service","replace":replace
    }}))
}

fn graph(node: i64) -> [Step; 5] {
    [
        Step::local(CAPTURE, "caddy.capture", vec![], 30_000),
        Step::host(
            GUARD,
            node,
            Action::FileRead,
            vec![CAPTURE.into()],
            30_000,
            15_000,
        ),
        Step::host(
            ACCOUNT,
            node,
            Action::AccountRead,
            vec![CAPTURE.into()],
            30_000,
            15_000,
        ),
        Step::host(
            PUBLISH,
            node,
            Action::ConfigApply,
            vec![GUARD.into(), ACCOUNT.into()],
            210_000,
            195_000,
        ),
        Step::host(
            POST_CHECK,
            node,
            Action::FileRead,
            vec![PUBLISH.into()],
            30_000,
            15_000,
        ),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConsoleBuild {
    node_id: i64,
    operation_version: i64,
}

pub(crate) async fn admit(Json(input): Json<ConsoleBuild>) -> Response {
    match admit_once(input).await {
        Ok(id) => (StatusCode::ACCEPTED, Json(json!({"operation_id":id}))).into_response(),
        Err((status, code)) => (status, Json(json!({"error":{"code":code}}))).into_response(),
    }
}

async fn admit_once(input: ConsoleBuild) -> Result<i64, (StatusCode, &'static str)> {
    let ConsoleBuild {
        node_id,
        operation_version,
    } = input;
    if node_id <= 0 || operation_version <= 0 {
        return Err((StatusCode::UNPROCESSABLE_ENTITY, "caddy.input_invalid"));
    }
    let report = engine::node_report(node_id).await.unwrap_or_default();
    let has = |group: &str, item: &str| {
        report[group]
            .as_array()
            .is_some_and(|items| items.iter().any(|entry| entry == item))
    };
    let graph = graph(node_id);
    if !has("features", FEATURE)
        || graph
            .iter()
            .any(|step| step.node_id > 0 && !has("actions", &step.action))
    {
        return Err((StatusCode::CONFLICT, "route.executor_unavailable"));
    }
    let id = admit_transaction(node_id, operation_version, &graph)
        .await
        .map_err(|error| {
            tracing::error!(node_id, %error, "manual Caddy admission failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "route.publication_unavailable",
            )
        })?;
    if let Err(error) = engine::publish_start(id).await {
        tracing::error!(operation = id, %error, "manual Caddy start publish was not confirmed");
    }
    Ok(id)
}

async fn admit_transaction(node: i64, version: i64, graph: &[Step]) -> laravel::Result<i64> {
    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    let at = laravel::time::Timestamp::now()
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string();
    let input = json!({"reason":"Manual Caddy build"});
    let id = tx.query("insert into operations (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
                              triggered_by,created_at,updated_at)
                       select ?,?,'node_route_projection',id,id,?,'[]','queued',1,0,'console',?,? from nodes where id=? returning id")
        .bind(version).bind(KIND).bind(input.to_string()).bind(&at).bind(&at).bind(node)
        .insert_returning_id().await?.ok_or_else(|| invalid("route.node_missing"))?;
    let mut input = input;
    input["operation_id"] = json!(id);
    tx.query("update operations set input=? where id=?")
        .bind(input.to_string())
        .bind(id)
        .statement()
        .await?;
    route_engine::bind(&mut tx, id, graph).await?;
    tx.commit().await?;
    Ok(id)
}

pub(crate) fn captured(caddy: &Value) -> laravel::Result<(&str, String)> {
    let content = text(caddy, "content")?;
    let hash = hex::encode(Sha256::digest(content.as_bytes()));
    let addresses = caddy["listen_addresses"].as_array();
    if !content.starts_with("# Managed by Orbit: Node Caddy build\n")
        || caddy["version"] != hash[..32]
        || caddy["unserved"].as_bool().is_none()
        || addresses.is_none_or(|rows| {
            rows.iter().any(|row| {
                row.as_str()
                    .is_none_or(|ip| ip.parse::<std::net::Ipv4Addr>().is_err())
            })
        })
    {
        return Err(invalid("caddy.input_invalid"));
    }
    Ok((content, hash))
}

pub(crate) async fn local_step(plan: &Value, step: &Step) -> laravel::Result<Option<String>> {
    if step.name != CAPTURE {
        return Err(invalid("caddy.unknown_step"));
    }
    let operation = plan["operation_id"]
        .as_i64()
        .ok_or_else(|| invalid("route.operation_missing"))?;
    let gateway = std::env::var_os("SPIKE_ROUTE_PHP_ROOT")
        .ok_or_else(|| invalid("caddy.capture_unavailable"))?;
    let script = std::env::var_os("SPIKE_ROUTE_CADDY_CAPTURE")
        .ok_or_else(|| invalid("caddy.capture_unavailable"))?;
    let mut command = tokio::process::Command::new("php");
    command
        .arg(script)
        .arg(operation.to_string())
        .current_dir(gateway)
        .kill_on_drop(true)
        .stdin(Stdio::null());
    let reply = tokio::time::timeout(Duration::from_secs(8), command.output())
        .await
        .map_err(|_| invalid("caddy.capture_timed_out"))?
        .map_err(|_| invalid("caddy.capture_unavailable"))?;
    if !reply.status.success() {
        return Err(invalid("caddy.capture_failed"));
    }
    let caddy: Value =
        serde_json::from_slice(&reply.stdout).map_err(|_| invalid("caddy.input_invalid"))?;
    captured(&caddy)?;
    Ok(Some(caddy.to_string()))
}

fn caddy_gid(outputs: &Outputs) -> laravel::Result<u64> {
    account_gid(&observation(outputs, ACCOUNT)?)
}

pub(crate) fn account_gid(account: &Value) -> laravel::Result<u64> {
    account["gid"]
        .as_u64()
        .filter(|_| {
            account["state"] == "present"
                && account["user"] == "caddy"
                && account["group"] == "caddy"
        })
        .ok_or_else(|| invalid("route.account_invalid"))
}

pub(crate) fn input(step: &Step, outputs: &Outputs) -> laravel::Result<Value> {
    match step.name.as_str() {
        GUARD => Ok(read_input()),
        ACCOUNT => Ok(json!({"user":"caddy"})),
        PUBLISH => {
            caddy_gid(outputs)?;
            let caddy = observation(outputs, CAPTURE)?;
            let (content, _) = captured(&caddy)?;
            publish_input(content, &observation(outputs, GUARD)?, Replace::Always)
        }
        POST_CHECK => Ok(json!({"path":CADDYFILE})),
        _ => Err(invalid("caddy.unknown_step")),
    }
}

pub(crate) fn verify(outputs: &Outputs, observed: &Value) -> laravel::Result<()> {
    let caddy = observation(outputs, CAPTURE)?;
    let (_, hash) = captured(&caddy)?;
    verify_file(&hash, caddy_gid(outputs)?, observed)
}

pub(crate) fn verify_file(hash: &str, gid: u64, observed: &Value) -> laravel::Result<()> {
    if observed["state"] != "present"
        || observed["type"] != "file"
        || observed["sha256"] != hash
        || observed["uid"] != 0
        || observed["gid"] != gid
        || observed["mode"] != "0640"
    {
        return Err(invalid("config.verify_failed"));
    }
    Ok(())
}

pub(crate) fn success(outputs: &Outputs) -> laravel::Result<Value> {
    let captured = observation(outputs, CAPTURE)?;
    Ok(json!({"ready":true, "result":"published", "version":text(&captured,"version")?}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route_engine::StepOutput;

    #[test]
    fn published_result_requires_the_captured_bytes_and_caddy_metadata() {
        let content = "# Managed by Orbit: Node Caddy build\n";
        let hash = hex::encode(Sha256::digest(content));
        let outputs = [
            (CAPTURE, json!({"content": content, "version": &hash[..32], "unserved": false, "listen_addresses": []})),
            (ACCOUNT, json!({"state": "present", "user": "caddy", "group": "caddy", "gid": 42})),
        ].into_iter().map(|(name, value)| (
            name.to_owned(),
            StepOutput { output: Some(value.to_string()), done_ms: None },
        )).collect();
        let mut observed = json!({"state": "present", "type": "file", "sha256": hash, "uid": 0, "gid": 42, "mode": "0640"});

        verify(&outputs, &observed).unwrap();
        assert_eq!(
            success(&outputs).unwrap(),
            json!({"ready": true, "result": "published", "version": &hash[..32]})
        );
        observed["gid"] = json!(43);
        assert!(verify(&outputs, &observed).is_err());
    }
}
