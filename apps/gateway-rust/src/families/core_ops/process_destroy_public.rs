//! Public Process removal across Rust receipt plans and Swamp workflows,
//! preserving byte-equal PHP ProcessRemovalGuard denials and post-deletion replay.

use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, OriginalUri, Path},
    http::{HeaderMap, Method, StatusCode},
    response::Response,
};
use serde_json::{Value, json};

use super::activity_target::{Subject, Target as ActivityTarget};
use crate::{
    activity_http::{Answer, active_peer, error, gateway_db, request_id, respond},
    firewall::operation_data,
    node_work_admission::{self, Work},
    process_admission::{
        destroy_target::{self, Target},
        owner::{self, DestroyReceipt},
        removal_guard, request as process_request,
        stage::{assert_fence_free, assert_not_upgrading, stage_receipt_plan, stage_swamp},
    },
    public_http::{self, CommandAudit, PublicInput},
};

const KIND: &str = "process.destroy";

pub(super) async fn public_destroy(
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
    let audit = match CommandAudit::start_for(
        "process:destroy",
        &request,
        peer,
        &Method::DELETE,
        &uri,
        &input.fields,
    )
    .await
    {
        Ok(audit) => audit,
        Err(failure) => {
            public_http::report_failure(
                &request,
                "process:destroy",
                status,
                Some("gateway.unhandled"),
                Some(&failure),
            );
            return respond(status, &request, internal().1);
        }
    };
    let mut subject = ActivityTarget::ProcessInput(
        &crate::read_audit::query_values(uri.query()).unwrap_or_default()["target_type"],
        &input.fields["target_id"],
    )
    .subject()
    .await;
    let (status, body, _) =
        match public_admit(peer, &raw_id, &headers, &input, &request, &mut subject).await {
            Ok(answer) => answer,
            Err(failure) => {
                public_http::report_failure(
                    &request,
                    "process:destroy",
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
        tracing::error!("Process destroy Activity completion failed");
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
    let deadline = public_http::admission_deadline(
        headers,
        "x-orbit-destroy-deadline-ms",
        std::time::Duration::from_secs(15),
    );
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    if let Err(answer) = super::reject_multipart(headers) {
        return Ok(answer);
    }
    let Some(process_id) = parse_positive_id(raw_id) else {
        return Ok(not_found());
    };
    let identity =
        match public_http::operation_identity(headers, &input.bytes, &json!({"process": raw_id})) {
            Ok(identity) => identity,
            Err(answer) => return Ok(answer),
        };
    let receipt = identity.as_ref().map(|value| DestroyReceipt {
        key: value.key.as_str(),
        caller: caller.id,
    });

    let mut tx = gateway_db()?.begin().await?;
    let serving = match owner::serving_node(&mut tx, process_id, receipt).await? {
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

    let named_instance_id = match process_request::destroy_instance(&input.fields) {
        Ok(id) => id,
        Err(answer) => return Ok(answer),
    };

    if let Some(bound) = ActivityTarget::Process(raw_id).subject().await {
        *subject = Some(bound);
    }
    let qualification = async {
        removal_guard::check_via_worker(process_id).await?;
        destroy_target::fetch(process_id, named_instance_id, caller.id).await
    };
    let target = match tokio::time::timeout_at(deadline, qualification).await {
        Ok(Ok(target)) => target,
        Ok(Err(answer)) => return Ok(answer),
        Err(_) => return Ok(destroy_target::unavailable()),
    };
    let key = identity
        .as_ref()
        .map(|value| (value.key.as_str(), value.fingerprint.as_str()));
    commit_destroy(process_id, target, caller.id, key, request, deadline).await
}

async fn commit_destroy(
    process_id: i64,
    target: Target,
    caller_id: i64,
    key: Option<(&str, &str)>,
    request: &str,
    deadline: tokio::time::Instant,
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

    let exists: Option<i64> = tx
        .query("select id from processes where id=?")
        .bind(process_id)
        .scalar()
        .await?;
    if exists.is_none() {
        return Ok(not_found());
    }
    let has_routes: Option<i64> = tx
        .query("select route_id from route_custom_proxies where process_id=? limit 1")
        .bind(process_id)
        .scalar()
        .await?;
    if has_routes.is_some() {
        return Ok(error(
            StatusCode::CONFLICT,
            "process.has_routes",
            &format!(
                "Process [{}] is still targeted by a custom proxy Route.",
                target.name
            ),
            json!({}),
        ));
    }
    if let Err(answer) = assert_not_upgrading(&mut tx, process_id, &target.name).await? {
        return Ok(answer);
    }
    if let Err(answer) = assert_fence_free(&mut tx, process_id).await? {
        return Ok(answer);
    }

    let (op, publish_engine) = match target.steps {
        Some(steps) if !steps.is_empty() => {
            match stage_receipt_plan(
                &mut tx,
                KIND,
                process_id,
                &target.owner_type,
                target.owner_id,
                target.node_id,
                &target.operation_input,
                steps,
                target.budget_seconds,
                request,
                key,
            )
            .await?
            {
                Ok(op) => (op, true),
                Err(answer) => return Ok(answer),
            }
        }
        _ => {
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
        }
    };

    tx.query(
        "update processes set status='removing', failed_step=null, error_code=null, updated_at=datetime('now') where id=?",
    )
    .bind(process_id)
    .statement()
    .await?;

    let data = operation_data(&mut tx, op, false).await?;
    if tokio::time::Instant::now() >= deadline {
        return Ok(destroy_target::unavailable());
    }
    tx.commit().await?;
    if publish_engine {
        let _ = tokio::time::timeout_at(deadline, crate::engine_worker::request_start(op)).await;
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
