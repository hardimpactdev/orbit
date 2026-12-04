//! Public admission of node.ssh_access_converge. Its bound workflow and receipt plan share the same intent.
use std::{net::SocketAddr, time::Duration};

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::Response,
};
use laravel::db::AnyTransaction;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    activity_http::{
        Answer, active_peer, error, gateway_db, gateway_response, request_id, respond,
        target_access,
    },
    engine,
    firewall::{now, operation_data},
    public_http::{
        CommandAudit, PublicInput, idempotency_key, operation_fingerprint, operation_replay,
        strict_body,
    },
};

use super::ssh_operations::{ACCESS_PLAN, control_node};

const KIND: &str = "node.ssh_access_converge";
const COMMAND: &str = "node:ssh-access:converge";
const APPEND: &str = "ssh.authorized_key.ensure";

#[derive(laravel::db::FromRow)]
struct Node {
    id: i64,
    name: String,
    status: String,
    platform: Option<String>,
    ssh_host_fingerprint: Option<String>,
}

pub(super) async fn start(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(node): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let request_id = request_id(&headers);
    let response_id = request_id.clone();
    let task = laravel::task::spawn(async move {
        let input = match PublicInput::from_http(&headers, &uri, bytes) {
            Ok(input) => input,
            Err(answer) => {
                return Ok(CommandAudit::refuse_unparsed(
                    COMMAND,
                    &request_id,
                    peer,
                    &Method::POST,
                    &uri,
                    answer,
                )
                .await);
            }
        };
        let audit = CommandAudit::start_for(
            COMMAND,
            &request_id,
            peer,
            &Method::POST,
            &uri,
            &input.fields,
        )
        .await?;
        let mut target = None;
        let (status, body, _) = admit(
            peer,
            &node,
            &headers,
            &input.bytes,
            &request_id,
            &mut target,
        )
        .await
        .unwrap_or_else(|error| {
            tracing::error!(%error, "Node SSH access admission failed");
            crate::activity_http::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway.unhandled",
                "The gateway could not complete the request.",
                json!({}),
            )
        });
        if let Err(error) = audit.finish(target, status.as_u16(), &body).await {
            tracing::error!(%error, "Node SSH access Activity completion failed");
        }
        Ok::<_, laravel::Error>(respond(status, &request_id, body))
    });
    match task.await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => gateway_response(COMMAND, &response_id, Err(error)),
        Err(error) => {
            tracing::error!(%error, "Node SSH access request task failed");
            gateway_response(
                COMMAND,
                &response_id,
                Err(laravel::abort_with(
                    500,
                    "Node SSH access request task failed",
                )),
            )
        }
    }
}

async fn admit(
    peer: SocketAddr,
    node: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
    target: &mut Option<i64>,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(denied) => return Ok(denied),
    };
    let db = gateway_db()?;
    let Some(node) = db
        .query("select id, name, status, platform, ssh_host_fingerprint from nodes where id = ?")
        .bind(node)
        .select_one_as::<Node>()
        .await?
    else {
        return Ok(error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        ));
    };
    *target = Some(node.id);
    if let Some(denied) = target_access(&caller, node.id, &node.name).await? {
        return Ok(denied);
    }
    let key = match idempotency_key(headers) {
        Ok(key) => key,
        Err(answer) => return Ok(answer),
    };
    let fingerprint =
        key.map(|_| operation_fingerprint(None, &format!(r#"{{"node":{}}}"#, node.id), body));

    let mut tx = db.begin().await?;
    tx.query("update nodes set id = id where id = ?")
        .bind(node.id)
        .statement()
        .await?;
    if let Some((key, fingerprint)) = key.zip(fingerprint.as_deref()) {
        match operation_replay(&mut tx, KIND, key, fingerprint).await? {
            Ok(Some(id)) => return accepted(&mut tx, id, request_id).await,
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
    }
    if let Err(answer) = strict_body(body, &[], false) {
        return Ok(answer);
    }

    let mut intent = match crate::firewall_swamp::ssh_input(&mut tx, node.id).await? {
        Ok(ssh) => ssh,
        Err(answer) => return Ok(answer),
    };
    if intent["target"]["user"] == "root" {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "node.ssh_account_invalid",
            "SSH access publication requires the managed non-root account.",
            json!({}),
        ));
    }
    let control = intent["control_node_id"]
        .as_i64()
        .ok_or_else(|| engine::fail("missing SSH control Node"))?;
    let keys = json!([intent["public_key"]]);
    let digest = intent_digest(&intent["target"], &keys)?;
    intent["platform"] = json!(node.platform);
    intent["keys"] = keys;
    intent["digest"] = json!(digest);

    if let Some(id) = tx.query("select id from (
            select id, status, result from operations
            where kind = ? and target_type = 'node' and target_id = ?
            and json_extract(input, '$.intent.digest') = ? and status in ('queued','running','succeeded')
            order by id desc limit 1
        ) where status != 'succeeded' or json_type(result, '$.ssh_access_ready') = 'true'")
        .bind(KIND).bind(node.id).bind(&digest).scalar::<i64>().await?
    {
        return accepted(&mut tx, id, request_id).await;
    }

    if tx.query("select id from operations where kind in ('node.remove', 'node.ssh_access_converge')
        and target_type = 'node' and target_id = ? and (
            status in ('queued','running','waiting') or lock_key is not null or
            (status = 'failed' and json_extract(state,'$.native_timeout') is not null
                and json_extract(state,'$.swamp_start') is not null
                and json_extract(state,'$.native_cancel_confirmed_at') is null
                and coalesce(json_extract(state,'$.native_timeout.native_terminal_status'),'unproven') = 'unproven')
        ) limit 1")
        .bind(node.id).scalar::<i64>().await?.is_some()
    {
        return Ok(error(StatusCode::CONFLICT, "operation.target_busy", "Another Operation owns this account file.", json!({})));
    }

    if tx
        .query("select 1 from deprecated_operation_versions where kind = ? and version = 1")
        .bind(KIND)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(error(
            StatusCode::CONFLICT,
            "operation.version_deprecated",
            "This Gateway cannot admit the selected Operation version.",
            json!({}),
        ));
    }
    let mut worker = qualify_worker(&node, &intent, control).await;
    if let Some(worker) = &mut worker {
        let fingerprint = crate::worker_rpc::client(Duration::from_secs(2))?
            .get("http://127.0.0.1/engine/signer-fingerprint")
            .send()
            .await
            .map_err(engine::fail)?
            .error_for_status()
            .map_err(engine::fail)?
            .json::<String>()
            .await
            .map_err(engine::fail)?;
        worker["signer_sha256"] = json!(fingerprint);
    }
    let participants = if control == node.id {
        vec![control]
    } else {
        vec![control, node.id]
    };
    let mut input =
        json!({"intent": intent, "execution_secrets": [], "participant_node_ids": participants});
    if let Some(worker) = &worker {
        input["rust_ssh"] = worker.clone();
    }
    let at = now();
    let id = tx.query("insert into operations
        (operation_version, child_versions, kind, target_type, target_id, node_id, lock_key, input, state,
         status, sequence, attempts, triggered_by, request_id, idempotency_key, idempotency_fingerprint, created_at, updated_at)
        values (1, '[]', ?, 'node', ?, ?, ?, ?, '[]', 'queued', 1, 0, 'operator', ?, ?, ?, ?, ?) returning id")
        .bind(KIND).bind(node.id).bind(node.id).bind(format!("node_authorized_keys:{}", node.id))
        .bind(input.to_string()).bind(request_id).bind(key).bind(fingerprint).bind(&at).bind(&at)
        .insert_returning_id().await?.ok_or_else(|| engine::fail("SSH access admission vanished"))?;
    crate::firewall_notices::operation(&mut tx, id, true, true).await?;
    if worker.is_some() {
        bind_worker(&mut tx, id, node.id, &at).await?;
        crate::firewall_notices::operation(&mut tx, id, false, false).await?;
    } else {
        crate::firewall_swamp::start(
            &mut tx,
            id,
            node.id,
            Some("operation-node-ssh-access-converge"),
        )
        .await?;
    }
    let reply = accepted(&mut tx, id, request_id).await?;
    tx.commit().await?;
    if worker.is_some()
        && let Err(error) = engine::publish_start(id).await
    {
        tracing::error!(operation = id, %error, "Node SSH access start was not confirmed");
    }
    Ok(reply)
}

fn intent_digest(target: &Value, keys: &Value) -> laravel::Result<String> {
    #[derive(serde::Serialize)]
    struct Target<'a> {
        name: &'a Value,
        node_id: &'a Value,
        host: &'a Value,
        user: &'a Value,
        port: &'a Value,
        host_keys: &'a Value,
    }

    #[derive(serde::Serialize)]
    struct DigestInput<'a> {
        target: Target<'a>,
        keys: &'a Value,
    }

    let encoded = crate::php_json::encode_ordered(&DigestInput {
        target: Target {
            name: &target["name"],
            node_id: &target["node_id"],
            host: &target["host"],
            user: &target["user"],
            port: &target["port"],
            host_keys: &target["host_keys"],
        },
        keys,
    })?;
    Ok(hex::encode(Sha256::digest(encoded)))
}

async fn qualify_worker(node: &Node, intent: &Value, control: i64) -> Option<Value> {
    use base64::{
        Engine as _,
        engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
    };
    let target = &intent["target"];
    let fingerprint = node.ssh_host_fingerprint.as_deref()?;
    if control_node() != Some(control)
        || std::env::var("ORBIT_RUST_NODE_SSH_ACCESS_NODE")
            .ok()?
            .as_str()
            != node.id.to_string()
        || node.status != "active"
        || node.platform.as_deref() != Some("linux")
        || target["user"] != "orbit"
        || target["host"]
            .as_str()?
            .parse::<std::net::IpAddr>()
            .is_err()
    {
        return None;
    }
    let key = target["host_keys"][0].as_str()?.split_once(' ')?.1;
    let pin = STANDARD_NO_PAD.encode(Sha256::digest(STANDARD.decode(key).ok()?));
    if fingerprint != format!("SHA256:{pin}") {
        return None;
    }
    let report = tokio::time::timeout(Duration::from_secs(1), engine::node_report(node.id))
        .await
        .ok()?
        .ok()?;
    for field in ["actions", "node_targets"] {
        if !report[field]
            .as_array()?
            .iter()
            .any(|action| action == APPEND)
        {
            return None;
        }
    }
    if !engine::supports_local_plan(ACCESS_PLAN).await {
        return None;
    }
    Some(json!({
        "target": target, "fingerprint": fingerprint, "public_key": intent["public_key"],
        "control_node_id": control,
    }))
}

async fn bind_worker(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    node: i64,
    at: &str,
) -> laravel::Result<()> {
    tx.query(
        "insert into operation_engine_steps (operation_id, name, node_id, action, target, after,
        status, sends, budget_ms, resend_ms, created_at, updated_at)
        values (?, 'append-authorized-key', ?, ?, ?, '[]', 'pending', 0, 60000, 10000, ?, ?)",
    )
    .bind(id)
    .bind(node)
    .bind(APPEND)
    .bind(node.to_string())
    .bind(at)
    .bind(at)
    .statement()
    .await?;
    let now = engine::now_ms();
    let state = json!({"swamp_run_id": format!("engine-{id}"), "engine": {
        "owner": "rust", "plan": ACCESS_PLAN, "admitted_ms": now, "deadline_ms": now + 120_000,
        "budget_seconds": 120, "start_pending": true
    }});
    // PHP's OperationStore::change advances the sequence when the plan is bound.
    tx.query("update operations set state = ?, sequence = sequence + 1 where id = ?")
        .bind(state.to_string())
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

async fn accepted(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    request_id: &str,
) -> laravel::Result<Answer> {
    let data = operation_data(tx, id, true).await?;
    Ok((
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": request_id}}),
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::intent_digest;
    use serde_json::json;
    use sha2::{Digest, Sha256};

    #[test]
    fn uses_php_field_order_and_escaping_for_intent_reuse() {
        let target = json!({"name":"target", "node_id":17, "host":"10.0.0.17", "user":"orbit",
            "port":22, "host_keys":["ssh-ed25519 host/key"]});
        let keys = json!(["ssh-ed25519 public/key"]);
        let php = r#"{"target":{"name":"target","node_id":17,"host":"10.0.0.17","user":"orbit","port":22,"host_keys":["ssh-ed25519 host\/key"]},"keys":["ssh-ed25519 public\/key"]}"#;
        assert_eq!(
            intent_digest(&target, &keys).unwrap(),
            hex::encode(Sha256::digest(php))
        );
    }
}
