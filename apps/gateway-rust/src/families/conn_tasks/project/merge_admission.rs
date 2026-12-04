//! Public Project merge admission. GitHub evidence is read on the key-holding worker.
use std::net::SocketAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use laravel::db::AnyTransaction;
use serde_json::{Value, json};
use tokio::time::{Instant, timeout_at};

use crate::activity_http::{
    Answer, active_peer, error, gateway_access, gateway_db, request_id, respond,
};
use crate::credential_admission::{self, project_merge::repository};
use crate::public_http::{
    CommandAudit, PublicInput, accepted_operation, operation_fingerprint_preserving_fractions,
    replay_operation_answer, required_idempotency_key, stage_native_start, strict_body,
};

const KIND: &str = "project.pr_merge";
const COMMAND: &str = "project:pr-merge";

// PHP supplies its absolute cutoff, including time spent waiting on the socket.
fn admission_deadline(headers: &HeaderMap) -> Instant {
    let now = Instant::now();
    let limit = Duration::from_secs(15);
    let Some(header) = headers.get("x-orbit-merge-deadline-ms") else {
        return now + limit;
    };
    let remaining = header
        .to_str()
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .and_then(|millis| UNIX_EPOCH.checked_add(Duration::from_millis(millis)))
        .and_then(|end| end.duration_since(SystemTime::now()).ok())
        .unwrap_or_default();
    now + remaining.min(limit)
}

#[derive(laravel::db::FromRow)]
struct Project {
    repository_url: Option<String>,
    default_branch: Option<String>,
    merge_check: Option<String>,
    review_and_merge: bool,
    source_access: String,
}

pub(super) async fn merge(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(project): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let request_id = request_id(&headers);
    let response_id = request_id.clone();
    let deadline = admission_deadline(&headers);
    laravel::task::spawn(async move {
        let input = match PublicInput::from_http(&headers, &uri, bytes) {
            Ok(input) => input,
            Err(answer) => {
                return CommandAudit::refuse_unparsed(
                    COMMAND,
                    &request_id,
                    peer,
                    &laravel::axum::http::Method::POST,
                    &uri,
                    answer,
                )
                .await;
            }
        };
        let audit = CommandAudit::start(COMMAND, &request_id, peer, &uri, &input.fields).await;
        let mut subject = None;
        let (status, body, _) = if audit.is_ok() {
            admit(
                peer,
                &project,
                &headers,
                &input.bytes,
                &request_id,
                &mut subject,
                deadline,
            )
            .await
            .unwrap_or_else(|_| {
                tracing::error!(%request_id, "Project pull request merge admission failed");
                unhandled()
            })
        } else {
            unhandled()
        };
        if let Ok(audit) = audit
            && audit
                .finish_subject(
                    subject.map(|id| ("App\\Models\\Project", id, None)),
                    status.as_u16(),
                    &body,
                )
                .await
                .is_err()
        {
            tracing::error!(%request_id, "Project pull request merge Activity completion failed");
        }
        respond(status, &request_id, body)
    })
    .await
    .unwrap_or_else(|_| {
        let (status, body, _) = unhandled();
        respond(status, &response_id, body)
    })
}

async fn admit(
    peer: SocketAddr,
    selector: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
    subject: &mut Option<i64>,
    deadline: Instant,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    let Some(id) = selector.parse::<i64>().ok().filter(|id| *id > 0) else {
        return Ok(missing());
    };
    let db = gateway_db()?;
    let Some(project) = db
        .query(
            "select repository_url, default_branch, merge_check, review_and_merge, source_access
        from projects where id = ?",
        )
        .bind(id)
        .select_one_as::<Project>()
        .await?
    else {
        return Ok(missing());
    };
    *subject = Some(id);
    if let Some(denial) = gateway_access(&caller).await? {
        return Ok(denial);
    }
    let key = match required_idempotency_key(headers) {
        Ok(key) => key,
        Err(answer) => return Ok(answer),
    };
    let fingerprint = operation_fingerprint_preserving_fractions(
        Some((caller.id, COMMAND)),
        &format!(r#"{{"project":{id}}}"#),
        body,
    );
    let mut tx = db.begin().await?;
    if let Some(answer) =
        replay_operation_answer(&mut tx, KIND, key, &fingerprint, request_id).await?
    {
        return Ok(answer);
    }
    let (number, head) = match parse(body) {
        Ok(value) => value,
        Err(answer) => return Ok(answer),
    };
    if !project.review_and_merge
        || project.source_access != "github_app"
        || project
            .merge_check
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
    {
        return Ok(conflict(
            "project.review_and_merge_disabled",
            "This Project does not take part in review and merge.",
        ));
    }
    let repo = project
        .repository_url
        .as_deref()
        .map(repository)
        .transpose()?
        .flatten();
    if let Some(answer) = task_refusal(&mut tx, id, number, repo.as_deref(), None, false).await? {
        return Ok(answer);
    }
    tx.commit().await?;

    let evidence_request = credential_admission::Request {
        request_id: request_id.to_owned(),
        caller: caller.id,
        replay: None,
        operation: credential_admission::Operation::ProjectMergeEvidence {
            project: id,
            number,
            head: head.clone(),
        },
    };
    if Instant::now() >= deadline {
        return Ok(unavailable());
    }
    let Ok(Some(evidence)) =
        timeout_at(deadline, credential_admission::send(&evidence_request)).await
    else {
        return Ok(unavailable());
    };
    if evidence.0 != StatusCode::OK {
        return Ok(evidence);
    }
    let Some(repo) = repo
        .as_deref()
        .filter(|repo| evidence.1["repository"].as_str() == Some(*repo))
    else {
        return Ok(unavailable());
    };
    if project.default_branch.as_deref() != evidence.1["base_ref"].as_str() {
        return Ok(conflict(
            "tasks_pr.wrong_base",
            "The pull request does not target the default branch of the Project.",
        ));
    }
    let provider = std::env::var("ORBIT_ENGINE_KINDS")
        .unwrap_or_default()
        .split(',')
        .any(|kind| kind.trim() == KIND);
    if provider && !crate::engine_worker::supports_local_plan(KIND).await {
        return Ok(unavailable());
    }

    let mut tx = db.begin().await?;
    crate::engine::claim(&mut tx, 0).await?;
    if let Some(answer) =
        replay_operation_answer(&mut tx, KIND, key, &fingerprint, request_id).await?
    {
        return Ok(answer);
    }
    let current = tx
        .query(
            "select id from projects where id = ? and repository_url is ? and default_branch is ?
        and trim(merge_check) = ? and source_access = 'github_app' and review_and_merge = 1",
        )
        .bind(id)
        .bind(project.repository_url)
        .bind(evidence.1["base_ref"].as_str())
        .bind(evidence.1["check"].as_str())
        .scalar::<i64>()
        .await?;
    if current.is_none() {
        return Ok(conflict(
            "project.review_and_merge_disabled",
            "The Project review and merge configuration has changed.",
        ));
    }
    if let Some(answer) = task_refusal(
        &mut tx,
        id,
        number,
        Some(repo),
        evidence.1["head_ref"].as_str(),
        true,
    )
    .await?
    {
        return Ok(answer);
    }

    let Some(node) = tx.query("select node_id from node_roles where role = 'swamp' and status in ('active', 'provisioning') limit 1")
        .scalar::<i64>().await? else {
        return Ok(conflict("swamp.node_missing", "No Node holds the swamp role."));
    };
    let intent = json!({"project_id": id, "repository": repo, "pr_number": number, "head_sha": head, "node_id": node,
        "execution_secrets": {"write_token": {"vault": "orbit-control-inputs", "key": format!("pr-merge-write-{}", uuid::Uuid::new_v4())}}});
    let now = crate::engine::now();
    let inserted = tx
        .query(
            "insert into operations (operation_version, kind, target_type, target_id, node_id,
        input, state, status, sequence, attempts, triggered_by, request_id, idempotency_key,
        idempotency_fingerprint, lock_key, created_at, updated_at)
        values (1, ?, 'project', ?, ?, ?, '[]', 'queued', 1, 0, ?, ?, ?, ?, ?, ?, ?) returning id",
        )
        .bind(KIND)
        .bind(id)
        .bind(node)
        .bind(intent.to_string())
        .bind(caller.name)
        .bind(request_id)
        .bind(key)
        .bind(fingerprint)
        .bind(format!("project:{id}"))
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await;
    let operation = match inserted {
        Ok(Some(operation)) => operation,
        Err(reason) if reason.to_string().contains("operations.lock_key") => {
            return Ok(conflict(
                "operation.target_busy",
                "Another Operation owns this target.",
            ));
        }
        Err(reason) if reason.to_string().contains("operation.version_deprecated") => {
            return Ok(conflict(
                "operation.version_deprecated",
                "This Gateway cannot admit the selected Operation version.",
            ));
        }
        Err(reason) => return Err(reason),
        Ok(None) => return Err(std::io::Error::other("Project merge insert returned no ID").into()),
    };
    let mut state = json!({"project_merge_base": evidence.1["base_ref"],
        "swamp_start": {"key": format!("operation:{operation}"), "workflow": "operation-task-pr-merge"}});
    if provider {
        state["project_rust_provider"] = json!(true);
    }
    tx.query("update operations set sequence = 2 where id = ?")
        .bind(operation)
        .statement()
        .await?;
    stage_native_start(&mut tx, operation, &state).await?;
    let answer = accepted_operation(&mut tx, operation, false, request_id).await?;
    // A worker response or the write lock can arrive after the relay has given up.
    // Dropping this transaction rolls the Operation and native start back together.
    if Instant::now() >= deadline {
        return Ok(unavailable());
    }
    tx.commit().await?;
    Ok(answer)
}

async fn task_refusal(
    tx: &mut AnyTransaction<'_>,
    project: i64,
    number: i64,
    repo: Option<&str>,
    head: Option<&str>,
    after_read: bool,
) -> laravel::Result<Option<Answer>> {
    let copy_refusal = || {
        conflict(
            "tasks.copy_pr_no_merge",
            "Orbit does not merge the pull request of a task copy; a person merges it on GitHub.",
        )
    };
    let published_copy = tx.query("select p.id from operations p join tasks t on t.id = p.target_id and t.parent_id is null
        where p.kind = 'tasks.publish' and p.target_type = 'task_group' and json_extract(p.input,'$.workspace') is not null
            and lower(json_extract(p.input,'$.repository')) = lower(?) and (
                (p.status = 'succeeded' and json_extract(p.result,'$.pull_request_number') = ?)
                or json_extract(p.input,'$.branch') = ?) limit 1")
        .bind(repo).bind(number).bind(head).scalar::<i64>().await?;
    if published_copy.is_some() {
        return Ok(Some(copy_refusal()));
    }
    let watched = tx.query("select id from tasks where parent_id is null and project_id = ? and watched_pr_number = ?
        and watched_pr_completion is null and status not in ('completed','failed','cancelled') limit 1")
        .bind(project).bind(number).scalar::<i64>().await?;
    if watched.is_some() {
        return Ok(Some(conflict(
            "project.pr_in_task_group",
            "A Task group watches this pull request; merge it with task:pr-merge.",
        )));
    }
    if !after_read {
        return Ok(None);
    }
    let branch = head
        .and_then(|head| head.strip_prefix("task-"))
        .and_then(|id| {
            id.parse::<i64>()
                .ok()
                .filter(|n| *n > 0 && n.to_string() == id)
        });
    #[derive(laravel::db::FromRow)]
    struct Group {
        project_id: i64,
        origin: Option<String>,
        copy: bool,
    }
    let group = tx.query("select t.project_id, project.repository_url as origin,
        (exists(select 1 from instances i join instance_runtimes runtime on runtime.instance_id = i.id and runtime.node_id = i.node_id
            where t.taskable_type = 'instance' and i.id = t.taskable_id and i.project_id = t.project_id and i.task_workspace_owner_id = t.id)
        or exists(select 1 from operations c where c.kind = 'tasks.publish' and c.target_type = 'task_group'
            and c.target_id = t.id and json_extract(c.input,'$.workspace') is not null)) as copy
        from tasks t join projects project on project.id = t.project_id where t.parent_id is null and t.id = ?")
        .bind(branch).select_one_as::<Group>().await?;
    let other = || {
        conflict(
            "project.pr_of_other_project",
            "This pull request belongs to a task group of another Project on the same repository; that Project merges it, or a person on GitHub.",
        )
    };
    if let Some(group) = group {
        let origin = group
            .origin
            .as_deref()
            .map(repository)
            .transpose()?
            .flatten();
        if group.project_id == project
            || origin
                .as_deref()
                .zip(repo)
                .is_some_and(|(origin, repo)| origin.eq_ignore_ascii_case(repo))
        {
            if group.copy {
                return Ok(Some(copy_refusal()));
            }
            if group.project_id != project {
                return Ok(Some(other()));
            }
        }
    }
    let other_publish = tx.query("select p.id from operations p join tasks t on t.id = p.target_id and t.parent_id is null
        where p.kind = 'tasks.publish' and p.target_type = 'task_group' and p.status = 'succeeded' and t.project_id <> ?
            and lower(json_extract(p.input,'$.repository')) = lower(?) and json_extract(p.result,'$.pull_request_number') = ? limit 1")
        .bind(project).bind(repo).bind(number).scalar::<i64>().await?;
    Ok(other_publish.is_some().then(other))
}

fn parse(body: &[u8]) -> Result<(i64, String), Answer> {
    let fields = strict_body(body, &["pull_request", "head_sha"], false)?;
    let mut errors = serde_json::Map::new();
    let number = fields.get("pull_request").and_then(|value| {
        value.as_i64().or_else(|| {
            value.as_str().and_then(|value| {
                let value = value.trim().trim_start_matches('+');
                value
                    .parse::<i64>()
                    .ok()
                    .filter(|parsed| parsed.to_string() == value)
            })
        })
    });
    let missing = |field: &str| {
        fields.get(field).is_none_or(|value| {
            value.is_null()
                || value.as_str().is_some_and(|value| value.trim().is_empty())
                || value.as_array().is_some_and(Vec::is_empty)
                || value.as_object().is_some_and(serde_json::Map::is_empty)
        })
    };
    if missing("pull_request") {
        errors.insert(
            "pull_request".into(),
            json!(["The pull request field is required."]),
        );
    } else if number.is_none() {
        errors.insert(
            "pull_request".into(),
            json!(["The pull request field must be an integer."]),
        );
    } else if number.is_some_and(|number| number < 1) {
        errors.insert(
            "pull_request".into(),
            json!(["The pull request field must be at least 1."]),
        );
    }
    let head = fields.get("head_sha").and_then(Value::as_str);
    if missing("head_sha") {
        errors.insert(
            "head_sha".into(),
            json!(["The head sha field is required."]),
        );
    } else if head.is_none() {
        errors.insert(
            "head_sha".into(),
            json!([
                "The head sha field must be a string.",
                "The head sha field format is invalid."
            ]),
        );
    } else if !head.is_some_and(|head| {
        head.len() == 40
            && head
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }) {
        errors.insert(
            "head_sha".into(),
            json!(["The head sha field format is invalid."]),
        );
    }
    if !errors.is_empty() {
        return Err(validation(Value::Object(errors)));
    }
    Ok((
        number.expect("validated pull request"),
        head.expect("validated head").to_owned(),
    ))
}

fn validation(details: Value) -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        "The request data is invalid.",
        details,
    )
}

fn conflict(code: &'static str, detail: &str) -> Answer {
    error(StatusCode::CONFLICT, code, detail, json!({}))
}

fn unavailable() -> Answer {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "project.gateway_unavailable",
        "The Gateway could not reach the handler for this family.",
        json!({}),
    )
}

fn missing() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!({}),
    )
}

fn unhandled() -> Answer {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "gateway.unhandled",
        "The gateway could not complete the request.",
        json!({}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_pull_request_number_and_exact_head() {
        let head = "b".repeat(40);
        let payload = json!({"pull_request": "3", "head_sha": head});
        assert_eq!(parse(payload.to_string().as_bytes()), Ok((3, head)));
        let extra =
            parse(br#"{"pull_request":1,"head_sha":"bad","url":"irrelevant"}"#).unwrap_err();
        assert_eq!(
            extra.1["error"]["details"]["body"],
            json!(["The request body contains unsupported top-level keys."])
        );
        let invalid = parse(br#"{"pull_request":0,"head_sha":"bad"}"#).unwrap_err();
        assert_eq!(
            invalid.1["error"]["details"]["pull_request"],
            json!(["The pull request field must be at least 1."])
        );
        assert_eq!(
            invalid.1["error"]["details"]["head_sha"],
            json!(["The head sha field format is invalid."])
        );
    }
}
