//! Public Process stop across Rust host-control plans and Swamp workflows.

use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, OriginalUri, Path},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde_json::{Value, json};

use super::activity_target::{Subject, Target as ActivityTarget};
use crate::{
    activity_http::{Answer, active_peer, error, gateway_db, request_id, respond},
    engine,
    firewall::operation_data,
    firewall_notices::committed_operation,
    node_work_admission::{self, Work},
    process_admission::{
        owner,
        stage::{assert_alone, assert_fence_free, assert_not_upgrading, stage_swamp},
        stop as stop_guard,
        stop_target::{self, Target},
    },
    public_http::{self, CommandAudit, PublicInput},
};

const KIND: &str = "process.stop";

#[derive(laravel::db::FromRow)]
struct ProcessState {
    name: String,
    desired_state: String,
}

pub(super) async fn public_stop(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    OriginalUri(uri): OriginalUri,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let request = request_id(&headers);
    let status = StatusCode::INTERNAL_SERVER_ERROR;
    let internal = || {
        error(
            status,
            "gateway.unhandled",
            "The gateway could not complete the request.",
            json!({}),
        )
    };
    let input = PublicInput::from_http(&headers, &uri, bytes);
    let audit = match CommandAudit::start("process:stop", &request, peer, &uri, &input.fields).await
    {
        Ok(audit) => audit,
        Err(failure) => {
            public_http::report_failure(
                &request,
                "process:stop",
                status,
                Some("gateway.unhandled"),
                Some(&failure),
            );
            return respond(status, &request, internal().1);
        }
    };
    let mut subject =
        ActivityTarget::ProcessInput(&input.fields["target_type"], &input.fields["target_id"])
            .subject()
            .await;
    let (status, body, _) =
        match public_admit(peer, &raw_id, &headers, &input, &request, &mut subject).await {
            Ok(answer) => answer,
            Err(failure) => {
                public_http::report_failure(
                    &request,
                    "process:stop",
                    status,
                    Some("gateway.unhandled"),
                    Some(&failure),
                );
                internal()
            }
        };
    if audit
        .finish_subject(subject, status.as_u16(), &body)
        .await
        .is_err()
    {
        tracing::error!("Process stop Activity completion failed");
    }
    respond(status, &request, body)
}

async fn public_admit(
    peer: SocketAddr,
    raw_id: &str,
    headers: &HeaderMap,
    input: &PublicInput,
    request: &str,
    subject: &mut Option<Subject>,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    if let Some(bound) = ActivityTarget::Process(raw_id).subject().await {
        *subject = Some(bound);
    }
    if let Err(answer) = super::reject_multipart(headers) {
        return Ok(answer);
    }
    let Some(process_id) = parse_positive_id(raw_id) else {
        return Ok(not_found());
    };
    let identity = match public_http::operation_identity(
        headers,
        &input.bytes,
        &json!({"process": process_id}),
    ) {
        Ok(identity) => identity,
        Err(answer) => return Ok(answer),
    };

    let mut tx = gateway_db()?.begin().await?;
    let serving = match owner::serving_node(&mut tx, process_id, None).await? {
        Ok(node) => node,
        Err(answer) => return Ok(answer),
    };
    if let Err(answer) = owner::require_access(&caller, &serving).await? {
        return Ok(answer);
    }
    if let Some(identity) = &identity
        && let Some(answer) =
            public_http::operation_replay_receipt(&mut tx, KIND, identity, request).await?
    {
        return Ok(answer);
    }
    tx.commit().await?;

    let target = match stop_target::fetch(process_id, caller.id).await {
        Ok(target) => target,
        Err(answer) => return Ok(answer),
    };
    let key = identity
        .as_ref()
        .map(|value| (value.key.as_str(), value.fingerprint.as_str()));
    commit_stop(process_id, target, caller.id, key, request).await
}

async fn commit_stop(
    process_id: i64,
    target: Target,
    caller_id: i64,
    key: Option<(&str, &str)>,
    request: &str,
) -> laravel::Result<Answer> {
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    tx.query("update processes set id=id where 0")
        .statement()
        .await?;
    if let Some((key, fingerprint)) = key {
        match public_http::operation_replay(&mut tx, KIND, key, fingerprint).await? {
            Ok(Some(op)) => {
                let data = operation_data(&mut tx, op, true).await?;
                tx.commit().await?;
                return Ok(accepted(data, request));
            }
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
    }
    if let Some(answer) = node_work_admission::check(
        &mut tx,
        Work {
            kind: KIND,
            node: target.node_id,
            input: &target.operation_input,
            parent: None,
            caller: caller_id,
            request_id: request,
        },
    )
    .await?
    {
        return Ok(answer);
    }

    let Some(row) = tx
        .query("select name, desired_state from processes where id=?")
        .bind(process_id)
        .select_one_as::<ProcessState>()
        .await?
    else {
        return Ok(not_found());
    };
    if let Err(answer) = stop_guard::check(
        &mut tx,
        process_id,
        &row.name,
        row.desired_state == "running",
    )
    .await?
    {
        return Ok(answer);
    }
    if let Err(answer) = assert_not_upgrading(&mut tx, process_id, &target.name).await? {
        return Ok(answer);
    }
    if let Err(answer) = assert_fence_free(&mut tx, process_id).await? {
        return Ok(answer);
    }

    let (op, publish_engine) = if target.mode == "host_control" {
        let fence = format!("process:{process_id}");
        let op = tx
            .query(
                "insert into operations (operation_version,kind,target_type,target_id,node_id,lock_key,
                    input,state,child_versions,status,sequence,attempts,triggered_by,request_id,
                    idempotency_key,idempotency_fingerprint,created_at,updated_at)
                 values (1,?,'process',?,?,?,?,'[]','[]','queued',1,0,'operator',?,?,?,datetime('now'),datetime('now')) returning id",
            )
            .bind(KIND)
            .bind(process_id)
            .bind(target.node_id)
            .bind(&fence)
            .bind(target.operation_input.to_string())
            .bind(request)
            .bind(key.map(|(k, _)| k))
            .bind(key.map(|(_, f)| f))
            .insert_returning_id()
            .await?
            .ok_or_else(|| laravel::abort_with(500, "process.operation_missing"))?;
        if let Err(answer) =
            assert_alone(&mut tx, op, process_id, &target.owner_type, target.owner_id).await?
        {
            return Ok(answer);
        }
        let step_target = format!("{}:process-{process_id}", target.node_id);
        tx.query(
            "insert into operation_engine_steps (operation_id,name,node_id,action,target,\"after\",
                status,sends,budget_ms,resend_ms,on_failure,optional,success,created_at,updated_at)
             values (?,'converge',?,'systemd.unit.ensure',?,'[]','pending',0,120000,15000,0,0,'applied',datetime('now'),datetime('now'))",
        )
        .bind(op)
        .bind(target.node_id)
        .bind(&step_target)
        .statement()
        .await?;
        let state = json!({
            "swamp_run_id": format!("engine-{op}"),
            "engine": {
                "started_ms": engine::now_ms(),
                "finished_ms": null,
                "owner": "rust",
                "plan": "process.systemd-control",
            },
        });
        tx.query("update operations set state=? where id=?")
            .bind(state.to_string())
            .bind(op)
            .statement()
            .await?;
        committed_operation(&mut tx, op, true, true).await?;
        (op, true)
    } else {
        let op = stage_swamp(
            &mut tx,
            KIND,
            process_id,
            target.node_id,
            &target.operation_input,
            &target.workflow,
            request,
            key,
        )
        .await?;
        (op, false)
    };

    tx.query(
        "update processes set status='provisioning', failed_step=null, error_code=null, updated_at=datetime('now') where id=?",
    )
    .bind(process_id)
    .statement()
    .await?;

    let data = operation_data(&mut tx, op, false).await?;
    tx.commit().await?;
    if publish_engine {
        crate::engine_worker::request_start(op).await;
    }
    Ok(accepted(data, request))
}

fn parse_positive_id(raw: &str) -> Option<i64> {
    let bytes = raw.as_bytes();
    if bytes.is_empty()
        || !(b'1'..=b'9').contains(&bytes[0])
        || !bytes.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    raw.parse::<i64>().ok().filter(|&id| id > 0)
}

fn accepted(data: Value, request: &str) -> Answer {
    (
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": request}}),
        None,
    )
}

fn not_found() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!({}),
    )
}
