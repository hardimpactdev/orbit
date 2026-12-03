//! Public admission and worker commit for task pull request and dependency merge routes:
//! - `POST /api/v1/tasks/{task}/dependency-merge` (`tasks.dependency_merge`)
//! - `POST /api/v1/tasks/{task}/pr-ready` (`tasks.pr_ready`)
//! - `POST /api/v1/tasks/{task}/pr-merge` (`tasks.pr_merge`)

use std::{collections::HashSet, net::SocketAddr};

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
use serde_json::{Map, Value, json};

use crate::{
    activity_http::{self, Answer, NodeRow, gateway_db},
    credential_admission::{
        self, Operation, Replay, Request,
        project_merge::{
            self, API, ReadRepository, app_client, check_state, github_response, send,
        },
    },
    engine, firewall, firewall_notices, firewall_swamp,
    public_http::{
        CommandAudit, PublicInput, operation_fingerprint_preserving_fractions,
        replay_operation_answer, required_idempotency_key,
    },
};

const KIND_DEPENDENCY_MERGE: &str = "tasks.dependency_merge";
const KIND_PR_READY: &str = "tasks.pr_ready";
const KIND_PR_MERGE: &str = "tasks.pr_merge";

const COMMAND_DEPENDENCY_MERGE: &str = "task:dependency-merge";
const COMMAND_PR_READY: &str = "task:pr-ready";
const COMMAND_PR_MERGE: &str = "task:pr-merge";

const WORKFLOW_DEPENDENCY_MERGE: &str = "operation-dependency-merge";
const WORKFLOW_DEPENDENCY_MERGE_READ: &str = "operation-dependency-merge-read";
const WORKFLOW_DEPENDENCY_MERGE_READ_ID: &str = "4822e726-4db4-4247-a400-97d45ab3f3cc";
const WORKFLOW_PR_READY: &str = "operation-task-pr-ready";
const WORKFLOW_PR_MERGE: &str = "operation-task-pr-merge";

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post("/v1/tasks/{task}/dependency-merge", dependency_merge);
        route.post("/v1/tasks/{task}/pr-ready", pr_ready);
        route.post("/v1/tasks/{task}/pr-merge", pr_merge);
    });
}

#[derive(Clone, Copy)]
enum RouteKind {
    DependencyMerge,
    PrReady,
    PrMerge,
}

impl RouteKind {
    fn command(self) -> &'static str {
        match self {
            Self::DependencyMerge => COMMAND_DEPENDENCY_MERGE,
            Self::PrReady => COMMAND_PR_READY,
            Self::PrMerge => COMMAND_PR_MERGE,
        }
    }

    fn fingerprint_command(self) -> &'static str {
        match self {
            Self::DependencyMerge => "tasks:dependency-merge",
            Self::PrReady => "tasks:pr-ready",
            Self::PrMerge => "tasks:pr-merge",
        }
    }

    fn operation_kind(self) -> &'static str {
        match self {
            Self::DependencyMerge => KIND_DEPENDENCY_MERGE,
            Self::PrReady => KIND_PR_READY,
            Self::PrMerge => KIND_PR_MERGE,
        }
    }
}

async fn dependency_merge(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(task): Path<String>,
    request: HttpRequest,
) -> Response {
    handle_public(RouteKind::DependencyMerge, peer, task, request).await
}

async fn pr_ready(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(task): Path<String>,
    request: HttpRequest,
) -> Response {
    handle_public(RouteKind::PrReady, peer, task, request).await
}

async fn pr_merge(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(task): Path<String>,
    request: HttpRequest,
) -> Response {
    handle_public(RouteKind::PrMerge, peer, task, request).await
}

async fn handle_public(
    route: RouteKind,
    peer: SocketAddr,
    task: String,
    request: HttpRequest,
) -> Response {
    let command = route.command();
    let request_id = activity_http::request_id(request.headers());
    let id = request_id.clone();
    laravel::task::spawn(async move {
        let uri = request.uri().clone();
        let mut audit = match CommandAudit::start(command, &id, peer, &uri, &json!({})).await {
            Ok(audit) => audit,
            Err(error) => return activity_http::gateway_response(command, &id, Err(error)),
        };
        let headers = request.headers().clone();
        let body = match Bytes::from_request(request, &()).await {
            Ok(body) => body,
            Err(error) => {
                let mut response = error.into_response();
                if audit
                    .finish_gateway(response.status().as_u16(), &Value::Null)
                    .await
                    .is_err()
                {
                    tracing::error!(command, "Task PR Activity completion failed");
                }
                if let Ok(value) = HeaderValue::from_str(&id) {
                    response.headers_mut().insert("x-orbit-request-id", value);
                }
                return response;
            }
        };
        let input = PublicInput::from_http(&headers, &uri, body);
        audit.record_input(&input.fields);
        let (status, body, _) = prepare(route, peer, &task, &headers, &input, &id)
            .await
            .unwrap_or_else(|_| internal());
        if audit.finish_gateway(status.as_u16(), &body).await.is_err() {
            tracing::error!(command, "Task PR Activity completion failed");
        }
        activity_http::respond(status, &id, body)
    })
    .await
    .unwrap_or_else(|_| {
        let (status, body, _) = internal();
        activity_http::respond(status, &request_id, body)
    })
}

async fn prepare(
    route: RouteKind,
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
    let Ok(group) = task.parse::<i64>() else {
        return Ok(missing());
    };
    if group < 1 || !task.bytes().all(|byte| byte.is_ascii_digit()) {
        return Ok(missing());
    }
    let mut tx = gateway_db()?.begin().await?;
    if let Some(answer) = qualify(&mut tx, &caller, group).await? {
        return Ok(answer);
    }
    let key = match required_idempotency_key(headers) {
        Ok(key) => key,
        Err(answer) => return Ok(answer),
    };
    let fingerprint = operation_fingerprint_preserving_fractions(
        Some((caller.id, route.fingerprint_command())),
        &format!(r#"{{"group":{group}}}"#),
        &input.bytes,
    );
    if let Some(answer) =
        replay_operation_answer(&mut tx, route.operation_kind(), key, &fingerprint, id).await?
    {
        return Ok(answer);
    }
    tx.commit().await?;

    // The Form Requests inspect raw JSON. The controllers then use Laravel's
    // input bag (JSON or form fields first, then the query) for the action.
    let head_sha = || {
        input.fields["head_sha"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    let operation = match route {
        RouteKind::DependencyMerge => {
            if !is_services_peer(caller.id) {
                return Ok(error(
                    StatusCode::FORBIDDEN,
                    "dependency_merge.forbidden",
                    "Services peer required.",
                ));
            }
            if let Err(answer) = parse_dependency_merge(&input.bytes) {
                return Ok(answer);
            }
            let publish = &input.fields["publish_operation_id"];
            let publish_operation_id = publish
                .as_i64()
                .or_else(|| publish.as_str().and_then(|id| id.parse().ok()))
                .unwrap_or_default();
            Operation::TaskDependencyMerge {
                group,
                publish_operation_id,
                head_sha: head_sha(),
            }
        }
        RouteKind::PrReady => {
            if let Err(answer) = parse_pr_ready(&input.bytes) {
                return Ok(answer);
            }
            let mode = input.fields["mode"].as_str().unwrap_or_default().to_owned();
            Operation::TaskPrReady {
                group,
                head_sha: head_sha(),
                mode,
            }
        }
        RouteKind::PrMerge => {
            if let Err(answer) = parse_pr_merge(&input.bytes) {
                return Ok(answer);
            }
            Operation::TaskPrMerge {
                group,
                head_sha: head_sha(),
            }
        }
    };

    Ok(credential_admission::task_deadline::send(
        headers,
        &Request {
            request_id: id.to_owned(),
            caller: caller.id,
            replay: Some(Replay {
                key: key.to_owned(),
                fingerprint,
            }),
            operation,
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

fn is_services_peer(caller_id: i64) -> bool {
    std::env::var("ORBIT_DEPENDENCY_DETECTION_SERVICES_NODE_ID")
        .ok()
        .filter(|value| !value.is_empty())
        .is_some_and(|configured| configured == caller_id.to_string())
}

fn parse_object(body: &[u8], allowed: &[&str]) -> Result<Map<String, Value>, Answer> {
    let trimmed = body.trim_ascii();
    let raw = if trimmed.is_empty() { b"{}" } else { trimmed };
    let map = super::super::database::create::object(raw, allowed).map_err(|message| {
        activity_http::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            json!({"body": [message]}),
        )
    })?;
    Ok(map)
}

fn is_sha1(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn validate_head_sha(map: &Map<String, Value>, errors: &mut Map<String, Value>) -> Option<String> {
    match map.get("head_sha") {
        None | Some(Value::Null) => {
            errors.insert(
                "head_sha".into(),
                json!(["The head sha field is required."]),
            );
            None
        }
        Some(Value::String(value)) if value.is_empty() => {
            errors.insert(
                "head_sha".into(),
                json!(["The head sha field is required."]),
            );
            None
        }
        Some(Value::String(value)) if is_sha1(value) => Some(value.clone()),
        Some(Value::String(_)) => {
            errors.insert(
                "head_sha".into(),
                json!(["The head sha field format is invalid."]),
            );
            None
        }
        Some(_) => {
            errors.insert(
                "head_sha".into(),
                json!(["The head sha field must be a string."]),
            );
            None
        }
    }
}

fn parse_dependency_merge(body: &[u8]) -> Result<(i64, String), Answer> {
    let map = parse_object(body, &["publish_operation_id", "head_sha"])?;
    let mut errors = Map::new();
    let publish_id = match map.get("publish_operation_id") {
        None | Some(Value::Null) => {
            errors.insert(
                "publish_operation_id".into(),
                json!(["The publish operation id field is required."]),
            );
            None
        }
        Some(Value::Number(num)) => match num.as_i64() {
            Some(id) if id >= 1 => Some(id),
            Some(_) => {
                errors.insert(
                    "publish_operation_id".into(),
                    json!(["The publish operation id field must be at least 1."]),
                );
                None
            }
            None => {
                errors.insert(
                    "publish_operation_id".into(),
                    json!(["The publish operation id field must be an integer."]),
                );
                None
            }
        },
        Some(_) => {
            errors.insert(
                "publish_operation_id".into(),
                json!(["The publish operation id field must be an integer."]),
            );
            None
        }
    };
    let head = validate_head_sha(&map, &mut errors);
    if !errors.is_empty() {
        return Err(activity_http::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            Value::Object(errors),
        ));
    }
    Ok((
        publish_id.expect("validated publish_operation_id"),
        head.expect("validated head_sha"),
    ))
}

fn parse_pr_ready(body: &[u8]) -> Result<(String, String), Answer> {
    let map = parse_object(body, &["head_sha", "mode"])?;
    let mut errors = Map::new();
    let head = validate_head_sha(&map, &mut errors);
    let mode = match map.get("mode") {
        None | Some(Value::Null) => {
            errors.insert("mode".into(), json!(["The mode field is required."]));
            None
        }
        Some(Value::String(value)) if value.is_empty() => {
            errors.insert("mode".into(), json!(["The mode field is required."]));
            None
        }
        Some(Value::String(value)) if matches!(value.as_str(), "manual" | "automatic") => {
            Some(value.clone())
        }
        Some(Value::String(_)) => {
            errors.insert("mode".into(), json!(["The selected mode is invalid."]));
            None
        }
        Some(_) => {
            errors.insert("mode".into(), json!(["The mode field must be a string."]));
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
    Ok((
        head.expect("validated head_sha"),
        mode.expect("validated mode"),
    ))
}

fn parse_pr_merge(body: &[u8]) -> Result<String, Answer> {
    let map = parse_object(body, &["head_sha"])?;
    let mut errors = Map::new();
    let head = validate_head_sha(&map, &mut errors);
    if !errors.is_empty() {
        return Err(activity_http::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            Value::Object(errors),
        ));
    }
    Ok(head.expect("validated head_sha"))
}

async fn qualify(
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
    Ok(parent.map(|_| {
        error(
            StatusCode::CONFLICT,
            "task.level_invalid",
            "This action requires a parent task.",
        )
    }))
}

#[derive(laravel::db::FromRow)]
struct GroupRow {
    id: i64,
    parent_id: Option<i64>,
    project_id: i64,
    status: String,
    orchestration: String,
    brief: Option<String>,
    assistance_requested: bool,
    created_by_node_id: Option<i64>,
    pr_url: Option<String>,
    watched_pr_url: Option<String>,
    watched_pr_number: Option<i64>,
    handoffs_gated: bool,
    repository_url: Option<String>,
    default_branch: Option<String>,
    merge_check: Option<String>,
    project_type: String,
}

async fn load_group(tx: &mut AnyTransaction<'_>, group: i64) -> laravel::Result<Option<GroupRow>> {
    tx.query(
        "select t.id, t.parent_id, t.project_id, t.status, t.orchestration, t.brief,
                t.assistance_requested, t.created_by_node_id, t.pr_url, t.watched_pr_url,
                t.watched_pr_number, t.handoffs_gated,
                p.repository_url, p.default_branch, p.merge_check, p.type as project_type
         from tasks t join projects p on p.id = t.project_id
         where t.id = ?",
    )
    .bind(group)
    .select_one_as()
    .await
}

async fn group_has_copy_workspace(
    tx: &mut AnyTransaction<'_>,
    group: i64,
) -> laravel::Result<bool> {
    let exists = tx
        .query(
            r"select 1 from tasks t
              join instances i on t.taskable_type in ('instance', 'App\Models\Instance')
                  and i.id = t.taskable_id and i.task_workspace_owner_id = t.id and i.project_id = t.project_id
              join instance_runtimes r on r.instance_id = i.id and r.node_id = i.node_id
              where t.id = ? limit 1",
        )
        .bind(group)
        .scalar::<i64>()
        .await?
        .is_some();
    Ok(exists)
}

async fn group_is_copy_group(tx: &mut AnyTransaction<'_>, group: i64) -> laravel::Result<bool> {
    if group_has_copy_workspace(tx, group).await? {
        return Ok(true);
    }
    let published = tx
        .query(
            "select 1 from operations
             where kind = 'tasks.publish' and target_type = 'task_group' and target_id = ?
               and json_extract(input, '$.workspace') is not null
             limit 1",
        )
        .bind(group)
        .scalar::<i64>()
        .await?
        .is_some();
    Ok(published)
}

async fn copy_published_pr(
    tx: &mut AnyTransaction<'_>,
    repository: &str,
    number: i64,
) -> laravel::Result<bool> {
    let rows = tx
        .query(
            "select input from operations
             where kind = 'tasks.publish' and target_type = 'task_group'
               and json_extract(input, '$.workspace') is not null
               and status = 'succeeded'
               and json_extract(result, '$.pull_request_number') = ?",
        )
        .bind(number)
        .select_as::<(Option<String>,)>()
        .await?;
    for (raw,) in rows {
        let Some(raw) = raw else { continue };
        let Ok(input) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if input["repository"]
            .as_str()
            .is_some_and(|named| named.eq_ignore_ascii_case(repository))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn refuse_copy_group(
    tx: &mut AnyTransaction<'_>,
    group: &GroupRow,
) -> laravel::Result<Option<Answer>> {
    if group_is_copy_group(tx, group.id).await? {
        return Ok(Some(copy_pr_no_merge()));
    }
    if let (Some(number), Some(origin)) = (group.watched_pr_number, group.repository_url.as_deref())
        && let Some(repo) = project_merge::repository(origin)?
        && copy_published_pr(tx, &repo, number).await?
    {
        return Ok(Some(copy_pr_no_merge()));
    }
    Ok(None)
}

async fn refuse_copy_branch(
    tx: &mut AnyTransaction<'_>,
    project_id: i64,
    repository: Option<&str>,
    head_ref: Option<&str>,
) -> laravel::Result<Option<Answer>> {
    let Some(head_ref) = head_ref else {
        return Ok(None);
    };
    if let Some(rest) = head_ref.strip_prefix("task-")
        && !rest.is_empty()
        && !rest.starts_with('0')
        && rest.bytes().all(|b| b.is_ascii_digit())
        && let Ok(other_id) = rest.parse::<i64>()
        && let Some(other) = load_group(tx, other_id).await?
        && other.parent_id.is_none()
    {
        let other_repo = other
            .repository_url
            .as_deref()
            .map(project_merge::repository)
            .transpose()?
            .flatten();
        let same_repo = other.project_id == project_id
            || (repository.is_some()
                && other_repo
                    .as_deref()
                    .is_some_and(|r| r.eq_ignore_ascii_case(repository.unwrap_or_default())));
        if same_repo && group_is_copy_group(tx, other.id).await? {
            return Ok(Some(copy_pr_no_merge()));
        }
    }
    let Some(repository) = repository else {
        return Ok(None);
    };
    let rows = tx
        .query(
            "select input from operations
             where kind = 'tasks.publish' and target_type = 'task_group'
               and json_extract(input, '$.workspace') is not null
               and json_extract(input, '$.branch') = ?",
        )
        .bind(head_ref)
        .select_as::<(Option<String>,)>()
        .await?;
    for (raw,) in rows {
        let Some(raw) = raw else { continue };
        let Ok(input) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if input["repository"]
            .as_str()
            .is_some_and(|named| named.eq_ignore_ascii_case(repository))
        {
            return Ok(Some(copy_pr_no_merge()));
        }
    }
    Ok(None)
}

fn copy_pr_no_merge() -> Answer {
    error(
        StatusCode::CONFLICT,
        "tasks.copy_pr_no_merge",
        "Orbit does not merge the pull request of a task copy; a person merges it on GitHub.",
    )
}

async fn has_open_group_operation(
    tx: &mut AnyTransaction<'_>,
    group: i64,
) -> laravel::Result<bool> {
    let exists = tx
        .query(
            "select 1 from operations
             where target_type = 'task_group' and target_id = ?
               and kind != 'tasks.cancel'
               and status not in ('succeeded', 'failed', 'cancelled', 'interrupted')
             limit 1",
        )
        .bind(group)
        .scalar::<i64>()
        .await?
        .is_some();
    Ok(exists)
}

async fn swamp_node_id(tx: &mut AnyTransaction<'_>) -> laravel::Result<Result<i64, Answer>> {
    let node = tx
        .query(
            "select node_id from node_roles
             where role = 'swamp' and status in ('active', 'provisioning')
             order by id limit 1",
        )
        .scalar::<i64>()
        .await?;
    Ok(node.ok_or_else(|| {
        error(
            StatusCode::CONFLICT,
            "swamp.node_missing",
            "No Node holds the swamp role.",
        )
    }))
}

fn engine_kind_enabled(kind: &str) -> bool {
    std::env::var("ORBIT_ENGINE_KINDS")
        .unwrap_or_default()
        .split(',')
        .any(|item| item.trim() == kind)
}

fn controlled_ready_repository(repository: &str) -> bool {
    std::env::var("ORBIT_RUST_TASKS_PR_READY_REPOSITORIES")
        .unwrap_or_default()
        .split(',')
        .any(|item| item.trim() == repository)
}

fn configured_reviewer() -> Result<String, Answer> {
    let reviewer = match std::env::var("ORBIT_TASK_PR_REVIEWER") {
        Ok(value) => value,
        Err(_) => "nckrtl".to_owned(),
    };
    if reviewer.is_empty() {
        return Err(error(
            StatusCode::CONFLICT,
            "tasks_pr.reviewer_missing",
            "The Gateway has no reviewer for task pull requests.",
        ));
    }
    Ok(reviewer)
}

fn dependency_merge_policy(project_id: i64) -> Option<Value> {
    let raw = std::env::var("ORBIT_DEPENDENCY_MERGE_PROJECTS_JSON").ok()?;
    let parsed = serde_json::from_str::<Value>(&raw).ok()?;
    parsed.get(project_id.to_string()).cloned()
}

fn dep_merge_refusal(code: &'static str) -> Answer {
    error(
        StatusCode::CONFLICT,
        code,
        "Dependency merge requires an enabled Project and its owned batch publication.",
    )
}

fn valid_smoke_workflow(path: &str) -> bool {
    let Some(rest) = path.strip_prefix(".github/workflows/") else {
        return false;
    };
    let Some(stem) = rest
        .strip_suffix(".yml")
        .or_else(|| rest.strip_suffix(".yaml"))
    else {
        return false;
    };
    !stem.is_empty()
        && stem
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn has_batch_schedule_marker(brief: &str) -> bool {
    brief.lines().any(|line| {
        line.strip_prefix("Swamp schedule: batch-")
            .is_some_and(|hex| {
                hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            })
    })
}

#[derive(laravel::db::FromRow)]
struct ChildRow {
    id: i64,
    status: String,
    assistance_requested: bool,
    deliverables: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct PublishOpRow {
    status: String,
    input: Option<String>,
    result: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct HandoffCheckRow {
    kind: String,
    status: String,
    commit_sha: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct ProdInstanceRow {
    id: i64,
    node_id: i64,
    status: String,
    node_status: String,
}

async fn instance_is_production_with_public_route(
    tx: &mut AnyTransaction<'_>,
    project_id: i64,
    instance_id: i64,
) -> laravel::Result<bool> {
    if instance_id <= 0 {
        return Ok(false);
    }
    let Some(inst) = tx
        .query(
            "select i.id, i.node_id, i.status, n.status as node_status
             from instances i join nodes n on n.id = i.node_id
             where i.id = ? and i.project_id = ?",
        )
        .bind(instance_id)
        .bind(project_id)
        .select_one_as::<ProdInstanceRow>()
        .await?
    else {
        return Ok(false);
    };
    if inst.status != "active" || inst.node_status != "active" {
        return Ok(false);
    }
    let roles = tx
        .query("select role from node_roles where node_id = ? and status = 'active'")
        .bind(inst.node_id)
        .select_as::<(String,)>()
        .await?;
    let has_prod = roles.iter().any(|(r,)| r == "app_prod");
    let has_dev = roles.iter().any(|(r,)| r == "app_dev");
    if !has_prod || has_dev {
        return Ok(false);
    }
    let has_route = tx
        .query(
            "select 1 from route_targets rt
             join routes r on r.id = rt.route_id
             where rt.instance_id = ? and r.kind = 'app' and r.status = 'active'
               and r.publication = 'public' and r.project_id = ?
             limit 1",
        )
        .bind(inst.id)
        .bind(project_id)
        .scalar::<i64>()
        .await?
        .is_some();
    Ok(has_route)
}

pub(crate) async fn commit_dependency_merge(
    id: &str,
    caller: i64,
    replay: Option<Replay>,
    group_id: i64,
    publish_operation_id: i64,
    head_sha: String,
) -> laravel::Result<Answer> {
    let Some(replay) = replay else {
        return Ok(internal());
    };
    if !is_services_peer(caller) {
        return Ok(error(
            StatusCode::FORBIDDEN,
            "dependency_merge.forbidden",
            "Services peer required.",
        ));
    }
    let Some(_execution) = super::task_execution_lock::acquire(group_id, true).await? else {
        return Ok(error(
            StatusCode::CONFLICT,
            "tasks.workspace_waiting",
            "Another admitted task operation is still recording its result.",
        ));
    };

    // Read-only pre-check (including Swamp provider workflow availability if configured).
    let (intent, swamp_node, actor_name) = {
        let mut tx = gateway_db()?.begin().await?;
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
        if let Some(answer) = qualify(&mut tx, &actor, group_id).await? {
            return Ok(answer);
        }
        if let Some(answer) = replay_operation_answer(
            &mut tx,
            KIND_DEPENDENCY_MERGE,
            &replay.key,
            &replay.fingerprint,
            id,
        )
        .await?
        {
            return Ok(answer);
        }
        if has_open_group_operation(&mut tx, group_id).await? {
            return Ok(error(
                StatusCode::CONFLICT,
                "operation.target_busy",
                "Another Task Operation owns this group.",
            ));
        }
        let Some(group) = load_group(&mut tx, group_id).await? else {
            return Ok(missing());
        };
        if let Some(refusal) = refuse_copy_group(&mut tx, &group).await? {
            return Ok(refusal);
        }
        let Some(policy) = dependency_merge_policy(group.project_id)
            .filter(|policy| policy["enabled"].as_bool() == Some(true))
        else {
            return Ok(dep_merge_refusal("dependency_merge.disabled"));
        };
        let Some(smoke_workflow) = policy["smoke_workflow"]
            .as_str()
            .filter(|wf| valid_smoke_workflow(wf))
            .map(str::to_owned)
        else {
            return Ok(dep_merge_refusal("dependency_merge.smoke_missing"));
        };
        let Some(default_branch) = group
            .default_branch
            .as_deref()
            .filter(|b| !b.is_empty())
            .map(str::to_owned)
        else {
            return Ok(dep_merge_refusal("dependency_merge.default_branch_changed"));
        };
        if !matches!(group.project_type.as_str(), "laravel-app" | "symfony-app") {
            return Ok(dep_merge_refusal("dependency_merge.app_required"));
        }
        let instance_id = policy["instance_id"].as_i64().unwrap_or(0);
        if !instance_is_production_with_public_route(&mut tx, group.project_id, instance_id).await?
        {
            return Ok(dep_merge_refusal("dependency_merge.host_required"));
        }
        let children = tx
            .query("select id, status, assistance_requested, deliverables from tasks where parent_id = ? order by id")
            .bind(group.id)
            .select_as::<ChildRow>()
            .await?;
        if group.parent_id.is_some()
            || group.orchestration != "external"
            || matches!(group.status.as_str(), "completed" | "cancelled" | "failed")
            || group.assistance_requested
            || children.len() != 1
        {
            return Ok(dep_merge_refusal("dependency_merge.lineage_invalid"));
        }
        let child = &children[0];
        let services_env = std::env::var("ORBIT_DEPENDENCY_DETECTION_SERVICES_NODE_ID").ok();
        let deliverables_ok = child
            .deliverables
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Vec<Value>>(raw).ok())
            .is_some_and(|items| {
                items
                    .iter()
                    .any(|item| item["id"] == "package" && item["type"] == "review")
            });
        let created_by_services = services_env
            .as_deref()
            .filter(|s| !s.is_empty())
            .is_some_and(|svc| {
                group
                    .created_by_node_id
                    .is_some_and(|cid| cid.to_string() == svc)
            });
        if !created_by_services
            || child.assistance_requested
            || matches!(child.status.as_str(), "failed" | "cancelled")
            || !deliverables_ok
            || !group
                .brief
                .as_deref()
                .is_some_and(has_batch_schedule_marker)
        {
            return Ok(dep_merge_refusal("dependency_merge.batch_required"));
        }
        let publish = tx
            .query(
                "select status, input, result from operations
                 where id = ? and kind = 'tasks.publish' and target_type = 'task_group' and target_id = ?",
            )
            .bind(publish_operation_id)
            .bind(group.id)
            .select_one_as::<PublishOpRow>()
            .await?;
        let repo = group
            .repository_url
            .as_deref()
            .map(project_merge::repository)
            .transpose()?
            .flatten();
        let pub_input: Value = publish
            .as_ref()
            .and_then(|p| p.input.as_deref())
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| json!({}));
        let pub_result: Value = publish
            .as_ref()
            .and_then(|p| p.result.as_deref())
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| json!({}));
        let check_id = pub_input["check"].as_i64().unwrap_or(0);
        let check = if check_id > 0 {
            tx.query(
                "select kind, status, commit_sha from task_checks where id = ? and task_id = ?",
            )
            .bind(check_id)
            .bind(child.id)
            .select_one_as::<HandoffCheckRow>()
            .await?
        } else {
            None
        };
        let pr_number = pub_result["pull_request_number"].as_i64().unwrap_or(0);
        let pr_url = pub_result["pull_request_url"].as_str();
        let expected_url = repo
            .as_deref()
            .map(|r| format!("https://github.com/{r}/pull/{pr_number}"));
        let valid_pub = repo.is_some()
            && publish.as_ref().is_some_and(|p| p.status == "succeeded")
            && check.as_ref().is_some_and(|c| {
                c.kind == "handoff"
                    && c.status == "passed"
                    && c.commit_sha.as_deref() == Some(head_sha.as_str())
            })
            && pub_result["commit"].as_str() == Some(head_sha.as_str())
            && pub_result["branch"].as_str() == Some(format!("task-{}", group.id).as_str())
            && pr_number > 0
            && pr_url.is_some()
            && pr_url == expected_url.as_deref()
            && group.pr_url.as_deref() == expected_url.as_deref()
            && group.watched_pr_url.as_deref() == expected_url.as_deref()
            && group.watched_pr_number == Some(pr_number);
        if !valid_pub {
            return Ok(dep_merge_refusal("dependency_merge.publication_invalid"));
        }
        let swamp_node = match swamp_node_id(&mut tx).await? {
            Ok(node) => node,
            Err(answer) => return Ok(answer),
        };
        let intent = json!({
            "project_id": group.project_id,
            "group_id": group.id,
            "publish_operation_id": publish_operation_id,
            "repository": repo.unwrap_or_default(),
            "default_branch": default_branch,
            "smoke_workflow": smoke_workflow,
            "pr_number": pr_number,
            "head_sha": head_sha,
            "node_id": swamp_node,
            "execution_secrets": {
                "write_token": {"vault": "orbit-control-inputs", "key": format!("dependency-merge-write-{}", uuid::Uuid::new_v4())},
                "read_token": {"vault": "orbit-control-inputs", "key": format!("dependency-merge-read-{}", uuid::Uuid::new_v4())},
            },
        });
        crate::credential_admission::task_deadline::commit(tx).await?;
        (intent, swamp_node, actor.name)
    };

    let provider = engine_kind_enabled(KIND_DEPENDENCY_MERGE)
        && crate::swamp_schedule::has_workflow(
            WORKFLOW_DEPENDENCY_MERGE_READ_ID,
            WORKFLOW_DEPENDENCY_MERGE_READ,
        )
        .await;

    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update tasks set id=id where 0")
        .statement()
        .await?;
    if let Some(answer) = replay_operation_answer(
        &mut tx,
        KIND_DEPENDENCY_MERGE,
        &replay.key,
        &replay.fingerprint,
        id,
    )
    .await?
    {
        return Ok(answer);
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
        .bind(KIND_DEPENDENCY_MERGE)
        .bind(group_id)
        .bind(swamp_node)
        .bind(intent.to_string())
        .bind(&actor_name)
        .bind(id)
        .bind(&replay.key)
        .bind(&replay.fingerprint)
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
        Ok(None) => return Err(engine::fail("tasks.dependency_merge.operation_missing")),
    };
    let workflow = if provider {
        WORKFLOW_DEPENDENCY_MERGE_READ
    } else {
        WORKFLOW_DEPENDENCY_MERGE
    };
    firewall_swamp::start(&mut tx, operation, swamp_node, Some(workflow)).await?;
    if provider {
        tx.query("update operations set state=json_set(state,'$.dependency_merge_read_provider',json('true')) where id=?")
            .bind(operation)
            .statement()
            .await?;
    }
    if crate::broadcast_stage::enabled() {
        tx.query("update operations set state=json_set(state,'$.swamp_start.broadcast','rust') where id=?")
            .bind(operation)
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

struct PullEvidence {
    repository: String,
    number: i64,
    draft: bool,
    from_fork: bool,
    base_ref: String,
    head_ref: Option<String>,
    author_login: Option<String>,
}

fn github_unreadable() -> Answer {
    error(
        StatusCode::BAD_GATEWAY,
        "tasks_pr.github_unreadable",
        "The Gateway could not read the pull request from GitHub.",
    )
}

fn pull_request_number_matches(repository: &str, url: &str, number: i64) -> bool {
    let expected = format!("https://github.com/{repository}/pull/{number}");
    let trimmed = url.trim_end_matches('/');
    trimmed.eq_ignore_ascii_case(&expected)
}

async fn read_pr_evidence(
    group: &GroupRow,
    head: &str,
) -> laravel::Result<Result<(PullEvidence, reqwest::Client, String, i64), Answer>> {
    let repository = group
        .repository_url
        .as_deref()
        .map(project_merge::repository)
        .transpose()?
        .flatten();
    let (Some(repository), Some(number), Some(url)) = (
        repository,
        group.watched_pr_number.filter(|n| *n >= 1),
        group.watched_pr_url.as_deref(),
    ) else {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "tasks_pr.no_pull_request",
            "The group needs a published pull request.",
        )));
    };
    if group.parent_id.is_some()
        || group.orchestration != "external"
        || !pull_request_number_matches(&repository, url, number)
    {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "tasks_pr.no_pull_request",
            "The group needs a published pull request.",
        )));
    }
    let Some((client, jwt)) = app_client().await? else {
        return Ok(Err(github_unreadable()));
    };
    let Some(repo) = ReadRepository::open(&client, API, &jwt, &repository).await else {
        return Ok(Err(github_unreadable()));
    };
    let Some(pr_token) = repo.grant("pull_requests").await else {
        return Ok(Err(github_unreadable()));
    };
    let Some(pull) = send(
        client.get(format!("{}/pulls/{number}", repo.base)),
        &pr_token,
    )
    .await
    else {
        return Ok(Err(github_unreadable()));
    };
    if pull["merged"] == true || pull["state"].as_str() != Some("open") {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "tasks_pr.no_pull_request",
            "The pull request is not open.",
        )));
    }
    if pull["head"]["sha"].as_str() != Some(head) {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "tasks_pr.head_moved",
            "The pull request head is not the admitted head.",
        )));
    }
    let merge_check = group
        .merge_check
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(check_name) = merge_check else {
        return Ok(Err(activity_http::error(
            StatusCode::CONFLICT,
            "tasks_pr.checks_not_passed",
            "The Project merge check did not pass on this head.",
            json!({"state": "not_configured"}),
        )));
    };
    let Some(check_token) = repo.grant("checks").await else {
        return Ok(Err(activity_http::error(
            StatusCode::CONFLICT,
            "tasks_pr.checks_not_passed",
            "The Project merge check did not pass on this head.",
            json!({"state": "unreadable"}),
        )));
    };
    let mut runs = Vec::new();
    let mut total = None;
    let mut count = 0_u64;
    for page in 1..=10 {
        let req = client
            .get(format!("{}/commits/{head}/check-runs", repo.base))
            .query(&[
                ("per_page", "100"),
                ("page", &page.to_string()),
                ("check_name", check_name),
            ]);
        let Some(reply) = send(req, &check_token).await else {
            return Ok(Err(github_unreadable()));
        };
        let Some(expected) = reply["total_count"].as_u64() else {
            return Ok(Err(github_unreadable()));
        };
        let Some(rows) = reply["check_runs"].as_array() else {
            return Ok(Err(github_unreadable()));
        };
        if total.is_some_and(|t| t != expected) {
            return Ok(Err(github_unreadable()));
        }
        total = Some(expected);
        count += rows.len() as u64;
        if count > expected || (count < expected && rows.is_empty()) {
            return Ok(Err(github_unreadable()));
        }
        runs.extend(
            rows.iter()
                .filter(|row| row["name"].as_str() == Some(check_name))
                .cloned(),
        );
        if count == expected {
            break;
        }
    }
    if total != Some(count) {
        return Ok(Err(github_unreadable()));
    }
    let state = check_state(&runs, head);
    if state != "passed" {
        return Ok(Err(activity_http::error(
            StatusCode::CONFLICT,
            "tasks_pr.checks_not_passed",
            "The Project merge check did not pass on this head.",
            json!({"state": state}),
        )));
    }
    let head_repo = pull["head"]["repo"]["full_name"].as_str();
    let base_repo = pull["base"]["repo"]["full_name"].as_str();
    let from_fork = match (head_repo, base_repo) {
        (Some(h), Some(b)) => !h.eq_ignore_ascii_case(b),
        _ => true,
    };
    let evidence = PullEvidence {
        repository,
        number,
        draft: pull["draft"].as_bool() == Some(true),
        from_fork,
        base_ref: pull["base"]["ref"].as_str().unwrap_or_default().to_owned(),
        head_ref: pull["head"]["ref"].as_str().map(str::to_owned),
        author_login: pull["user"]["login"].as_str().map(str::to_owned),
    };
    Ok(Ok((evidence, client, jwt, number)))
}

struct ReviewRecord {
    id: i64,
    reviewer: String,
    state: String,
    commit_id: Option<String>,
    submitted_at: Option<String>,
}

async fn read_github_reviews(
    client: &reqwest::Client,
    jwt: &str,
    repository: &str,
    number: i64,
) -> Option<Vec<ReviewRecord>> {
    let repo = ReadRepository::open(client, API, jwt, repository).await?;
    let token = repo.grant("pull_requests").await?;
    let path = format!("/repos/{repository}/pulls/{number}/reviews");
    let mut records = Vec::new();
    let mut seen = HashSet::new();
    let mut last_page: Option<usize> = None;
    for page in 1..=10 {
        let url = format!("{API}{path}?per_page=100&page={page}");
        let response = github_response(client.get(url), &token).await?;
        if response.status() != StatusCode::OK {
            return None;
        }
        let link_header = response
            .headers()
            .get("link")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let text = response.text().await.ok()?;
        if !text.trim_start().starts_with('[') {
            return None;
        }
        let rows: Vec<Value> = serde_json::from_str(&text).ok()?;
        if rows.len() > 100 || (page > 1 && rows.is_empty()) {
            return None;
        }
        for row in &rows {
            let id = row["id"].as_i64().filter(|id| *id > 0)?;
            if !seen.insert(id) {
                return None;
            }
            let state = row["state"].as_str()?.to_owned();
            let reviewer = row["user"]["login"].as_str().unwrap_or_default().to_owned();
            let commit_id = row["commit_id"].as_str().map(str::to_owned);
            let submitted_at = row["submitted_at"].as_str().map(str::to_owned);
            records.push(ReviewRecord {
                id,
                reviewer,
                state,
                commit_id,
                submitted_at,
            });
        }
        let links = parse_link_header(&link_header)?;
        if let Some(last) = links.last {
            if last_page.is_some_and(|prev| prev != last) {
                return None;
            }
            last_page = Some(last);
        }
        if links.prev.is_some_and(|p| p != page - 1)
            || links.first.is_some_and(|f| f != 1)
            || last_page.is_some_and(|l| l < page)
            || last_page.is_some_and(|l| l > page && links.next.is_none())
            || (last_page == Some(page) && links.next.is_some())
        {
            return None;
        }
        let Some(next) = links.next else {
            return Some(records);
        };
        if next != page + 1 || rows.is_empty() || page == 10 {
            return None;
        }
    }
    None
}

#[derive(Default)]
struct PageLinks {
    next: Option<usize>,
    prev: Option<usize>,
    first: Option<usize>,
    last: Option<usize>,
}

fn parse_link_header(header: &str) -> Option<PageLinks> {
    let mut links = PageLinks::default();
    if header.trim().is_empty() {
        return Some(links);
    }
    for part in header.split(',') {
        let part = part.trim();
        let (url_part, rel_part) = part.split_once(';')?;
        let url_str = url_part.trim().strip_prefix('<')?.strip_suffix('>')?;
        let rel = rel_part.trim().strip_prefix("rel=\"")?.strip_suffix('"')?;
        let parsed = reqwest::Url::parse(url_str).ok()?;
        if parsed.scheme() != "https" || parsed.host_str() != Some("api.github.com") {
            return None;
        }
        let page = parsed
            .query_pairs()
            .find(|(k, _)| k == "page")
            .and_then(|(_, v)| v.parse::<usize>().ok())
            .filter(|n| *n >= 1)?;
        match rel {
            "next" if links.next.is_none() => links.next = Some(page),
            "prev" if links.prev.is_none() => links.prev = Some(page),
            "first" if links.first.is_none() => links.first = Some(page),
            "last" if links.last.is_none() => links.last = Some(page),
            _ => return None,
        }
    }
    Some(links)
}

fn manual_gate(reviews: &[ReviewRecord], head: &str, reviewer: &str) -> &'static str {
    let mut decisions: Vec<&ReviewRecord> = reviews
        .iter()
        .filter(|r| {
            r.reviewer.eq_ignore_ascii_case(reviewer)
                && r.submitted_at.is_some()
                && matches!(
                    r.state.as_str(),
                    "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED"
                )
        })
        .collect();
    decisions
        .sort_by(|a, b| (a.submitted_at.as_deref(), a.id).cmp(&(b.submitted_at.as_deref(), b.id)));
    let Some(latest) = decisions.last() else {
        return "waiting";
    };
    match latest.state.as_str() {
        "APPROVED" => {
            if latest.commit_id.as_deref() == Some(head) {
                "approved"
            } else {
                "head_moved"
            }
        }
        "CHANGES_REQUESTED" => "changes_requested",
        _ => "waiting",
    }
}

#[derive(Clone, laravel::db::FromRow)]
struct CheckRow {
    id: i64,
    task_id: i64,
    kind: String,
    status: String,
    commit_sha: Option<String>,
    merge_facts: Option<String>,
    review_receipt_operation_id: Option<i64>,
    review_receipt: Option<String>,
    approval_carried_from_check_id: Option<i64>,
    pr_text_operation_id: Option<i64>,
}

fn check_patch_id(check: &CheckRow) -> Option<String> {
    let raw = check.merge_facts.as_deref()?;
    let val: Value = serde_json::from_str(raw).ok()?;
    val["patch_id"].as_str().map(str::to_owned)
}

fn check_clean_merge(check: &CheckRow) -> Option<(String, String)> {
    if check.status != "passed" {
        return None;
    }
    let commit = check.commit_sha.as_deref()?;
    let raw = check.merge_facts.as_deref()?;
    let facts: Value = serde_json::from_str(raw).ok()?;
    let listed = facts["parents"].as_array()?;
    let parents: Vec<&str> = listed.iter().filter_map(Value::as_str).collect();
    let held: Vec<&str> = facts["default_parents"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let patch = facts["patch_id"].as_str()?;
    if listed.len() != 2
        || parents.len() != 2
        || facts["git_merge"].as_bool() != Some(true)
        || facts["tree_changed"].as_bool() != Some(false)
    {
        return None;
    }
    let outside: Vec<&str> = parents.into_iter().filter(|p| !held.contains(p)).collect();
    if outside.len() == 1 && outside[0] != commit {
        Some((outside[0].to_owned(), patch.to_owned()))
    } else {
        None
    }
}

#[derive(laravel::db::FromRow)]
struct ReviewerTurnRow {
    id: i64,
    status: String,
    input: Option<String>,
    result: Option<String>,
}

async fn carried_approval_commits(
    tx: &mut AnyTransaction<'_>,
    group: &GroupRow,
    head: &str,
) -> laravel::Result<Vec<String>> {
    let Some(check) = tx
        .query(
            "select tc.id, tc.task_id, tc.kind, tc.status, tc.commit_sha, tc.merge_facts,
                    tc.review_receipt_operation_id, tc.review_receipt,
                    tc.approval_carried_from_check_id, tc.pr_text_operation_id
             from task_checks tc join tasks t on t.id = tc.task_id
             where t.parent_id = ? and tc.kind = 'handoff' and tc.commit_sha = ?
             order by tc.id desc limit 1",
        )
        .bind(group.id)
        .bind(head)
        .select_one_as::<CheckRow>()
        .await?
    else {
        return Ok(Vec::new());
    };
    carried_approval_for_check(tx, group.id, group.handoffs_gated, &check).await
}

pub(super) async fn has_carried_approval(
    tx: &mut AnyTransaction<'_>,
    group_id: i64,
    handoffs_gated: bool,
    check_id: i64,
) -> laravel::Result<bool> {
    let Some(check) = load_approval_check(tx, check_id).await? else {
        return Ok(false);
    };
    Ok(
        !carried_approval_for_check(tx, group_id, handoffs_gated, &check)
            .await?
            .is_empty(),
    )
}

/// TaskWorkReview reads the chain without recording a carry or copying PR text.
pub(super) async fn recorded_approval_valid(
    tx: &mut AnyTransaction<'_>,
    group_id: i64,
    handoffs_gated: bool,
    check_id: i64,
) -> laravel::Result<bool> {
    let Some(check) = load_approval_check(tx, check_id).await? else {
        return Ok(false);
    };
    Ok(resolve_approval(tx, group_id, handoffs_gated, &check)
        .await?
        .is_some())
}

async fn load_approval_check(
    tx: &mut AnyTransaction<'_>,
    check_id: i64,
) -> laravel::Result<Option<CheckRow>> {
    tx.query(
        "select id, task_id, kind, status, commit_sha, merge_facts,
                review_receipt_operation_id, review_receipt, approval_carried_from_check_id, pr_text_operation_id
         from task_checks where id = ?",
    ).bind(check_id).select_one_as::<CheckRow>().await
}

async fn resolve_approval(
    tx: &mut AnyTransaction<'_>,
    group_id: i64,
    handoffs_gated: bool,
    check: &CheckRow,
) -> laravel::Result<Option<(Vec<CheckRow>, ReviewerTurnRow)>> {
    let has_final_review = tx
        .query("select 1 from tasks where parent_id = ? and type = 'final_review' limit 1")
        .bind(group_id)
        .scalar::<i64>()
        .await?
        .is_some();
    if has_final_review {
        return Ok(None);
    }
    if check.kind != "handoff" || check.status != "passed" || check.commit_sha.is_none() {
        return Ok(None);
    }
    let Some(turn) = tx
        .query(
            "select id, status, input, result from operations
             where kind = 'tasks.copy_turn' and target_type = 'task_group' and target_id = ?
               and json_extract(input, '$.role') = 'reviewer'
               and json_extract(input, '$.subtask') = ?
             order by id desc limit 1",
        )
        .bind(group_id)
        .bind(check.task_id)
        .select_one_as::<ReviewerTurnRow>()
        .await?
    else {
        return Ok(None);
    };
    let turn_input: Value = turn
        .input
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_else(|| json!({}));
    let turn_result: Value = turn
        .result
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_else(|| json!({}));
    if turn.status != "succeeded" || turn_result["state"].as_str() != Some("done") {
        return Ok(None);
    }
    let Some(approved_check_id) = turn_input["check"].as_i64() else {
        return Ok(None);
    };
    let Some(approved) = tx
        .query(
            "select id, task_id, kind, status, commit_sha, merge_facts,
                    review_receipt_operation_id, review_receipt,
                    approval_carried_from_check_id, pr_text_operation_id
             from task_checks where id = ? and task_id = ?",
        )
        .bind(approved_check_id)
        .bind(check.task_id)
        .select_one_as::<CheckRow>()
        .await?
    else {
        return Ok(None);
    };
    let receipt_verdict = approved
        .review_receipt
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v["verdict"].as_str().map(str::to_owned));
    if approved.status != "passed"
        || approved.commit_sha.is_none()
        || turn_input["candidate"].as_str() != approved.commit_sha.as_deref()
        || approved.review_receipt_operation_id != Some(turn.id)
        || receipt_verdict.as_deref() != Some("approve")
    {
        return Ok(None);
    }
    if handoffs_gated {
        let handoffs = tx
            .query(
                "select receipt from task_handoffs
                 where operation_id = ? and type = 'review' and not rejected",
            )
            .bind(turn.id)
            .select_as::<(Option<String>,)>()
            .await?;
        let approved_handoff = handoffs.into_iter().any(|(raw,)| {
            raw.as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .is_some_and(|v| v["verdict"].as_str() == Some("approve"))
        });
        if !approved_handoff {
            return Ok(None);
        }
    }

    let mut chain = vec![check.clone()];
    let mut seen = HashSet::from([check.id]);
    let mut current = check.clone();
    let resolved = loop {
        let Some((parent, patch)) = check_clean_merge(&current) else {
            break None;
        };
        if approved.commit_sha.as_deref() == Some(parent.as_str())
            && approved.id < current.id
            && check_patch_id(&approved).as_deref() == Some(patch.as_str())
        {
            chain.push(approved.clone());
            break Some(chain);
        }
        let candidates = tx
            .query(
                "select id, task_id, kind, status, commit_sha, merge_facts,
                        review_receipt_operation_id, review_receipt,
                        approval_carried_from_check_id, pr_text_operation_id
                 from task_checks
                 where task_id = ? and kind = 'handoff' and id < ?
                   and commit_sha = ? and status = 'passed'
                 order by id desc",
            )
            .bind(check.task_id)
            .bind(current.id)
            .bind(&parent)
            .select_as::<CheckRow>()
            .await?;
        let Some(next) = candidates
            .into_iter()
            .find(|c| check_patch_id(c).as_deref() == Some(patch.as_str()))
        else {
            break None;
        };
        if !seen.insert(next.id) {
            break None;
        }
        chain.push(next.clone());
        current = next;
    };

    Ok(resolved.map(|chain| (chain, turn)))
}

async fn carried_approval_for_check(
    tx: &mut AnyTransaction<'_>,
    group_id: i64,
    handoffs_gated: bool,
    check: &CheckRow,
) -> laravel::Result<Vec<String>> {
    let Some((chain, turn)) = resolve_approval(tx, group_id, handoffs_gated, check).await? else {
        return Ok(Vec::new());
    };
    if check.approval_carried_from_check_id != Some(chain[1].id) {
        let now = engine::now();
        let source = &chain[1];
        if check.pr_text_operation_id.is_none() {
            if let Some((title, body)) = tx
                .query(
                    "select pr_title, pr_body from task_checks
                     where pr_text_operation_id = ? and pr_title is not null and pr_body is not null
                     order by id desc limit 1",
                )
                .bind(turn.id)
                .select_one_as::<(String, String)>()
                .await?
            {
                tx.query(
                    "update task_checks
                     set approval_carried_from_check_id = ?, pr_title = ?, pr_body = ?, pr_text_operation_id = ?, updated_at = ?
                     where id = ?",
                )
                .bind(source.id)
                .bind(title)
                .bind(body)
                .bind(turn.id)
                .bind(&now)
                .bind(check.id)
                .statement()
                .await?;
            } else {
                tx.query(
                    "update task_checks set approval_carried_from_check_id = ?, updated_at = ? where id = ?",
                )
                .bind(source.id)
                .bind(&now)
                .bind(check.id)
                .statement()
                .await?;
            }
        } else {
            tx.query(
                "update task_checks set approval_carried_from_check_id = ?, updated_at = ? where id = ?",
            )
            .bind(source.id)
            .bind(&now)
            .bind(check.id)
            .statement()
            .await?;
        }
        let facts: Value = check
            .merge_facts
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| json!({}));
        let source_facts: Value = source
            .merge_facts
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| json!({}));
        let props = json!({
            "task_group_id": group_id,
            "check_id": check.id,
            "commit": check.commit_sha,
            "source_check_id": source.id,
            "source_commit": source.commit_sha,
            "review_operation_id": turn.id,
            "merge": facts.get("wrapped").cloned().unwrap_or(Value::Null),
            "parents": facts.get("parents").cloned().unwrap_or(Value::Null),
            "default_commit": facts.get("default_commit").cloned().unwrap_or(Value::Null),
            "patch_id": facts.get("patch_id").cloned().unwrap_or(Value::Null),
            "source_patch_id": source_facts.get("patch_id").cloned().unwrap_or(Value::Null),
        });
        tx.query(
            r"insert into activity_log
              (log_name, description, subject_type, subject_id, properties, request_id, command, status, created_at, updated_at)
              values ('tasks', 'approval carried', 'App\Models\Task', ?, ?, ?, 'task:check', 'completed', ?, ?)",
        )
        .bind(group_id)
        .bind(crate::php_json::encode(&props))
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&now)
        .bind(&now)
        .statement()
        .await?;
    }

    Ok(chain
        .into_iter()
        .skip(1)
        .filter_map(|c| c.commit_sha)
        .collect())
}

pub(crate) async fn commit_pr_ready(
    id: &str,
    caller: i64,
    replay: Option<Replay>,
    group_id: i64,
    head_sha: String,
    mode: String,
) -> laravel::Result<Answer> {
    commit_pr_step(id, caller, replay, group_id, head_sha, Some(mode)).await
}

pub(crate) async fn commit_pr_merge(
    id: &str,
    caller: i64,
    replay: Option<Replay>,
    group_id: i64,
    head_sha: String,
) -> laravel::Result<Answer> {
    commit_pr_step(id, caller, replay, group_id, head_sha, None).await
}

async fn commit_pr_step(
    id: &str,
    caller: i64,
    replay: Option<Replay>,
    group_id: i64,
    head_sha: String,
    ready_mode: Option<String>,
) -> laravel::Result<Answer> {
    let Some(replay) = replay else {
        return Ok(internal());
    };
    let is_ready = ready_mode.is_some();
    let kind = if is_ready {
        KIND_PR_READY
    } else {
        KIND_PR_MERGE
    };
    let prefix = if is_ready { "pr-ready" } else { "pr-merge" };
    let workflow = if is_ready {
        WORKFLOW_PR_READY
    } else {
        WORKFLOW_PR_MERGE
    };

    let Some(_execution) = super::task_execution_lock::acquire(group_id, true).await? else {
        return Ok(error(
            StatusCode::CONFLICT,
            "tasks.workspace_waiting",
            "Another admitted task operation is still recording its result.",
        ));
    };

    // Phase 1: DB pre-checks before GitHub network read.
    let (group, actor_name) = {
        let mut tx = gateway_db()?.begin().await?;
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
        if let Some(answer) = qualify(&mut tx, &actor, group_id).await? {
            return Ok(answer);
        }
        if let Some(answer) =
            replay_operation_answer(&mut tx, kind, &replay.key, &replay.fingerprint, id).await?
        {
            return Ok(answer);
        }
        let Some(group) = load_group(&mut tx, group_id).await? else {
            return Ok(missing());
        };
        if matches!(group.status.as_str(), "completed" | "failed" | "cancelled") {
            return Ok(error(
                StatusCode::CONFLICT,
                "tasks.group_closed",
                "This task group has ended.",
            ));
        }
        if has_open_group_operation(&mut tx, group_id).await? {
            return Ok(error(
                StatusCode::CONFLICT,
                "operation.target_busy",
                "Another Task Operation owns this group.",
            ));
        }
        if !is_ready && let Some(refusal) = refuse_copy_group(&mut tx, &group).await? {
            return Ok(refusal);
        }
        crate::credential_admission::task_deadline::commit(tx).await?;
        (group, actor.name)
    };

    // Phase 2: Read-only GitHub evidence.
    let reviewer = if is_ready {
        match configured_reviewer() {
            Ok(login) => Some(login),
            Err(answer) => return Ok(answer),
        }
    } else {
        None
    };
    let (evidence, client, jwt, pr_number) = match read_pr_evidence(&group, &head_sha).await? {
        Ok(tuple) => tuple,
        Err(answer) => return Ok(answer),
    };

    if let Some(mode) = ready_mode.as_deref() {
        let reviewer_login = reviewer.as_deref().unwrap_or_default();
        if mode == "manual"
            && evidence
                .author_login
                .as_deref()
                .is_some_and(|author| author.eq_ignore_ascii_case(reviewer_login))
        {
            return Ok(error(
                StatusCode::CONFLICT,
                "tasks_pr.reviewer_is_author",
                "GitHub refuses a review request from the author of the pull request.",
            ));
        }
    } else {
        // Merge checks: branch no-merge, not draft, reviewer approval (with carry).
        {
            let mut tx = gateway_db()?.begin().await?;
            if let Some(refusal) = refuse_copy_branch(
                &mut tx,
                group.project_id,
                Some(&evidence.repository),
                evidence.head_ref.as_deref(),
            )
            .await?
            {
                return Ok(refusal);
            }
            crate::credential_admission::task_deadline::commit(tx).await?;
        }
        if evidence.draft {
            return Ok(error(
                StatusCode::CONFLICT,
                "tasks_pr.draft",
                "The pull request is still a draft; take it out of draft first.",
            ));
        }
        let reviewer_login = match configured_reviewer() {
            Ok(login) => login,
            Err(answer) => return Ok(answer),
        };
        let Some(reviews) =
            read_github_reviews(&client, &jwt, &evidence.repository, pr_number).await
        else {
            return Ok(github_unreadable());
        };
        let mut gate = manual_gate(&reviews, &head_sha, &reviewer_login);
        if gate != "approved" {
            let _writer = engine::WRITER.lock().await;
            let mut tx = gateway_db()?.begin().await?;
            let carried = carried_approval_commits(&mut tx, &group, &head_sha).await?;
            crate::credential_admission::task_deadline::commit(tx).await?;
            for commit in carried {
                if manual_gate(&reviews, &commit, &reviewer_login) == "approved" {
                    gate = "approved";
                    break;
                }
            }
        }
        if gate != "approved" {
            return Ok(activity_http::error(
                StatusCode::CONFLICT,
                "tasks_pr.approval_missing",
                "The reviewer has not approved this head.",
                json!({"state": gate}),
            ));
        }
    }

    // Phase 3: Select Rust local forge plan vs Swamp workflow and commit Operation.
    let plan_name = format!("{kind}.r1");
    let use_local_forge = engine_kind_enabled(kind)
        && !evidence.from_fork
        && group.default_branch.as_deref() == Some(evidence.base_ref.as_str())
        && super::tasks_pull_request::LOCAL_PLANS.contains(&plan_name.as_str())
        && (!is_ready
            || (ready_mode.as_deref() == Some("automatic")
                && evidence.draft
                && controlled_ready_repository(&evidence.repository)));

    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update tasks set id=id where 0")
        .statement()
        .await?;
    if let Some(answer) =
        replay_operation_answer(&mut tx, kind, &replay.key, &replay.fingerprint, id).await?
    {
        return Ok(answer);
    }
    let swamp_node = match swamp_node_id(&mut tx).await? {
        Ok(node) => node,
        Err(answer) => return Ok(answer),
    };
    let mut intent = json!({
        "project_id": group.project_id,
        "group_id": group.id,
        "repository": evidence.repository,
        "pr_number": evidence.number,
        "head_sha": head_sha,
        "node_id": swamp_node,
    });
    if let Some(mode) = ready_mode {
        intent["mode"] = json!(mode);
        intent["reviewer"] = json!(reviewer.unwrap_or_default());
    }
    if !use_local_forge {
        intent["execution_secrets"] = json!({
            "write_token": {
                "vault": "orbit-control-inputs",
                "key": format!("{prefix}-write-{}", uuid::Uuid::new_v4()),
            },
        });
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
        .bind(kind)
        .bind(group_id)
        .bind(swamp_node)
        .bind(intent.to_string())
        .bind(&actor_name)
        .bind(id)
        .bind(&replay.key)
        .bind(&replay.fingerprint)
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
        Ok(None) => return Err(engine::fail("tasks.pr.operation_missing")),
    };

    if use_local_forge {
        let budget_seconds: i64 = 600;
        let deadline_ms = engine::now_ms() + budget_seconds * 1000;
        let state = json!({
            "swamp_run_id": format!("engine-{operation}"),
            "engine": {
                "base_ref": evidence.base_ref,
                "owner": "rust",
                "local_plan": plan_name,
                "deadline_ms": deadline_ms,
                "budget_seconds": budget_seconds,
                "start_pending": true,
            },
        });
        tx.query("update operations set state = ? where id = ?")
            .bind(state.to_string())
            .bind(operation)
            .statement()
            .await?;
        firewall_notices::operation(&mut tx, operation, true, true).await?;
        let data = firewall::operation_data(&mut tx, operation, false).await?;
        crate::credential_admission::task_deadline::commit(tx).await?;
        if let Err(err) = engine::publish_start(operation).await {
            tracing::warn!(operation, ?err, "Failed to publish local forge start event");
        }
        return Ok((
            StatusCode::ACCEPTED,
            json!({"data": data, "meta": {"request_id": id}}),
            None,
        ));
    }

    firewall_swamp::start(&mut tx, operation, swamp_node, Some(workflow)).await?;
    if crate::broadcast_stage::enabled() {
        tx.query("update operations set state=json_set(state,'$.swamp_start.broadcast','rust') where id=?")
            .bind(operation)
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
    fn validates_pr_ready_pr_merge_and_dependency_merge_bodies() {
        let sha = "a".repeat(40);
        let (h, m) =
            parse_pr_ready(format!(r#"{{"head_sha":"{sha}","mode":"manual"}}"#).as_bytes())
                .expect("valid pr_ready");
        assert_eq!(h, sha);
        assert_eq!(m, "manual");
        assert_eq!(
            parse_pr_ready(format!(r#"{{"head_sha":"{sha}","mode":"bogus"}}"#).as_bytes())
                .unwrap_err()
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            parse_pr_merge(format!(r#"{{"head_sha":"{sha}","extra":1}}"#).as_bytes())
                .unwrap_err()
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let (pub_id, dep_sha) = parse_dependency_merge(
            format!(r#"{{"publish_operation_id":42,"head_sha":"{sha}"}}"#).as_bytes(),
        )
        .expect("valid dependency_merge");
        assert_eq!(pub_id, 42);
        assert_eq!(dep_sha, sha);
        assert_eq!(
            parse_dependency_merge(
                format!(r#"{{"publish_operation_id":"42","head_sha":"{sha}"}}"#).as_bytes()
            )
            .unwrap_err()
            .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    #[test]
    fn evaluates_manual_review_gate_and_smoke_workflow_rules() {
        let head = "a".repeat(40);
        let old = "b".repeat(40);
        let reviews = vec![
            ReviewRecord {
                id: 1,
                reviewer: "someone".into(),
                state: "APPROVED".into(),
                commit_id: Some(head.clone()),
                submitted_at: Some("2026-01-01T00:00:00Z".into()),
            },
            ReviewRecord {
                id: 2,
                reviewer: "NCKRTL".into(),
                state: "APPROVED".into(),
                commit_id: Some(old),
                submitted_at: Some("2026-01-01T01:00:00Z".into()),
            },
        ];
        assert_eq!(manual_gate(&reviews, &head, "nckrtl"), "head_moved");
        assert!(valid_smoke_workflow(".github/workflows/smoke-check_1.yml"));
        assert!(valid_smoke_workflow(".github/workflows/prod.yaml"));
        assert!(!valid_smoke_workflow(".github/workflows/sub/smoke.yml"));
        assert!(!valid_smoke_workflow("smoke.yml"));
        assert!(has_batch_schedule_marker(&format!(
            "Deps\nSwamp schedule: batch-{}\n",
            "0".repeat(64)
        )));
        assert!(!has_batch_schedule_marker("Swamp schedule: batch-short"));
    }

    #[test]
    fn parses_github_link_headers_and_pr_url_matching() {
        let links = parse_link_header(
            r#"<https://api.github.com/repos/nckrtl/launch/pulls/43/reviews?per_page=100&page=2>; rel="next", <https://api.github.com/repos/nckrtl/launch/pulls/43/reviews?per_page=100&page=4>; rel="last""#,
        )
        .expect("valid links");
        assert_eq!(links.next, Some(2));
        assert_eq!(links.last, Some(4));
        assert!(parse_link_header(r#"<http://evil.test/x?page=2>; rel="next""#).is_none());
        assert!(pull_request_number_matches(
            "nckrtl/launch",
            "https://github.com/nckrtl/launch/pull/43",
            43
        ));
        assert!(!pull_request_number_matches(
            "nckrtl/launch",
            "https://github.com/other/launch/pull/43",
            43
        ));
    }
}
