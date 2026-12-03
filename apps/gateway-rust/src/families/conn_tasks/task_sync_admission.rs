use std::{
    fs::{File, OpenOptions},
    net::SocketAddr,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::PathBuf,
    time::{Duration, Instant},
};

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
use serde_json::{Value, json};

use crate::{
    activity_http::{self, Answer, NodeRow, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    engine, firewall, firewall_notices, firewall_swamp,
    public_http::{CommandAudit, PublicInput},
};

use super::super::database::user_public::replay_kind;

const KIND: &str = "tasks.sync";
const COMMAND: &str = "task:sync";
const WORKFLOW: &str = "operation-task-sync-copy";

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post("/v1/tasks/{task}/sync", sync);
    });
}

async fn sync(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(task): Path<String>,
    request: HttpRequest,
) -> Response {
    let request_id = activity_http::request_id(request.headers());
    let id = request_id.clone();
    laravel::task::spawn(async move {
        let uri = request.uri().clone();
        let mut audit = match CommandAudit::start(COMMAND, &id, peer, &uri, &json!({})).await {
            Ok(audit) => audit,
            Err(error) => return activity_http::gateway_response(COMMAND, &id, Err(error)),
        };
        let headers = request.headers().clone();
        let body = match Bytes::from_request(request, &()).await {
            Ok(body) => body,
            Err(error) => {
                let mut response = error.into_response();
                if audit
                    .finish(None, response.status().as_u16(), &Value::Null)
                    .await
                    .is_err()
                {
                    tracing::error!("Tasks sync Activity completion failed");
                }
                if let Ok(value) = HeaderValue::from_str(&id) {
                    response.headers_mut().insert("x-orbit-request-id", value);
                }
                return response;
            }
        };
        let input = PublicInput::from_http(&headers, &uri, body);
        audit.record_input(&input.fields);
        let (status, body, _) = prepare(peer, &task, &headers, &input.bytes, &id)
            .await
            .unwrap_or_else(|_| internal());
        if audit.finish(None, status.as_u16(), &body).await.is_err() {
            tracing::error!("Tasks sync Activity completion failed");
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
    if !task.bytes().all(|byte| byte.is_ascii_digit()) {
        return Ok(missing());
    }
    let mut tx = gateway_db()?.begin().await?;
    if let Some(answer) = qualify(&mut tx, &caller, group).await? {
        return Ok(answer);
    }
    let replay = match Replay::from_headers(headers, true, || {
        credential_admission::fingerprint("group", group, body, None)
    }) {
        Ok(Some(replay)) => replay,
        Ok(None) => return Ok(internal()),
        Err(answer) => return Ok(answer),
    };
    if let Some(answer) = replay_kind(KIND, &mut tx, &replay, id).await? {
        return Ok(answer);
    }
    tx.commit().await?;
    let content = body.trim_ascii();
    if !content.is_empty()
        && content != b"[]"
        && let Err(message) = super::super::database::create::object(content, &[])
    {
        return Ok(activity_http::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            json!({"body":[message]}),
        ));
    }
    Ok(credential_admission::send(&Request {
        request_id: id.to_owned(),
        caller: caller.id,
        replay: Some(replay),
        operation: Operation::TaskSync { group },
    })
    .await
    .unwrap_or_else(|| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "tasks.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
        )
    }))
}

async fn qualify(
    tx: &mut AnyTransaction<'_>,
    caller: &NodeRow,
    group: i64,
) -> laravel::Result<Option<Answer>> {
    let Some(parent) = tx
        .query("select parent_id from tasks where id = ?")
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

pub(crate) async fn commit(
    id: &str,
    caller: i64,
    replay: Option<Replay>,
    group: i64,
) -> laravel::Result<Answer> {
    let Some(replay) = replay else {
        return Ok(internal());
    };
    let Some(_execution) = execution_lock(group).await? else {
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
    if let Some(answer) = qualify(&mut tx, &actor, group).await? {
        return Ok(answer);
    }
    if let Some(answer) = replay_kind(KIND, &mut tx, &replay, id).await? {
        return Ok(answer);
    }
    let holder = tx.query("select id from operations where target_type='task_group' and target_id=?
        and kind != 'tasks.cancel' and status not in ('succeeded','failed','cancelled','interrupted') order by id limit 1")
        .bind(group).scalar::<i64>().await?;
    if let Some(holder) = holder {
        return Ok(activity_http::error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "Another operation on this task group has not ended.",
            json!({"operation_id":holder}),
        ));
    }
    let status = tx
        .query("select status from tasks where id=?")
        .bind(group)
        .scalar::<String>()
        .await?;
    if status
        .as_deref()
        .is_some_and(|s| matches!(s, "completed" | "failed" | "cancelled"))
    {
        return Ok(error(
            StatusCode::CONFLICT,
            "tasks.group_closed",
            "This task group has ended.",
        ));
    }
    let Some(copy) = load_copy(&mut tx, group).await? else {
        return Ok(error(
            StatusCode::CONFLICT,
            "tasks.no_workspace",
            "The group requires its task copy.",
        ));
    };
    let input = match intent(&mut tx, group, &copy).await? {
        Ok(input) => input,
        Err(answer) => return Ok(answer),
    };
    let now = engine::now();
    let operation = tx.query("insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,triggered_by,
         request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (1,?,'task_group',?,?,?,'[]','queued',1,0,?,?,?,?,?,?) returning id")
        .bind(KIND).bind(group).bind(copy.node).bind(input.to_string()).bind(actor.name).bind(id)
        .bind(replay.key).bind(replay.fingerprint).bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| engine::fail("tasks.sync.operation_missing"))?;
    firewall_swamp::start(&mut tx, operation, copy.node, Some(WORKFLOW)).await?;
    if crate::broadcast_stage::enabled() {
        tx.query("update operations set state=json_set(state,'$.swamp_start.broadcast','rust') where id=?")
            .bind(operation).statement().await?;
    }
    firewall_notices::operation(&mut tx, operation, true, true).await?;
    let data = firewall::operation_data(&mut tx, operation, false).await?;
    tx.commit().await?;
    Ok((
        StatusCode::ACCEPTED,
        json!({"data":data, "meta":{"request_id":id}}),
        None,
    ))
}

async fn execution_lock(group: i64) -> laravel::Result<Option<File>> {
    let home = std::env::var_os("ORBIT_HOME").ok_or_else(|| engine::fail("tasks.home_missing"))?;
    let directory = PathBuf::from(home).join("locks/task-execution");
    std::fs::create_dir_all(&directory)?;
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(directory.join(format!("task-{group}.lock")))?;
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) if start.elapsed() < Duration::from_secs(5) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
    }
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

#[derive(laravel::db::FromRow)]
struct Copy {
    instance: i64,
    project: i64,
    node: i64,
    status: String,
    power: String,
    branch: Option<String>,
    start: Option<String>,
    incus_project: String,
    name: String,
    source: Option<i64>,
    repository: Option<String>,
    default_branch: Option<String>,
    project_slug: String,
    review: bool,
}

async fn load_copy(tx: &mut AnyTransaction<'_>, group: i64) -> laravel::Result<Option<Copy>> {
    tx.query(
        r"select i.id as instance, i.project_id as project, i.node_id as node,
            i.status, r.power_state as power, i.branch, i.starting_commit as start,
            r.incus_project, r.container_name as name,
            (select id from instances where id = r.clone_source_instance_id) as source,
            p.repository_url as repository, p.default_branch, p.slug as project_slug,
            (coalesce(t.pr_branch,'') != '' or
                (p.review_and_merge and trim(coalesce(p.merge_check,'')) != ''
                 and p.source_access = 'github_app')) as review
         from tasks t join instances i on t.taskable_type in ('instance','App\Models\Instance')
            and i.id = t.taskable_id and i.task_workspace_owner_id = t.id and i.project_id = t.project_id
         join instance_runtimes r on r.instance_id = i.id and r.node_id = i.node_id
         join projects p on p.id = i.project_id where t.id = ?",
    ).bind(group).select_one_as().await
}

async fn intent(
    tx: &mut AnyTransaction<'_>,
    group: i64,
    copy: &Copy,
) -> laravel::Result<Result<Value, Answer>> {
    let unended = tx.query(
        "select id from operations as earlier where target_type='task_group' and target_id = ?
            and kind = 'tasks.copy_turn' and status in ('succeeded','failed','cancelled','interrupted')
            and json_type(earlier.state,'$.swamp_run_id') not in ('null')
            and coalesce(json_type(earlier.result,'$.ended'),'') != 'true'
            and not exists (select 1 from operations as later join json_each(later.result,'$.settled') as settled
                where later.target_type='task_group' and later.target_id=earlier.target_id
                    and later.kind=earlier.kind and later.status in ('succeeded','failed','cancelled','interrupted')
                    and settled.type='integer' and settled.value=earlier.id) order by id limit 1",
    ).bind(group).scalar::<i64>().await?;
    if let Some(operation) = unended {
        return Ok(Err(activity_http::error(
            StatusCode::CONFLICT,
            "tasks.copy_turn_unended",
            "An earlier turn may still run in the task copy or left its checkout unrestored. A check, publish or proof waits for the next task:turn, which stops that run and settles it. operation:cancel ends a running turn, and the next turn stops its run.",
            json!({"operation_id":operation}),
        )));
    }
    let Some(origin) = copy.repository.as_deref() else {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "project.repository_required",
            &format!(
                "Project [{}] is generic and has no repository.",
                copy.project_slug
            ),
        )));
    };
    let repository = github_origin(origin);
    let branch = copy
        .default_branch
        .as_deref()
        .filter(|branch| valid_branch(branch));
    let (Some(repository), Some(branch)) = (repository, branch) else {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "tasks.sync_failed",
            "A task copy syncs only from a GitHub repository with a valid default branch.",
        )));
    };
    let Some(start) = copy.start.as_deref().filter(|commit| {
        matches!(commit.len(), 40 | 64)
            && commit
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    }) else {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "tasks.no_workspace",
            "The task copy has no recorded start commit.",
        )));
    };
    if let Some(refusal) = copy_readiness(tx, copy).await? {
        return Ok(Err(refusal));
    }
    let Some(copy_branch) = copy.branch.as_deref().filter(|branch| !branch.is_empty()) else {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "tasks.no_workspace",
            "The task workspace Instance has no recorded branch.",
        )));
    };
    let published = tx.query("select json_extract(result,'$.commit') from operations
        where target_type='task_group' and target_id=? and kind='tasks.publish' and status='succeeded'
            and json_type(result,'$.commit')='text' group by json_extract(result,'$.commit') order by min(id)")
        .bind(group).select_as::<(String,)>().await?
        .into_iter().map(|(commit,)| commit).collect::<Vec<_>>();
    let approved = tx
        .query(if copy.review {
            "select sha from task_reviewed_commits where task_id=? order by id desc limit 1"
        } else {
            "select commit_sha from task_comments where task_group_id=? and type='approved'
            and commit_sha is not null order by id desc limit 1"
        })
        .bind(group)
        .scalar::<String>()
        .await?
        .unwrap_or_default();
    let ssh = match firewall_swamp::ssh_input(tx, copy.node).await? {
        Ok(value) => value,
        Err(answer) => return Ok(Err(answer)),
    };
    let mirror = |instance| format!("/var/lib/orbit/instance-repositories/{instance}.git");
    Ok(Ok(json!({
        "group_id":group, "instance_id":copy.instance, "project_id":copy.project, "node_id":copy.node,
        "workspace":{"repository":repository, "default_branch":branch, "branch":format!("task-{group}")},
        "copy":{"runtime":{"project":copy.incus_project, "name":copy.name},
            "branch":copy_branch, "snapshot_id":uuid::Uuid::new_v4().to_string(),
            "start":start, "mirror":mirror(copy.instance), "source_mirror":copy.source.map(mirror).unwrap_or_default(),
            "published":published, "approved":approved},
        "git_authorization":{"vault":"orbit-control-inputs","key":format!("task-sync-token-{}", uuid::Uuid::new_v4())},
        "ssh_execution":ssh,
    })))
}

async fn copy_readiness(
    tx: &mut AnyTransaction<'_>,
    copy: &Copy,
) -> laravel::Result<Option<Answer>> {
    if copy.status == "source_resolved" {
        #[derive(laravel::db::FromRow)]
        struct Completion {
            id: i64,
            status: String,
            failed_step: Option<String>,
            error_code: Option<String>,
            result: Option<String>,
        }
        let completion = tx.query("select id,status,failed_step,error_code,result from operations
            where kind='instance.complete' and target_type='instance' and target_id=? order by id desc limit 1")
            .bind(copy.instance).select_one_as::<Completion>().await?;
        if let Some(completion) = completion.filter(|op| {
            matches!(op.status.as_str(), "failed" | "cancelled" | "interrupted")
                && op.error_code.as_deref() != Some("operation.timed_out")
        }) {
            let result: Value = completion
                .result
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok())
                .unwrap_or_default();
            let step = completion
                .failed_step
                .as_deref()
                .or_else(|| result["failed_step"].as_str())
                .unwrap_or("complete");
            let code = completion
                .error_code
                .or_else(|| result["error_code"].as_str().map(str::to_owned))
                .unwrap_or_else(|| format!("operation.{}", completion.status));
            let retry = format!("orbit instance:complete {}", copy.instance);
            let mut details = json!({"operation_id":completion.id, "failed_step":step, "error_code":code, "retry":retry});
            if let Some(requires) = result["recovery"]["retry"]["requires"].as_str() {
                details["requires"] = json!(requires);
            }
            return Ok(Some(activity_http::error(
                StatusCode::CONFLICT,
                "tasks.copy_completion_failed",
                &format!("The completion of the task copy failed. Retry it with `{retry}`."),
                details,
            )));
        }
    }
    Ok(if copy.status != "active" {
        Some(error(
            StatusCode::CONFLICT,
            "tasks.copy_not_ready",
            "The task copy is not active yet.",
        ))
    } else if copy.power != "running" {
        Some(error(
            StatusCode::CONFLICT,
            "tasks.instance_not_running",
            "The container of the task workspace is not running.",
        ))
    } else {
        None
    })
}

fn github_origin(origin: &str) -> Option<String> {
    let path = [
        "https://github.com/",
        "ssh://git@github.com/",
        "git@github.com:",
    ]
    .iter()
    .find_map(|prefix| origin.strip_prefix(prefix))?;
    let (owner, name) = path.strip_suffix('/').unwrap_or(path).split_once('/')?;
    let name = name
        .strip_suffix(".git")
        .filter(|name| !name.is_empty())
        .unwrap_or(name);
    if owner.len() > 39
        || !owner
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !owner
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !owner
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        || name.is_empty()
        || name.len() > 100
        || matches!(name, "." | "..")
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    {
        return None;
    }
    Some(format!("https://github.com/{owner}/{name}.git"))
}

fn valid_branch(branch: &str) -> bool {
    branch.len() <= 255
        && !branch.is_empty()
        && branch != "HEAD"
        && !branch.starts_with('-')
        && !branch.contains("..")
        && !branch.contains("@{")
        && !branch.ends_with('.')
        && !branch
            .bytes()
            .any(|c| c <= b' ' || c == 127 || b"~^:?*[\\".contains(&c))
        && branch
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_only_github_origins() {
        for origin in [
            "https://github.com/Orbit/Service.git",
            "ssh://git@github.com/Orbit/Service/",
            "git@github.com:Orbit/Service.git",
        ] {
            assert_eq!(
                github_origin(origin).as_deref(),
                Some("https://github.com/Orbit/Service.git")
            );
        }
        for origin in [
            "https://github.com.evil.example/Orbit/Service",
            "https://github.com/Orbit/Service?x=y",
            "https://github.com/-orbit/service",
        ] {
            assert!(github_origin(origin).is_none());
        }
    }

    #[test]
    fn validates_git_head_syntax_without_rewriting() {
        for branch in ["main", "release/2026", "fix/é"] {
            assert!(valid_branch(branch));
        }
        for branch in [
            "",
            "HEAD",
            "-option",
            "foo..bar",
            "refs//test",
            "release/.lock",
            "ref@{main}",
            "a b",
        ] {
            assert!(!valid_branch(branch));
        }
    }
}
