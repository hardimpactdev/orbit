//! Public Process upgrade across R1 unchanged, Rust receipt plans, and Swamp workflows.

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
    firewall::operation_data,
    firewall_notices::committed_operation,
    node_work_admission::{self, Work},
    process_admission::{
        owner, request as process_request,
        stage::{stage_receipt_plan, stage_swamp_with_lock},
        upgrade_target::{self, ExpectedArtifact, Target},
    },
    public_http::{self, CommandAudit, PublicInput},
};

const KIND: &str = "process.upgrade";

#[derive(laravel::db::FromRow)]
struct ProcessRow {
    name: String,
    desired_state: String,
    runtime_config: String,
}

#[derive(laravel::db::FromRow)]
struct ArtifactRow {
    id: i64,
    repository: String,
    asset: String,
    binary: String,
    checksums: Option<String>,
    version_args: Option<String>,
    version: Option<String>,
}

pub(super) async fn public_upgrade(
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
    let audit =
        match CommandAudit::start("process:upgrade", &request, peer, &uri, &input.fields).await {
            Ok(audit) => audit,
            Err(failure) => {
                public_http::report_failure(
                    &request,
                    "process:upgrade",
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
                    "process:upgrade",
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
        tracing::error!("Process upgrade Activity completion failed");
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
        "x-orbit-upgrade-deadline-ms",
        std::time::Duration::from_secs(44),
    );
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

    let version = match process_request::upgrade_version(&input.fields) {
        Ok(version) => version,
        Err(answer) => return Ok(answer),
    };

    let target = match tokio::time::timeout_at(
        deadline,
        upgrade_target::fetch(process_id, version, caller.id),
    )
    .await
    {
        Ok(Ok(target)) => target,
        Ok(Err(answer)) => return Ok(answer),
        Err(_) => return Ok(upgrade_target::unavailable()),
    };
    let key = identity
        .as_ref()
        .map(|value| (value.key.as_str(), value.fingerprint.as_str()));
    commit_upgrade(process_id, target, caller.id, key, request, deadline).await
}

async fn commit_upgrade(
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

    let Some(current) = tx
        .query("select name, desired_state, runtime_config from processes where id=?")
        .bind(process_id)
        .select_one_as::<ProcessRow>()
        .await?
    else {
        return Ok(not_found());
    };
    if current.desired_state != "running" {
        return Ok(error(
            StatusCode::CONFLICT,
            "process.not_running",
            &format!(
                "Process [{}] is not running. Start it before you upgrade it.",
                current.name
            ),
            json!({}),
        ));
    }

    let current_artifact = tx
        .query(
            "select id, repository, asset, binary, checksums, version_args, version
             from process_artifacts where process_id=?",
        )
        .bind(process_id)
        .select_one_as::<ArtifactRow>()
        .await?;
    let current_command = serde_json::from_str::<Value>(&current.runtime_config)
        .ok()
        .and_then(|cfg| cfg.get("command").cloned());
    if !current_artifact
        .as_ref()
        .is_some_and(|art| same_artifact(art, &target.expected_artifact))
        || current_command != target.expected_command
    {
        return Ok(error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            &format!(
                "Process [{}] or its release artifact changed while the upgrade was admitted. Try again.",
                current.name
            ),
            json!({}),
        ));
    }

    let busy: Option<i64> = tx
        .query(
            "select id from operations
             where target_type='process' and target_id=?
               and status in ('queued','running','waiting')
             limit 1",
        )
        .bind(process_id)
        .scalar()
        .await?;
    if busy.is_some() {
        return Ok(error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            &format!("Another Operation holds Process [{}].", current.name),
            json!({}),
        ));
    }

    let (op, publish_engine) = if target.mode == "unchanged" {
        let result = target.result.unwrap_or_else(|| json!({}));
        let op = tx
            .query(
                "insert into operations (operation_version,kind,target_type,target_id,node_id,lock_key,
                    input,state,child_versions,result,status,sequence,attempts,triggered_by,request_id,
                    idempotency_key,idempotency_fingerprint,started_at,finished_at,created_at,updated_at)
                 values (1,?,'process',?,?,null,?,'[]','[]',?,'succeeded',2,0,'operator',?,?,?,
                    datetime('now'),datetime('now'),datetime('now'),datetime('now')) returning id",
            )
            .bind(KIND)
            .bind(process_id)
            .bind(target.node_id)
            .bind(target.operation_input.to_string())
            .bind(result.to_string())
            .bind(request)
            .bind(key.map(|(k, _)| k))
            .bind(key.map(|(_, f)| f))
            .insert_returning_id()
            .await?
            .ok_or_else(|| laravel::abort_with(500, "process.operation_missing"))?;
        let state =
            json!({"swamp_start": {"key": format!("operation:{op}"), "workflow": target.workflow}});
        tx.query("update operations set state=? where id=?")
            .bind(state.to_string())
            .bind(op)
            .statement()
            .await?;
        committed_operation(&mut tx, op, true, true).await?;
        (op, false)
    } else if let Some(steps) = target.steps
        && !steps.is_empty()
    {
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
    } else {
        let fence = format!("process:{process_id}");
        let op = stage_swamp_with_lock(
            &mut tx,
            KIND,
            process_id,
            target.node_id,
            Some(&fence),
            &target.operation_input,
            &target.workflow,
            request,
            key,
        )
        .await?;
        (op, false)
    };

    let data = operation_data(&mut tx, op, false).await?;
    if tokio::time::Instant::now() >= deadline {
        return Ok(upgrade_target::unavailable());
    }
    tx.commit().await?;
    if publish_engine {
        // The start is durable. A slow worker acknowledgement cannot extend the relay deadline.
        let _ = tokio::time::timeout_at(deadline, crate::engine_worker::request_start(op)).await;
    }
    Ok(accepted(data, request))
}

fn same_artifact(current: &ArtifactRow, expected: &ExpectedArtifact) -> bool {
    let current_args = current
        .version_args
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    current.id == expected.id
        && current.repository == expected.repository
        && current.asset == expected.asset
        && current.binary == expected.binary
        && current.checksums == expected.checksums
        && current_args == expected.version_args
        && current.version == expected.version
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
