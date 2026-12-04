//! Public admission and worker commit for:
//! - `POST /api/v1/tasks/{task}/publish` (`tasks.publish`)
//! - `POST /api/v1/tasks/{task}/check` (`tasks.check`)

use std::net::SocketAddr;

use laravel::{
    axum::{
        body::Bytes,
        extract::{ConnectInfo, FromRequest, Path, Request as HttpRequest},
        http::{HeaderMap, HeaderValue, StatusCode},
        response::{IntoResponse, Response},
    },
    db::AnyTransaction,
    routing::Routing,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{
    activity_http::{self, Answer, NodeRow, gateway_db},
    credential_admission::{self, Operation, Replay, Request, project_merge},
    engine, firewall, firewall_notices, firewall_swamp,
    public_http::{
        CommandAudit, PublicInput, operation_fingerprint_preserving_fractions,
        replay_operation_answer,
    },
};

const KIND_PUBLISH: &str = "tasks.publish";
const KIND_CHECK: &str = "tasks.check";
const COMMAND_PUBLISH: &str = "task:publish";
const COMMAND_CHECK: &str = "task:check";
const WORKFLOW_PUBLISH: &str = "operation-task-publish";
const WORKFLOW_CHECK: &str = "operation-task-check";
const WORKSPACE_ROOT: &str = "/srv/workspace";

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post("/v1/tasks/{task}/publish", publish);
        route.post("/v1/tasks/{task}/check", check);
    });
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct PublishPullRequest {
    pub title: String,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft: Option<bool>,
}

async fn publish(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(task): Path<String>,
    request: HttpRequest,
) -> Response {
    let request_id = activity_http::request_id(request.headers());
    let id = request_id.clone();
    laravel::task::spawn(async move {
        let uri = request.uri().clone();
        let mut audit = match CommandAudit::start(COMMAND_PUBLISH, &id, peer, &uri, &json!({}))
            .await
        {
            Ok(audit) => audit,
            Err(error) => return activity_http::gateway_response(COMMAND_PUBLISH, &id, Err(error)),
        };
        let headers = request.headers().clone();
        let body = match Bytes::from_request(request, &()).await {
            Ok(body) => body,
            Err(error) => {
                let mut response = error.into_response();
                let _ = audit
                    .finish_gateway(response.status().as_u16(), &Value::Null)
                    .await;
                if let Ok(value) = HeaderValue::from_str(&id) {
                    response.headers_mut().insert("x-orbit-request-id", value);
                }
                return response;
            }
        };
        let input = PublicInput::from_http(&headers, &uri, body);
        audit.record_input(&input.fields);
        let (status, body, _) = prepare_publish(peer, &task, &headers, &input.bytes, &id)
            .await
            .unwrap_or_else(|_| internal());
        if audit.finish_gateway(status.as_u16(), &body).await.is_err() {
            tracing::error!("Tasks publish Activity completion failed");
        }
        activity_http::respond(status, &id, body)
    })
    .await
    .unwrap_or_else(|_| {
        let (status, body, _) = internal();
        activity_http::respond(status, &request_id, body)
    })
}

async fn check(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(task): Path<String>,
    request: HttpRequest,
) -> Response {
    let request_id = activity_http::request_id(request.headers());
    let id = request_id.clone();
    laravel::task::spawn(async move {
        let uri = request.uri().clone();
        let mut audit = match CommandAudit::start(COMMAND_CHECK, &id, peer, &uri, &json!({})).await
        {
            Ok(audit) => audit,
            Err(error) => return activity_http::gateway_response(COMMAND_CHECK, &id, Err(error)),
        };
        let headers = request.headers().clone();
        let body = match Bytes::from_request(request, &()).await {
            Ok(body) => body,
            Err(error) => {
                let mut response = error.into_response();
                let _ = audit
                    .finish_gateway(response.status().as_u16(), &Value::Null)
                    .await;
                if let Ok(value) = HeaderValue::from_str(&id) {
                    response.headers_mut().insert("x-orbit-request-id", value);
                }
                return response;
            }
        };
        let input = PublicInput::from_http(&headers, &uri, body);
        audit.record_input(&input.fields);
        let (status, body, _) = prepare_check(peer, &task, &headers, &input, &id)
            .await
            .unwrap_or_else(|_| internal());
        if audit.finish_gateway(status.as_u16(), &body).await.is_err() {
            tracing::error!("Tasks check Activity completion failed");
        }
        activity_http::respond(status, &id, body)
    })
    .await
    .unwrap_or_else(|_| {
        let (status, body, _) = internal();
        activity_http::respond(status, &request_id, body)
    })
}

pub(super) async fn optional_replay(
    headers: &HeaderMap,
    kind: &str,
    tx: &mut AnyTransaction<'_>,
    fingerprint: impl FnOnce() -> String,
    request_id: &str,
) -> laravel::Result<Result<Option<Replay>, Answer>> {
    let replay = match Replay::from_headers(headers, false, fingerprint) {
        Ok(replay) => replay,
        Err(answer) => return Ok(Err(answer)),
    };
    if let Some(ref replay) = replay
        && let Some(answer) =
            replay_operation_answer(tx, kind, &replay.key, &replay.fingerprint, request_id).await?
    {
        return Ok(Err(answer));
    }
    Ok(Ok(replay))
}

/// Injects `"subtask": subtask_id` into a valid top-level JSON object that lacks it,
/// matching `OperationRequestFingerprint::make` for `tasks.check` and `tasks.copy_turn`.
pub(super) fn work_fingerprint(group: i64, subtask: i64, body: &[u8]) -> String {
    let injected = inject_subtask(body, subtask);
    let bytes = injected.as_deref().unwrap_or(body);
    operation_fingerprint_preserving_fractions(None, &format!(r#"{{"group":{group}}}"#), bytes)
}

fn inject_subtask(body: &[u8], subtask: i64) -> Option<Vec<u8>> {
    let parsed: Value = serde_json::from_slice(body).ok()?;
    let obj = parsed.as_object()?;
    if obj.contains_key("subtask") {
        return None;
    }
    let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    // Reject duplicate top-level keys just like PHP's TopLevelJsonObjectInspector.
    let mut map = super::super::database::create::object(body, &keys).ok()?;
    map.insert("subtask".to_owned(), json!(subtask));
    Some(crate::php_json::encode_preserving_fractions(&Value::Object(map)).into_bytes())
}

/// Resolves `RequireTaskLevel:work`: takes a child task directly, or a top-level task's
/// `type = 'work'` child row. Returns `(group_id, subtask_id)`.
pub(super) async fn qualify_work_task(
    tx: &mut AnyTransaction<'_>,
    caller: &NodeRow,
    task_id: i64,
) -> laravel::Result<Result<(i64, i64), Answer>> {
    let Some(parent) = tx
        .query("select parent_id from tasks where id = ? and type is not 'work'")
        .bind(task_id)
        .scalar::<Option<i64>>()
        .await?
    else {
        return Ok(Err(missing()));
    };
    if let Some(answer) = activity_http::gateway_access(caller).await? {
        return Ok(Err(answer));
    }
    if let Some(answer) = require_tasks_extension(tx).await? {
        return Ok(Err(answer));
    }
    if let Some(group_id) = parent {
        return Ok(Ok((group_id, task_id)));
    }
    if let Some(work_id) = tx
        .query("select id from tasks where parent_id = ? and type = 'work' order by id limit 1")
        .bind(task_id)
        .scalar::<i64>()
        .await?
    {
        return Ok(Ok((task_id, work_id)));
    }
    Ok(Err(error(
        StatusCode::CONFLICT,
        "task.level_invalid",
        "This action requires a child task.",
    )))
}

pub(super) async fn require_tasks_extension(
    tx: &mut AnyTransaction<'_>,
) -> laravel::Result<Option<Answer>> {
    let enabled = tx
        .query(
            "select 1 from settings where scope_type = 'gateway' and scope_id = 0
             and key = 'extension.tasks.enabled' and not is_secret and value = '1'",
        )
        .scalar::<i64>()
        .await?
        .is_some();
    if !enabled {
        return Ok(Some((
            StatusCode::CONFLICT,
            json!({"status":409, "error":{
                "code":"extension.disabled", "message":"The tasks extension is disabled.", "details":[]
            }}),
            Some("extension.disabled"),
        )));
    }
    Ok(None)
}

async fn qualify_parent(
    tx: &mut AnyTransaction<'_>,
    caller: &NodeRow,
    group: i64,
) -> laravel::Result<Option<Answer>> {
    let Some(parent) = tx
        .query("select parent_id from tasks where id = ? and type is not 'work'")
        .bind(group)
        .scalar::<Option<i64>>()
        .await?
    else {
        return Ok(Some(missing()));
    };
    if let Some(answer) = activity_http::gateway_access(caller).await? {
        return Ok(Some(answer));
    }
    if let Some(answer) = require_tasks_extension(tx).await? {
        return Ok(Some(answer));
    }
    Ok(parent.map(|_| {
        error(
            StatusCode::CONFLICT,
            "task.level_invalid",
            "This action requires a parent task.",
        )
    }))
}

async fn prepare_publish(
    peer: SocketAddr,
    task: &str,
    headers: &HeaderMap,
    body: &[u8],
    id: &str,
) -> laravel::Result<Answer> {
    let caller = match activity_http::active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    let Ok(group) = task.parse::<i64>() else {
        return Ok(missing());
    };
    if group < 1 || !task.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(missing());
    }
    let mut tx = gateway_db()?.begin().await?;
    if let Some(answer) = qualify_parent(&mut tx, &caller, group).await? {
        return Ok(answer);
    }
    let replay = match optional_replay(
        headers,
        KIND_PUBLISH,
        &mut tx,
        || {
            operation_fingerprint_preserving_fractions(
                None,
                &format!(r#"{{"group":{group}}}"#),
                body,
            )
        },
        id,
    )
    .await?
    {
        Ok(replay) => replay,
        Err(answer) => return Ok(answer),
    };
    tx.commit().await?;

    let (check, pull_request) = match parse_publish_body(body) {
        Ok(parsed) => parsed,
        Err(answer) => return Ok(answer),
    };

    Ok(credential_admission::task_deadline::send(
        headers,
        &Request {
            request_id: id.to_owned(),
            caller: caller.id,
            replay,
            operation: Operation::TaskPublish {
                group,
                check,
                pull_request,
            },
        },
    )
    .await
    .unwrap_or_else(|| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "tasks.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
        )
    }))
}

async fn prepare_check(
    peer: SocketAddr,
    task: &str,
    headers: &HeaderMap,
    input: &PublicInput,
    id: &str,
) -> laravel::Result<Answer> {
    let caller = match activity_http::active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    let Ok(task_id) = task.parse::<i64>() else {
        return Ok(missing());
    };
    if task_id < 1 || !task.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(missing());
    }
    let mut tx = gateway_db()?.begin().await?;
    let (group, subtask) = match qualify_work_task(&mut tx, &caller, task_id).await? {
        Ok(pair) => pair,
        Err(answer) => return Ok(answer),
    };
    let replay = match optional_replay(
        headers,
        KIND_CHECK,
        &mut tx,
        || work_fingerprint(group, subtask, &input.bytes),
        id,
    )
    .await?
    {
        Ok(replay) => replay,
        Err(answer) => return Ok(answer),
    };
    tx.commit().await?;

    if let Err(answer) = parse_check_body(&input.bytes) {
        return Ok(answer);
    }
    // StartTaskCheckRequest validates getContent(), then reads phase with Request::string.
    let Some(phase @ ("baseline" | "handoff")) = input.fields["phase"].as_str() else {
        return Ok(internal());
    };

    Ok(credential_admission::task_deadline::send(
        headers,
        &Request {
            request_id: id.to_owned(),
            caller: caller.id,
            replay,
            operation: Operation::TaskCheck {
                group,
                subtask,
                phase: phase.to_owned(),
            },
        },
    )
    .await
    .unwrap_or_else(|| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "tasks.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
        )
    }))
}

fn parse_publish_body(body: &[u8]) -> Result<(Option<i64>, Option<PublishPullRequest>), Answer> {
    let trimmed = body.trim_ascii();
    let raw = if trimmed.is_empty() { b"{}" } else { trimmed };
    let map = super::super::database::create::object(raw, &["check", "pull_request"]).map_err(
        |message| {
            activity_http::error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
                "The request data is invalid.",
                json!({"body": [message]}),
            )
        },
    )?;
    let mut errors = Map::new();
    let has_pr = map.contains_key("pull_request");
    let check = match map.get("check") {
        None | Some(Value::Null) => {
            if has_pr && !map.get("pull_request").is_some_and(Value::is_null) {
                errors.insert(
                    "check".into(),
                    json!(["The check field is required when pull request is present."]),
                );
            }
            None
        }
        Some(Value::Number(num)) => match num.as_i64() {
            Some(id) if id >= 1 => Some(id),
            Some(_) => {
                errors.insert(
                    "check".into(),
                    json!(["The check field must be at least 1."]),
                );
                None
            }
            None => {
                errors.insert(
                    "check".into(),
                    json!(["The check field must be an integer."]),
                );
                None
            }
        },
        Some(_) => {
            errors.insert(
                "check".into(),
                json!(["The check field must be an integer."]),
            );
            None
        }
    };
    let pull_request = match map.get("pull_request") {
        None => None,
        Some(Value::Null) => {
            errors.insert(
                "pull_request".into(),
                json!(["The pull request field is required."]),
            );
            None
        }
        Some(Value::Object(pr)) => {
            if pr.is_empty() {
                errors.insert(
                    "pull_request".into(),
                    json!(["The pull request field is required."]),
                );
                None
            } else {
                let unknown = pr
                    .keys()
                    .any(|k| !matches!(k.as_str(), "title" | "body" | "draft"));
                if unknown {
                    errors.insert(
                        "pull_request".into(),
                        json!(["The pull request field must only contain the following keys: title, body, draft."]),
                    );
                }
                let title = match pr.get("title") {
                    None | Some(Value::Null) => {
                        errors.insert(
                            "pull_request.title".into(),
                            json!(["The pull request.title field is required when pull request is present."]),
                        );
                        None
                    }
                    Some(Value::String(s)) if s.is_empty() => {
                        errors.insert(
                            "pull_request.title".into(),
                            json!(["The pull request.title field is required when pull request is present."]),
                        );
                        None
                    }
                    Some(Value::String(s)) if s.chars().count() > 256 => {
                        errors.insert(
                            "pull_request.title".into(),
                            json!(["The pull request.title field must not be greater than 256 characters."]),
                        );
                        None
                    }
                    Some(Value::String(s)) => Some(s.clone()),
                    Some(_) => {
                        errors.insert(
                            "pull_request.title".into(),
                            json!(["The pull request.title field must be a string."]),
                        );
                        None
                    }
                };
                let pr_body = match pr.get("body") {
                    None | Some(Value::Null) => {
                        errors.insert(
                            "pull_request.body".into(),
                            json!(["The pull request.body field is required when pull request is present."]),
                        );
                        None
                    }
                    Some(Value::String(s)) if s.is_empty() => {
                        errors.insert(
                            "pull_request.body".into(),
                            json!(["The pull request.body field is required when pull request is present."]),
                        );
                        None
                    }
                    Some(Value::String(s)) if s.chars().count() > 65536 => {
                        errors.insert(
                            "pull_request.body".into(),
                            json!(["The pull request.body field must not be greater than 65536 characters."]),
                        );
                        None
                    }
                    Some(Value::String(s)) => Some(s.clone()),
                    Some(_) => {
                        errors.insert(
                            "pull_request.body".into(),
                            json!(["The pull request.body field must be a string."]),
                        );
                        None
                    }
                };
                let draft = match pr.get("draft") {
                    None => None,
                    Some(Value::Bool(b)) => Some(*b),
                    Some(_) => {
                        errors.insert(
                            "pull_request.draft".into(),
                            json!(["The pull request.draft field must be true or false."]),
                        );
                        None
                    }
                };
                match (title, pr_body) {
                    (Some(title), Some(body)) => Some(PublishPullRequest { title, body, draft }),
                    _ => None,
                }
            }
        }
        Some(_) => {
            errors.insert(
                "pull_request".into(),
                json!(["The pull request field must be an array."]),
            );
            None
        }
    };
    if !errors.is_empty() {
        return Err(activity_http::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            Value::Object(errors),
        ));
    }
    Ok((check, pull_request))
}

fn parse_check_body(body: &[u8]) -> Result<String, Answer> {
    let trimmed = body.trim_ascii();
    let raw = if trimmed.is_empty() { b"{}" } else { trimmed };
    let map = super::super::database::create::object(raw, &["phase"]).map_err(|message| {
        activity_http::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            json!({"body": [message]}),
        )
    })?;
    let mut errors = Map::new();
    let phase = match map.get("phase") {
        None | Some(Value::Null) => {
            errors.insert("phase".into(), json!(["The phase field is required."]));
            None
        }
        Some(Value::String(s)) if s.is_empty() => {
            errors.insert("phase".into(), json!(["The phase field is required."]));
            None
        }
        Some(Value::String(s)) if matches!(s.as_str(), "baseline" | "handoff") => Some(s.clone()),
        Some(Value::String(_)) => {
            errors.insert("phase".into(), json!(["The selected phase is invalid."]));
            None
        }
        Some(_) => {
            errors.insert("phase".into(), json!(["The phase field must be a string."]));
            None
        }
    };
    if !errors.is_empty() {
        return Err(activity_http::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            Value::Object(errors),
        ));
    }
    Ok(phase.expect("validated phase"))
}

#[derive(laravel::db::FromRow)]
struct GroupPublishRow {
    id: i64,
    parent_id: Option<i64>,
    status: String,
    orchestration: String,
    pr_url: Option<String>,
    issue_number: Option<i64>,
    reviewer_agent_thread_id: Option<i64>,
    handoffs_gated: bool,
    repository_url: Option<String>,
    default_branch: Option<String>,
    review_and_merge: bool,
    source_access: String,
    merge_check: Option<String>,
    project_root: Option<String>,
}

#[derive(laravel::db::FromRow)]
pub(super) struct CopyWorkspaceRow {
    pub(super) instance_id: i64,
    pub(super) node_id: i64,
    pub(super) instance_status: String,
    pub(super) power_state: String,
    pub(super) branch: Option<String>,
    pub(super) starting_commit: Option<String>,
    pub(super) instance_root: Option<String>,
    pub(super) ssr_port: Option<i64>,
    pub(super) incus_project: String,
    pub(super) container_name: String,
    pub(super) clone_source_instance_id: Option<i64>,
}

#[derive(Clone, laravel::db::FromRow)]
pub(super) struct CandidateCheckRow {
    pub(super) id: i64,
    pub(super) task_id: i64,
    pub(super) kind: String,
    pub(super) status: String,
    pub(super) commit_sha: Option<String>,
    pub(super) head_after: Option<String>,
    pub(super) tree_after: Option<String>,
}

pub(super) async fn load_copy_workspace(
    tx: &mut AnyTransaction<'_>,
    group: i64,
) -> laravel::Result<Option<CopyWorkspaceRow>> {
    tx.query(
        r"select i.id as instance_id, i.node_id, i.status as instance_status, r.power_state,
                 i.branch, i.starting_commit, i.root as instance_root, i.ssr_port,
                 r.incus_project, r.container_name, r.clone_source_instance_id
          from tasks t
          join instances i on t.taskable_type in ('instance', 'App\Models\Instance')
              and i.id = t.taskable_id and i.task_workspace_owner_id = t.id and i.project_id = t.project_id
          join instance_runtimes r on r.instance_id = i.id and r.node_id = i.node_id
          where t.id = ?",
    )
    .bind(group)
    .select_one_as()
    .await
}

pub(super) fn handoff_check_name(
    review_and_merge: bool,
    source_access: &str,
    merge_check: Option<&str>,
) -> Option<String> {
    if !review_and_merge || source_access != "github_app" {
        return None;
    }
    merge_check
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(super) async fn eligible_check_owner(
    tx: &mut AnyTransaction<'_>,
    group_id: i64,
    review_and_merge: bool,
    source_access: &str,
    merge_check: Option<&str>,
    check: &CandidateCheckRow,
) -> laravel::Result<Option<(Value, Value)>> {
    if check.kind != "handoff" || check.status != "passed" {
        return Ok(None);
    }
    let (Some(commit), Some(head_after), Some(tree_after)) = (
        check.commit_sha.as_deref(),
        check.head_after.as_deref(),
        check.tree_after.as_deref(),
    ) else {
        return Ok(None);
    };
    #[derive(laravel::db::FromRow)]
    struct OwnerOp {
        status: String,
        input: Option<String>,
        result: Option<String>,
    }
    let Some(owner) = tx
        .query(
            "select status, input, result from operations
             where kind = 'tasks.check' and target_type = 'task_group' and target_id = ?
               and json_extract(input, '$.subtask') = ?
               and json_extract(input, '$.phase') = 'handoff'
               and json_extract(input, '$.check_id') = ?
             order by id limit 1",
        )
        .bind(group_id)
        .bind(check.task_id)
        .bind(check.id)
        .select_one_as::<OwnerOp>()
        .await?
    else {
        return Ok(None);
    };
    if owner.status != "succeeded" {
        return Ok(None);
    }
    let Some(result) = owner
        .result
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
    else {
        return Ok(None);
    };
    if result["outcome"].as_str() != Some("passed")
        || result["check_id"].as_i64() != Some(check.id)
        || result["commit"].as_str() != Some(commit)
        || result["head"].as_str() != Some(head_after)
        || result["tree"].as_str() != Some(tree_after)
    {
        return Ok(None);
    }
    let plan = result.get("ci").filter(|v| !v.is_null());
    let requires_ci = handoff_check_name(review_and_merge, source_access, merge_check).is_some()
        || plan.is_some();
    if requires_ci {
        let Some(ci) = plan.and_then(Value::as_object) else {
            return Ok(None);
        };
        if ci.get("state").and_then(Value::as_str) != Some("passed")
            || !ci.get("fault").is_none_or(Value::is_null)
            || ci.get("commit").and_then(Value::as_str) != Some(commit)
            || ci.get("branch").and_then(Value::as_str)
                != Some(format!("task-{group_id}-handoff").as_str())
            || !ci.get("check_name").is_some_and(Value::is_string)
        {
            return Ok(None);
        }
    }
    let input = owner
        .input
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or_else(|| json!({}));
    Ok(Some((input, result)))
}

async fn candidate_eligible(
    tx: &mut AnyTransaction<'_>,
    group: &GroupPublishRow,
    check: &CandidateCheckRow,
) -> laravel::Result<bool> {
    Ok(eligible_check_owner(
        tx,
        group.id,
        group.review_and_merge,
        &group.source_access,
        group.merge_check.as_deref(),
        check,
    )
    .await?
    .is_some())
}

#[derive(laravel::db::FromRow)]
struct ReviewerTurnInfo {
    id: i64,
    status: String,
    input: Option<String>,
    result: Option<String>,
}

async fn newest_reviewer_turn(
    tx: &mut AnyTransaction<'_>,
    group: &GroupPublishRow,
) -> laravel::Result<Option<ReviewerTurnInfo>> {
    let Some(thread_id) = group.reviewer_agent_thread_id else {
        return Ok(None);
    };
    tx.query(
        "select id, status, input, result from operations
         where kind = 'tasks.copy_turn' and target_type = 'task_group' and target_id = ?
           and (json_extract(result, '$.agent_id') = ? or json_extract(input, '$.thread_id') = ?)
         order by id desc limit 1",
    )
    .bind(group.id)
    .bind(thread_id)
    .bind(thread_id)
    .select_one_as()
    .await
}

async fn pr_text_for_check(
    tx: &mut AnyTransaction<'_>,
    group: &GroupPublishRow,
    check_id: i64,
) -> laravel::Result<Option<(String, String)>> {
    let Some(turn) = newest_reviewer_turn(tx, group).await? else {
        return Ok(None);
    };
    let row = tx
        .query("select pr_title, pr_body, pr_text_operation_id from task_checks where id = ?")
        .bind(check_id)
        .select_one_as::<(Option<String>, Option<String>, Option<i64>)>()
        .await?;
    let Some((Some(title), Some(body), op_id)) = row else {
        return Ok(None);
    };
    if op_id != Some(turn.id) {
        return Ok(None);
    }
    Ok(Some((title, body)))
}

async fn done_check(
    tx: &mut AnyTransaction<'_>,
    group: &GroupPublishRow,
    has_copy: bool,
    republish: bool,
) -> laravel::Result<Option<CandidateCheckRow>> {
    if group.parent_id.is_some()
        || group.orchestration != "external"
        || (group.pr_url.is_some() && !republish)
        || matches!(group.status.as_str(), "completed" | "failed" | "cancelled")
        || !has_copy
    {
        return Ok(None);
    }
    #[derive(laravel::db::FromRow)]
    struct Sub {
        id: i64,
        position: i64,
        status: String,
    }
    let subtasks = tx
        .query("select id, position, status from tasks where parent_id = ?")
        .bind(group.id)
        .select_as::<Sub>()
        .await?;
    if subtasks
        .iter()
        .any(|s| !matches!(s.status.as_str(), "completed" | "failed" | "cancelled"))
    {
        return Ok(None);
    }
    let Some(last) = subtasks
        .iter()
        .filter(|s| s.status == "completed")
        .max_by_key(|s| (s.position, s.id))
    else {
        return Ok(None);
    };
    let Some(newest) = tx
        .query(
            "select tc.id, tc.task_id, tc.kind, tc.status, tc.commit_sha, tc.head_after, tc.tree_after
             from task_checks tc join tasks t on t.id = tc.task_id
             where t.parent_id = ? and tc.kind = 'handoff'
             order by tc.id desc limit 1",
        )
        .bind(group.id)
        .select_one_as::<CandidateCheckRow>()
        .await?
    else {
        return Ok(None);
    };
    if newest.task_id != last.id || !candidate_eligible(tx, group, &newest).await? {
        return Ok(None);
    }
    let turn = newest_reviewer_turn(tx, group).await?;
    let reviewed = turn.as_ref().is_some_and(|t| {
        let inp: Value = t
            .input
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let res: Value = t
            .result
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        t.status == "succeeded"
            && inp["subtask"].as_i64() == Some(last.id)
            && inp["candidate"].as_str() == newest.commit_sha.as_deref()
            && res["state"].as_str() == Some("done")
            && res["ended"].as_bool() == Some(true)
    });
    if !reviewed
        && !super::task_pr_admission::has_carried_approval(
            tx,
            group.id,
            group.handoffs_gated,
            newest.id,
        )
        .await?
    {
        return Ok(None);
    }
    if super::task_sync_admission::unended_turn(tx, group.id)
        .await?
        .is_some()
    {
        return Ok(None);
    }
    let open = tx
        .query(
            "select 1 from operations
             where target_type = 'task_group' and target_id = ?
               and kind != 'tasks.cancel'
               and status not in ('succeeded', 'failed', 'cancelled', 'interrupted')
             limit 1",
        )
        .bind(group.id)
        .scalar::<i64>()
        .await?
        .is_some();
    if open {
        return Ok(None);
    }
    Ok(Some(newest))
}

fn append_closing_issue(issue: Option<i64>, body: &str) -> laravel::Result<String> {
    let Some(num) = issue else {
        return Ok(body.to_owned());
    };
    let pattern = format!(r"(?i)\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?)\b:?\s+#{num}(?!\d)");
    let re = pcre2::bytes::Regex::new(&pattern)?;
    if re.is_match(body.as_bytes())? {
        return Ok(body.to_owned());
    }
    Ok(format!("{}\n\nCloses #{num}", body.trim_end()))
}

async fn require_handoff_approval(
    tx: &mut AnyTransaction<'_>,
    group: &GroupPublishRow,
    subtask_id: i64,
    commit: Option<&str>,
) -> laravel::Result<Option<Answer>> {
    if !group.handoffs_gated {
        return Ok(None);
    }
    #[derive(laravel::db::FromRow)]
    struct HandoffRow {
        id: i64,
        operation_id: Option<i64>,
        rejected: bool,
        receipt: Option<String>,
    }
    let review = tx
        .query(
            "select id, operation_id, rejected, receipt from task_handoffs
             where task_id = ? and type = 'review' order by id desc limit 1",
        )
        .bind(subtask_id)
        .select_one_as::<HandoffRow>()
        .await?;
    if let Some(rev) = review {
        let reviewed = if let Some(op_id) = rev.operation_id {
            tx.query("select json_extract(input, '$.candidate') from operations where id = ?")
                .bind(op_id)
                .scalar::<String>()
                .await?
        } else {
            None
        };
        let verdict = rev
            .receipt
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v["verdict"].as_str().map(str::to_owned));
        let newer_delivery = tx
            .query(
                "select 1 from task_handoffs
                 where task_id = ? and type = 'delivery' and id > ? limit 1",
            )
            .bind(subtask_id)
            .bind(rev.id)
            .scalar::<i64>()
            .await?
            .is_some();
        if !rev.rejected
            && verdict.as_deref() == Some("approve")
            && (commit.is_none() || reviewed.as_deref() == commit)
            && !newer_delivery
        {
            return Ok(None);
        }
    }
    let carried = async {
        let check = match commit {
            Some(sha) => {
                tx.query(
                    "select id, commit_sha from task_checks
                     where task_id = ? and kind = 'handoff' and commit_sha = ?
                     order by id desc limit 1",
                )
                .bind(subtask_id)
                .bind(sha)
                .select_one_as::<(i64, Option<String>)>()
                .await?
            }
            None => {
                tx.query(
                    "select id, commit_sha from task_checks
                     where task_id = ? and kind = 'handoff'
                     order by id desc limit 1",
                )
                .bind(subtask_id)
                .select_one_as::<(i64, Option<String>)>()
                .await?
            }
        };
        let Some((check_id, Some(check_sha))) = check else {
            return Ok::<bool, laravel::Error>(false);
        };
        let delivery = tx
            .query(
                "select rejected, task_check_id from task_handoffs
                 where task_id = ? and type = 'delivery' order by id desc limit 1",
            )
            .bind(subtask_id)
            .select_one_as::<(bool, Option<i64>)>()
            .await?;
        let Some((false, Some(del_check_id))) = delivery else {
            return Ok(false);
        };
        let gated = tx
            .query("select commit_sha from task_checks where id = ?")
            .bind(del_check_id)
            .scalar::<String>()
            .await?;
        if gated.as_deref() != Some(check_sha.as_str()) {
            return Ok(false);
        }
        super::task_pr_admission::has_carried_approval(tx, group.id, group.handoffs_gated, check_id)
            .await
    }
    .await?;
    if carried {
        return Ok(None);
    }
    Ok(Some(error(
        StatusCode::CONFLICT,
        "tasks.handoff_required",
        "Publishing requires an accepted approving review of the subtask's latest delivery: a reviewer turn on its check comes first.",
    )))
}

fn resolve_environment_path(root: Option<&str>) -> Option<String> {
    let trimmed = root
        .map(|s| s.trim().trim_matches('/'))
        .filter(|s| !s.is_empty());
    let path = match trimmed {
        None => format!("{WORKSPACE_ROOT}/.env"),
        Some(sub) => {
            if sub
                .split('/')
                .any(|seg| seg.is_empty() || seg == "." || seg == "..")
            {
                return None;
            }
            format!("{WORKSPACE_ROOT}/{sub}/.env")
        }
    };
    path.strip_prefix(&format!("{WORKSPACE_ROOT}/"))
        .map(str::to_owned)
}

fn is_valid_commit(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) async fn commit_publish(
    id: &str,
    caller: i64,
    replay: Option<Replay>,
    group_id: i64,
    mut check_id: Option<i64>,
    mut pull_request: Option<PublishPullRequest>,
) -> laravel::Result<Answer> {
    let Some(_execution) = super::task_execution_lock::acquire(group_id, true).await? else {
        return Ok(error(
            StatusCode::CONFLICT,
            "tasks.workspace_waiting",
            "Another admitted task operation is still recording its result.",
        ));
    };
    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update tasks set id=id where 0")
        .statement()
        .await?;
    let Some(actor) = tx
        .query("select id, name from nodes where id = ? and status = 'active'")
        .bind(caller)
        .select_one_as::<NodeRow>()
        .await?
    else {
        return Ok(error(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "The caller is not an active WireGuard peer.",
        ));
    };
    if let Some(answer) = qualify_parent(&mut tx, &actor, group_id).await? {
        return Ok(answer);
    }
    if let Some(ref replay) = replay
        && let Some(answer) =
            replay_operation_answer(&mut tx, KIND_PUBLISH, &replay.key, &replay.fingerprint, id)
                .await?
    {
        return Ok(answer);
    }
    let Some(group) = tx
        .query(
            "select t.id, t.parent_id, t.status, t.orchestration, t.pr_url, t.issue_number,
                    t.reviewer_agent_thread_id, t.handoffs_gated,
                    p.repository_url, p.default_branch, p.review_and_merge, p.source_access,
                    p.merge_check, p.root as project_root
             from tasks t join projects p on p.id = t.project_id
             where t.id = ?",
        )
        .bind(group_id)
        .select_one_as::<GroupPublishRow>()
        .await?
    else {
        return Ok(missing());
    };
    let copy_opt = load_copy_workspace(&mut tx, group_id).await?;
    let mut done_check_id: Option<i64> = None;
    let mut withheld: Option<String> = None;

    if check_id.is_none() {
        if copy_opt.is_none() {
            return Ok(activity_http::error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
                "The request data is invalid.",
                json!({"check": ["The check field is required."]}),
            ));
        }
        let Some(done) = done_check(&mut tx, &group, true, true).await? else {
            return Ok(error(
                StatusCode::CONFLICT,
                "tasks.not_done",
                "The task group's work is not done: publish needs its done check, or name a check with --check.",
            ));
        };
        done_check_id = Some(done.id);
        check_id = Some(done.id);
        if let Some((title, body)) = pr_text_for_check(&mut tx, &group, done.id).await? {
            pull_request = Some(PublishPullRequest {
                title,
                body,
                draft: Some(false),
            });
        } else if group.pr_url.is_none() {
            return Ok(error(
                StatusCode::CONFLICT,
                "tasks.pr_text_missing",
                "The task group's work is done, but its reviewer sent no pull request text. A reviewer turn that approves the commit sends it.",
            ));
        }
    } else if copy_opt.is_some() {
        let named = check_id.unwrap_or(0);
        let done = done_check(&mut tx, &group, true, group.pr_url.is_some()).await?;
        if done.as_ref().is_some_and(|d| d.id == named) {
            done_check_id = Some(named);
        }
        if pull_request.is_none() && group.pr_url.is_none() {
            if let Some(ref d) = done {
                if d.id != named {
                    withheld = Some(format!(
                        "Check {named} is not the group's done check {}, so no pull request opened.",
                        d.id
                    ));
                } else if let Some((title, body)) = pr_text_for_check(&mut tx, &group, d.id).await?
                {
                    pull_request = Some(PublishPullRequest {
                        title,
                        body,
                        draft: Some(false),
                    });
                } else {
                    withheld = Some(format!(
                        "The reviewer sent no pull request text for check {named}, so no pull request opened."
                    ));
                }
            } else {
                withheld = Some("The group has no done check now, so no pull request opened: it opens when the reviewer approved this check, its subtask is completed and no other work of the group runs.".to_owned());
            }
        } else if pull_request.is_none()
            && let Some(ref d) = done
            && done_check_id.is_some()
            && let Some((title, body)) = pr_text_for_check(&mut tx, &group, d.id).await?
        {
            pull_request = Some(PublishPullRequest {
                title,
                body,
                draft: Some(false),
            });
        }
    }

    if let Some(ref mut pr) = pull_request {
        pr.body = append_closing_issue(group.issue_number, &pr.body)?;
    }

    let busy = tx
        .query(
            "select 1 from operations
             where target_type = 'task_group' and target_id = ?
               and kind != 'tasks.cancel'
               and status not in ('succeeded', 'failed', 'cancelled', 'interrupted')
             limit 1",
        )
        .bind(group_id)
        .scalar::<i64>()
        .await?
        .is_some();
    if busy {
        return Ok(error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "Another Task Operation owns this group.",
        ));
    }
    if matches!(group.status.as_str(), "completed" | "failed" | "cancelled") {
        return Ok(error(
            StatusCode::CONFLICT,
            "tasks.group_closed",
            "This task group has ended.",
        ));
    }
    let Some(copy) = copy_opt else {
        return Ok(error(
            StatusCode::CONFLICT,
            "tasks.no_workspace",
            "The group requires its task copy.",
        ));
    };
    if let Some(refusal) = super::task_sync_admission::unended_turn(&mut tx, group_id).await? {
        return Ok(refusal);
    }
    if let Some(refusal) = super::task_sync_admission::check_copy_readiness(
        &mut tx,
        copy.instance_id,
        &copy.instance_status,
        &copy.power_state,
    )
    .await?
    {
        return Ok(refusal);
    }
    let Some(start) = copy
        .starting_commit
        .as_deref()
        .filter(|c| is_valid_commit(c))
    else {
        return Ok(error(
            StatusCode::CONFLICT,
            "tasks.no_workspace",
            "The task copy has no recorded start commit.",
        ));
    };
    let Some(env_path) = resolve_environment_path(
        copy.instance_root
            .as_deref()
            .or(group.project_root.as_deref()),
    ) else {
        return Ok(error(
            StatusCode::CONFLICT,
            "tasks.no_workspace",
            "The task copy has no recorded start commit.",
        ));
    };
    let Some(copy_branch) = copy.branch.as_deref().filter(|b| !b.is_empty()) else {
        return Ok(error(
            StatusCode::CONFLICT,
            "tasks.no_workspace",
            "The task workspace Instance has no recorded branch.",
        ));
    };

    let target_check_id = check_id.unwrap_or(0);
    let check_row = tx
        .query(
            "select tc.id, tc.task_id, tc.kind, tc.status, tc.commit_sha, tc.head_after, tc.tree_after
             from task_checks tc join tasks t on t.id = tc.task_id
             where tc.id = ? and t.parent_id = ?",
        )
        .bind(target_check_id)
        .bind(group_id)
        .select_one_as::<CandidateCheckRow>()
        .await?;
    let Some(check_row) = check_row else {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "tasks.commit_not_checked",
            "Publish requires this group's passed handoff candidate and required CI.",
        ));
    };
    if !candidate_eligible(&mut tx, &group, &check_row).await? {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "tasks.commit_not_checked",
            "Publish requires this group's passed handoff candidate and required CI.",
        ));
    }
    if let Some(refusal) = require_handoff_approval(
        &mut tx,
        &group,
        check_row.task_id,
        check_row.commit_sha.as_deref(),
    )
    .await?
    {
        return Ok(refusal);
    }
    let repo = group
        .repository_url
        .as_deref()
        .map(project_merge::repository)
        .transpose()?
        .flatten();
    let base = group
        .default_branch
        .as_deref()
        .filter(|b| super::task_sync_admission::valid_branch(b));
    let (Some(repo), Some(base)) = (repo, base) else {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "tasks.publish_failed",
            "The Project requires a GitHub repository and valid default branch.",
        ));
    };
    let (owner, _) = repo.split_once('/').unwrap_or(("", ""));
    let ssh = match firewall_swamp::ssh_input(&mut tx, copy.node_id).await? {
        Ok(value) => value,
        Err(answer) => return Ok(answer),
    };

    let commit = check_row.commit_sha.as_deref().unwrap_or_default();
    let tree = check_row.tree_after.as_deref().unwrap_or_default();
    let branch = format!("task-{group_id}");
    let mut intent = json!({
        "check": target_check_id,
        "pull_request": pull_request,
        "group_id": group_id,
        "instance_id": copy.instance_id,
        "node_id": copy.node_id,
        "checkout_path": WORKSPACE_ROOT,
        "commit": commit,
        "tree": tree,
        "repository": repo,
        "base": base,
        "branch": branch,
        "remote": format!("https://github.com/{repo}.git"),
        "refspec": format!("{commit}:refs/heads/{branch}"),
        "object_format": if commit.len() == 64 { "sha256" } else { "sha1" },
        "pull_head": format!("{owner}:{branch}"),
        "ssh_execution": ssh,
        "execution_secrets": {
            "github_token": {"vault": "orbit-control-inputs", "key": format!("task-publish-token-{}", uuid::Uuid::new_v4())},
            "git_authorization": {"vault": "orbit-control-inputs", "key": format!("task-publish-token-{}", uuid::Uuid::new_v4())},
        },
        "workspace": {
            "runtime": {"project": copy.incus_project, "name": copy.container_name},
            "branch": copy_branch,
            "snapshot_id": uuid::Uuid::new_v4().to_string(),
            "start": start,
            "environment_path": env_path,
        },
    });
    if let Some(reason) = withheld {
        intent["pull_request_withheld"] = json!(reason);
    }
    if let Some(dc) = done_check_id {
        intent["done_check"] = json!(dc);
    }

    let now = engine::now();
    let lock_key = format!("task_group:{group_id}");
    let inserted = tx
        .query(
            "insert into operations
             (operation_version, kind, target_type, target_id, node_id, input, state, status,
              sequence, attempts, triggered_by, request_id, idempotency_key, idempotency_fingerprint,
              lock_key, created_at, updated_at)
             values (1, ?, 'task_group', ?, ?, ?, '[]', 'queued', 1, 0, ?, ?, ?, ?, ?, ?, ?)
             returning id",
        )
        .bind(KIND_PUBLISH)
        .bind(group_id)
        .bind(copy.node_id)
        .bind(intent.to_string())
        .bind(actor.name)
        .bind(id)
        .bind(replay.as_ref().map(|r| r.key.as_str()))
        .bind(replay.as_ref().map(|r| r.fingerprint.as_str()))
        .bind(&lock_key)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await;
    let operation = match inserted {
        Ok(Some(op)) => op,
        Err(reason) if reason.to_string().contains("operations.lock_key") => {
            return Ok(error(
                StatusCode::CONFLICT,
                "operation.target_busy",
                "Another Task Operation owns this group.",
            ));
        }
        Err(reason) => return Err(reason),
        Ok(None) => return Err(engine::fail("tasks.publish.operation_missing")),
    };
    firewall_swamp::start(&mut tx, operation, copy.node_id, Some(WORKFLOW_PUBLISH)).await?;
    if crate::broadcast_stage::enabled() {
        tx.query("update operations set state=json_set(state,'$.swamp_start.broadcast','rust') where id=?")
            .bind(operation)
            .statement()
            .await?;
    }
    tx.query(
        "update tasks set publish_refusal = null where id = ? and publish_refusal is not null",
    )
    .bind(group_id)
    .statement()
    .await?;
    firewall_notices::operation(&mut tx, operation, true, true).await?;
    let data = firewall::operation_data(&mut tx, operation, false).await?;
    crate::credential_admission::task_deadline::commit(tx).await?;
    Ok((
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": id}}),
        None,
    ))
}

#[derive(laravel::db::FromRow)]
struct SubtaskCheckRow {
    id: i64,
    position: i64,
    title: String,
    deliverables: Option<String>,
    subtask_start_commit: Option<String>,
    continuation_of_task_id: Option<i64>,
}

fn is_short_or_full_commit(value: &str) -> bool {
    (7..=64).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

async fn resolve_review_base(
    tx: &mut AnyTransaction<'_>,
    group_id: i64,
    subtask: &SubtaskCheckRow,
    starting_commit: Option<&str>,
) -> laravel::Result<String> {
    if let Some(recorded) = subtask
        .subtask_start_commit
        .as_deref()
        .filter(|s| is_short_or_full_commit(s))
    {
        return Ok(recorded.to_owned());
    }
    let mut visited = std::collections::HashSet::from([subtask.id]);
    let mut cursor = subtask.continuation_of_task_id;
    while let Some(source_id) = cursor {
        if !visited.insert(source_id) {
            break;
        }
        #[derive(laravel::db::FromRow)]
        struct ContRow {
            subtask_start_commit: Option<String>,
            continuation_of_task_id: Option<i64>,
        }
        let Some(src) = tx
            .query("select subtask_start_commit, continuation_of_task_id from tasks where id = ?")
            .bind(source_id)
            .select_one_as::<ContRow>()
            .await?
        else {
            break;
        };
        if let Some(c) = src
            .subtask_start_commit
            .as_deref()
            .filter(|s| is_short_or_full_commit(s))
        {
            return Ok(c.to_owned());
        }
        cursor = src.continuation_of_task_id;
    }
    let prev_approved = tx
        .query(
            "select tc.commit_sha from task_comments tc
             join tasks t on t.id = tc.task_id
             where t.parent_id = ?
               and (t.position < ? or (t.position = ? and t.id < ?))
               and tc.type = 'approved' and tc.commit_sha is not null
             order by tc.id desc limit 1",
        )
        .bind(group_id)
        .bind(subtask.position)
        .bind(subtask.position)
        .bind(subtask.id)
        .scalar::<String>()
        .await?;
    if let Some(commit) = prev_approved
        .as_deref()
        .filter(|s| is_short_or_full_commit(s))
    {
        return Ok(commit.to_owned());
    }
    Ok(starting_commit
        .filter(|s| is_short_or_full_commit(s))
        .unwrap_or_default()
        .to_owned())
}

fn sanitize_handoff_message(title: &str) -> laravel::Result<String> {
    let raw = format!("{title}\n\n");
    let re = pcre2::bytes::Regex::new(
        r"(?im)\[(?:skip ci|ci skip|no ci|skip actions|actions skip)\]|^[ \t]*skip-checks[ \t]*:[ \t]*true[ \t]*$",
    )?;
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut last = 0;
    for m in re.find_iter(bytes) {
        let m = m?;
        out.extend_from_slice(&bytes[last..m.start()]);
        last = m.end();
    }
    out.extend_from_slice(&bytes[last..]);
    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn deliverables_with_fails_on_base(raw: Option<&str>) -> Value {
    let items: Vec<Value> = raw
        .and_then(|s| serde_json::from_str::<Vec<Value>>(s).ok())
        .unwrap_or_default();
    let out: Vec<Value> = items
        .into_iter()
        .map(|item| {
            if let Value::Object(mut obj) = item {
                if obj.get("type").and_then(Value::as_str) == Some("command")
                    && !obj.contains_key("fails_on_base")
                {
                    obj.insert("fails_on_base".into(), Value::Bool(false));
                }
                Value::Object(obj)
            } else {
                item
            }
        })
        .collect();
    Value::Array(out)
}

async fn history_budget_seconds(tx: &mut AnyTransaction<'_>, kind: &str) -> laravel::Result<i64> {
    #[derive(laravel::db::FromRow)]
    struct DurRow {
        started_at: String,
        finished_at: String,
    }
    let rows = tx
        .query(
            "select started_at, finished_at from operations
             where kind = ? and status = 'succeeded'
               and started_at is not null
               and finished_at >= datetime('now', '-14 days')
               and finished_at <= datetime('now')
               and json_extract(state, '$.swamp_run_id') is not null",
        )
        .bind(kind)
        .select_as::<DurRow>()
        .await?;
    let mut longest: Option<i64> = None;
    for row in rows {
        let parse = |s: &str| {
            let iso = if s.contains('T') {
                s.to_owned()
            } else {
                format!("{}Z", s.replace(' ', "T"))
            };
            iso.parse::<laravel::time::Timestamp>().ok()
        };
        if let (Some(start), Some(end)) = (parse(&row.started_at), parse(&row.finished_at)) {
            let secs = end.as_second() - start.as_second();
            if secs >= 0 {
                longest = Some(longest.map_or(secs, |l| l.max(secs)));
            }
        }
    }
    Ok(match longest {
        None => 1800,
        Some(secs) => {
            let scaled = ((secs as f64) * 1.5 / 60.0).ceil() as i64 * 60;
            scaled.max(900)
        }
    })
}

pub(crate) async fn commit_check(
    id: &str,
    caller: i64,
    replay: Option<Replay>,
    group_id: i64,
    subtask_id: i64,
    phase: String,
) -> laravel::Result<Answer> {
    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update tasks set id=id where 0")
        .statement()
        .await?;
    let Some(actor) = tx
        .query("select id, name from nodes where id = ? and status = 'active'")
        .bind(caller)
        .select_one_as::<NodeRow>()
        .await?
    else {
        return Ok(error(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "The caller is not an active WireGuard peer.",
        ));
    };
    if let Some(answer) = activity_http::gateway_access(&actor).await? {
        return Ok(answer);
    }
    if let Some(answer) = require_tasks_extension(&mut tx).await? {
        return Ok(answer);
    }
    if let Some(ref replay) = replay
        && let Some(answer) =
            replay_operation_answer(&mut tx, KIND_CHECK, &replay.key, &replay.fingerprint, id)
                .await?
    {
        return Ok(answer);
    }
    #[derive(laravel::db::FromRow)]
    struct GroupCheckRow {
        status: String,
        handoffs_gated: bool,
        repository_url: Option<String>,
        default_branch: Option<String>,
        review_and_merge: bool,
        source_access: String,
        merge_check: Option<String>,
        task_check: Option<String>,
    }
    let Some(group) = tx
        .query(
            "select t.status, t.handoffs_gated, p.repository_url, p.default_branch,
                    p.review_and_merge, p.source_access, p.merge_check, p.task_check
             from tasks t join projects p on p.id = t.project_id
             where t.id = ? and t.parent_id is null",
        )
        .bind(group_id)
        .select_one_as::<GroupCheckRow>()
        .await?
    else {
        return Ok(missing());
    };
    if matches!(group.status.as_str(), "completed" | "failed" | "cancelled") {
        return Ok(error(
            StatusCode::CONFLICT,
            "tasks.group_closed",
            "This task group has ended.",
        ));
    }
    let Some(copy) = load_copy_workspace(&mut tx, group_id).await? else {
        return Ok(error(
            StatusCode::CONFLICT,
            "tasks.no_workspace",
            "The group requires its task copy.",
        ));
    };
    let Some(subtask) = tx
        .query(
            "select id, position, title, deliverables, subtask_start_commit, continuation_of_task_id
             from tasks where id = ? and parent_id = ?",
        )
        .bind(subtask_id)
        .bind(group_id)
        .select_one_as::<SubtaskCheckRow>()
        .await?
    else {
        return Ok(missing());
    };
    let current = tx
        .query(
            "select id from tasks
             where parent_id = ? and status not in ('completed', 'failed', 'cancelled')
             order by position asc, id asc limit 1",
        )
        .bind(group_id)
        .scalar::<i64>()
        .await?;
    if current != Some(subtask.id) {
        return Ok(error(
            StatusCode::CONFLICT,
            "tasks.subtask_not_current",
            "Only the current open subtask can run.",
        ));
    }
    if phase == "baseline" {
        let impl_started = tx
            .query("select 1 from tasks where parent_id = ? and implementer_agent_thread_id is not null limit 1")
            .bind(group_id)
            .scalar::<i64>()
            .await?
            .is_some()
            || tx
                .query(
                    "select 1 from agent_threads
                     where task_group_id = ? and role = 'implementer' and external_id not like 'pending:%'
                     limit 1",
                )
                .bind(group_id)
                .scalar::<i64>()
                .await?
                .is_some();
        if impl_started {
            return Ok(error(
                StatusCode::CONFLICT,
                "tasks.baseline_done",
                "An implementer has already started in this task group.",
            ));
        }
    }
    let ci = if phase == "handoff" {
        handoff_check_name(
            group.review_and_merge,
            &group.source_access,
            group.merge_check.as_deref(),
        )
    } else {
        None
    };
    if let Some(refusal) = super::task_sync_admission::check_copy_readiness(
        &mut tx,
        copy.instance_id,
        &copy.instance_status,
        &copy.power_state,
    )
    .await?
    {
        return Ok(refusal);
    }
    if let Some(refusal) = super::task_sync_admission::unended_turn(&mut tx, group_id).await? {
        return Ok(refusal);
    }
    if ci.is_some() {
        return Ok(error(
            StatusCode::CONFLICT,
            "tasks.instance_hosted_check_unavailable",
            "A container task workspace cannot run a hosted handoff check yet.",
        ));
    }
    let Some(copy_branch) = copy.branch.as_deref().filter(|b| !b.is_empty()) else {
        return Ok(error(
            StatusCode::CONFLICT,
            "tasks.no_workspace",
            "The task workspace Instance has no recorded branch.",
        ));
    };
    let repo = group
        .repository_url
        .as_deref()
        .map(project_merge::repository)
        .transpose()?
        .flatten();
    let ssh = match firewall_swamp::ssh_input(&mut tx, copy.node_id).await? {
        Ok(value) => value,
        Err(answer) => return Ok(answer),
    };
    let copy_base = if phase == "handoff" {
        if let (Some(repo_name), Some(default_branch)) = (
            repo.as_deref(),
            group
                .default_branch
                .as_deref()
                .filter(|b| super::task_sync_admission::valid_branch(b)),
        ) {
            let Some(start) = copy
                .starting_commit
                .as_deref()
                .filter(|c| is_valid_commit(c))
            else {
                return Ok(error(
                    StatusCode::CONFLICT,
                    "tasks.no_workspace",
                    "The task copy has no recorded start commit.",
                ));
            };
            let source_exists = if let Some(src_id) = copy.clone_source_instance_id {
                tx.query("select 1 from instances where id = ?")
                    .bind(src_id)
                    .scalar::<i64>()
                    .await?
                    .is_some()
                    .then_some(src_id)
            } else {
                None
            };
            let mirror = |id: i64| format!("/var/lib/orbit/instance-repositories/{id}.git");
            Some(json!({
                "repository": format!("https://github.com/{repo_name}.git"),
                "default_branch": default_branch,
                "start": start,
                "mirror": mirror(copy.instance_id),
                "source_mirror": source_exists.map(mirror).unwrap_or_default(),
                "git_authorization": {
                    "vault": "orbit-control-inputs",
                    "key": format!("task-sync-token-{}", uuid::Uuid::new_v4()),
                },
            }))
        } else {
            None
        }
    } else {
        None
    };

    let now = engine::now();
    let admitted_at = laravel::time::Timestamp::now().to_string();
    let check_id = tx
        .query(
            "insert into task_checks
             (task_id, kind, status, pid, process_started, head_before, tree_before, started_at, created_at, updated_at)
             values (?, ?, 'running', 0, '', '', '', ?, ?, ?)
             returning id",
        )
        .bind(subtask.id)
        .bind(&phase)
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| engine::fail("tasks.check.row_missing"))?;

    let review_base =
        resolve_review_base(&mut tx, group_id, &subtask, copy.starting_commit.as_deref()).await?;
    let message = sanitize_handoff_message(&subtask.title)?;
    let budget = history_budget_seconds(&mut tx, KIND_CHECK).await?;
    let command = group
        .task_check
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut intent = json!({
        "subtask": subtask.id,
        "phase": phase,
        "group_id": group_id,
        "instance_id": copy.instance_id,
        "node_id": copy.node_id,
        "checkout_path": WORKSPACE_ROOT,
        "ssr_port": copy.ssr_port,
        "check_id": check_id,
        "command": command,
        "setup": [],
        "deliverables": if phase == "handoff" { deliverables_with_fails_on_base(subtask.deliverables.as_deref()) } else { json!([]) },
        "base": review_base,
        "message": message,
        "repository": repo,
        "check_name": ci,
        "branch": format!("task-{group_id}-handoff"),
        "handoff_gate": phase == "handoff" && group.handoffs_gated,
        "ssh_execution": ssh,
        "execution_secrets": [],
        "admitted_at": admitted_at,
        "run_budget_seconds": budget,
        "workspace": {
            "runtime": {"project": copy.incus_project, "name": copy.container_name},
            "branch": copy_branch,
            "snapshot_id": uuid::Uuid::new_v4().to_string(),
        },
    });
    if let Some(cb) = copy_base {
        intent["copy_base"] = cb;
    }

    let operation = tx
        .query(
            "insert into operations
             (operation_version, kind, target_type, target_id, node_id, input, state, status,
              sequence, attempts, triggered_by, request_id, idempotency_key, idempotency_fingerprint,
              created_at, updated_at)
             values (1, ?, 'task_group', ?, ?, ?, '[]', 'queued', 1, 0, ?, ?, ?, ?, ?, ?)
             returning id",
        )
        .bind(KIND_CHECK)
        .bind(group_id)
        .bind(copy.node_id)
        .bind(intent.to_string())
        .bind(actor.name)
        .bind(id)
        .bind(replay.as_ref().map(|r| r.key.as_str()))
        .bind(replay.as_ref().map(|r| r.fingerprint.as_str()))
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| engine::fail("tasks.check.operation_missing"))?;
    firewall_swamp::start(&mut tx, operation, copy.node_id, Some(WORKFLOW_CHECK)).await?;
    if crate::broadcast_stage::enabled() {
        tx.query("update operations set state=json_set(state,'$.swamp_start.broadcast','rust') where id=?")
            .bind(operation)
            .statement()
            .await?;
        tx.query(
            "insert into rust_broadcast_outbox (event, channel, snapshot)
             select 'task_group.updated', 'orbit',
                    json_array(id, status, lines_added, lines_deleted, line_diff)
             from tasks where id = ?",
        )
        .bind(group_id)
        .statement()
        .await?;
    }
    firewall_notices::operation(&mut tx, operation, true, true).await?;
    let data = firewall::operation_data(&mut tx, operation, false).await?;
    crate::credential_admission::task_deadline::commit(tx).await?;
    Ok((
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": id}}),
        None,
    ))
}

fn error(status: StatusCode, code: &'static str, message: &str) -> Answer {
    activity_http::error(status, code, message, json!({}))
}

fn internal() -> Answer {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "gateway.unhandled",
        "The gateway could not complete the request.",
    )
}

fn missing() -> Answer {
    error(StatusCode::NOT_FOUND, "http.404", "Resource not found.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_publish_and_check_bodies_and_closing_issue() {
        assert_eq!(parse_publish_body(b"{}").expect("empty"), (None, None));
        let (check, pr) = parse_publish_body(
            br#"{"check":9,"pull_request":{"title":"Fix","body":"Details","draft":true}}"#,
        )
        .expect("valid publish");
        assert_eq!(check, Some(9));
        assert_eq!(
            pr,
            Some(PublishPullRequest {
                title: "Fix".into(),
                body: "Details".into(),
                draft: Some(true)
            })
        );
        assert_eq!(
            parse_publish_body(br#"{"pull_request":{"title":"Fix","body":"Details"}}"#)
                .unwrap_err()
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            parse_check_body(br#"{"phase":"handoff"}"#).expect("handoff"),
            "handoff"
        );
        assert_eq!(
            parse_check_body(br#"{"phase":"bogus"}"#).unwrap_err().0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            append_closing_issue(Some(42), "Summary").unwrap(),
            "Summary\n\nCloses #42"
        );
        assert_eq!(
            append_closing_issue(Some(42), "Fixes #42 already").unwrap(),
            "Fixes #42 already"
        );
        assert_eq!(
            sanitize_handoff_message("Build [skip ci] widget").unwrap(),
            "Build  widget\n\n"
        );
    }

    #[test]
    fn work_fingerprint_injects_subtask_like_php() {
        let with_implicit = work_fingerprint(10, 25, br#"{"phase":"baseline"}"#);
        let with_explicit = work_fingerprint(10, 25, br#"{"phase":"baseline","subtask":25}"#);
        assert_eq!(with_implicit, with_explicit);
    }
}
