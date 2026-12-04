//! Credential-worker completion for `POST /api/v1/tasks/{task}/complete`.

use laravel::{
    axum::{
        http::{StatusCode, header},
        response::{IntoResponse, Response},
    },
    db::AnyTransaction,
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    activity_http::{self, Answer, NodeRow, admission_transaction, error, gateway_db},
    credential_admission::{
        project_merge::{self, API, ReadRepository},
        task_final_review,
    },
    engine,
};

use super::{
    instance_admission::stage_group,
    task_copy_cancel, task_execution_lock,
    task_group_cancel::extension_refusal,
    task_live_cancel::LiveCancel,
    task_operation_stop,
    task_subtask_cancel::{Assistance, TaskData, apply_assistance},
};

const REMOVAL_FAILED_PREFIX: &str = "Workspace removal failed: ";

#[derive(laravel::db::FromRow)]
struct GroupRow {
    id: i64,
    project_id: i64,
    project_slug: String,
    project_code: String,
    repository_url: Option<String>,
    default_branch: Option<String>,
    merge_check: Option<String>,
    source_access: Option<String>,
    handoffs_gated: bool,
    review_and_merge: bool,
    project_pr_mode: Option<String>,
    task_implementer_provider: Option<String>,
    task_implementer_model: Option<String>,
    task_implementer_effort: Option<String>,
    task_reviewer_provider: Option<String>,
    task_reviewer_model: Option<String>,
    task_reviewer_effort: Option<String>,
    taskable_type: Option<String>,
    taskable_id: Option<i64>,
    title: String,
    brief: String,
    status: String,
    mode: Option<String>,
    orchestration: Option<String>,
    review_mode: Option<String>,
    preview: bool,
    current_recipe: bool,
    reviewer_agent_thread_id: Option<i64>,
    pr_url: Option<String>,
    watched_pr_url: Option<String>,
    watched_pr_number: Option<i64>,
    watched_pr_state: Option<String>,
    watched_pr_completion: Option<String>,
    pr_branch: Option<String>,
    merge_status: Option<String>,
    merge_reason: Option<String>,
    merged_sha: Option<String>,
    assistance_requested: bool,
    assistance_kind: Option<String>,
    assistance_question: Option<String>,
    assistance_reason: Option<String>,
    capacity_wait_reason: Option<String>,
    implementer_agent_provider: Option<String>,
    implementer_agent_model: Option<String>,
    implementer_agent_effort: Option<String>,
    reviewer_agent_provider: Option<String>,
    reviewer_agent_model: Option<String>,
    reviewer_agent_effort: Option<String>,
    pr_mode: Option<String>,
    issue_number: Option<i64>,
    tokens: Option<i64>,
    line_diff: Option<i64>,
    lines_added: Option<i64>,
    lines_deleted: Option<i64>,
    duration_ms: Option<i64>,
    questions: i64,
    escalations: i64,
    pr_opened_at: Option<String>,
    deployed_at: Option<String>,
}

struct PullInfo {
    state: String,
    merged_at: Option<String>,
    created_at: Option<String>,
}

pub(crate) async fn admit(caller: i64, group: i64, id: &str) -> laravel::Result<Response> {
    let reply = |(status, body, _): Answer| activity_http::respond(status, id, body);
    let store = gateway_db()?;
    let Some(caller) = store
        .query("select id, name from nodes where id=? and status='active'")
        .bind(caller)
        .select_one_as::<NodeRow>()
        .await?
    else {
        return Ok(reply(error(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "The caller is not an active WireGuard peer.",
            json!([]),
        )));
    };
    if let Some(answer) = activity_http::gateway_access(&caller).await? {
        return Ok(reply(answer));
    }
    if let Some(answer) = extension_refusal().await? {
        return Ok(reply(answer));
    }

    let Some(_execution) = task_execution_lock::acquire(group, false).await? else {
        return Ok(reply(error(
            StatusCode::CONFLICT,
            "tasks.workspace_waiting",
            "Another admitted task operation is still recording its result.",
            json!([]),
        )));
    };

    let mut snapshot = store.begin().await?;
    let Some(row) = load_group_row(&mut snapshot, group).await? else {
        return Ok(reply(missing()));
    };
    let copy_id = owned_copy_id(&mut snapshot, &row).await?;
    snapshot.commit().await?;

    let mut carried = false;
    let mut ended: Option<PullInfo> = None;
    let mut published_commit: Option<String> = None;
    let active = matches!(row.status.as_str(), "running" | "reviewing");

    if row.status == "backlog" {
        let mut tx = store.begin().await?;
        let commit = match parked_publication(&mut tx, &row, copy_id).await? {
            Ok(commit) => commit,
            Err(refusal) => return Ok(reply(refusal)),
        };
        crate::credential_admission::task_deadline::commit(tx).await?;
        match ended_pull_request(&row, Some(&commit)).await? {
            Ok(pull) => {
                published_commit = Some(commit);
                ended = pull;
            }
            Err(refusal) => return Ok(reply(refusal)),
        }
    } else if active {
        match ended_pull_request(&row, None).await? {
            Ok(pull) => ended = pull,
            Err(not_ended) => {
                if let Some(refusal) = assert_carried(&row, copy_id, not_ended).await? {
                    return Ok(reply(refusal));
                }
                carried = true;
            }
        }
    } else if !matches!(
        row.status.as_str(),
        "completed" | "settling" | "waiting_for_review"
    ) {
        return Ok(reply(not_ready("status")));
    }

    let review = task_final_review::assert_on_origin(group).await?;
    if review.0 != StatusCode::OK {
        return Ok(reply(review));
    }

    if row.status != "completed"
        && let Some(instance_id) = copy_id
    {
        let workspace = task_copy_cancel::workspace(group, instance_id).await?;
        if let Some(refusal) = task_copy_cancel::refuse_discard(&workspace, false) {
            return Ok(reply(refusal));
        }
    }

    if let Some(pull) = &ended {
        let mut tx = store.begin().await?;
        if let Some(refusal) =
            record_ended_pull_request(&mut tx, &row, pull, published_commit.as_deref()).await?
        {
            return Ok(reply(refusal));
        }
        crate::credential_admission::task_deadline::commit(tx).await?;
    }

    if published_commit.is_none()
        && let Some(refusal) = task_operation_stop::stop_open(group, None).await?
    {
        return Ok(reply(refusal));
    }

    if active && let Some(refusal) = complete_open_subtasks(group, carried).await? {
        return Ok(reply(refusal));
    }

    let mut snapshot = store.begin().await?;
    let Some(current) = load_group_row(&mut snapshot, group).await? else {
        return Ok(reply(missing()));
    };
    snapshot.commit().await?;

    let removed = remove_or_finish(&caller, &current, id).await?;

    let mut tx = store.begin().await?;
    tx.query("update tasks set id=id where 0")
        .statement()
        .await?;
    let now = engine::now();
    if current.status != "completed" {
        end_open_work(&mut tx, group, &now).await?;
        if removed {
            tx.query(
                "update tasks set status='completed', taskable_type=null, taskable_id=null,
                 settled_at=coalesce(settled_at, ?), updated_at=? where id=?",
            )
            .bind(&now)
            .bind(&now)
            .bind(group)
            .statement()
            .await?;
        } else {
            tx.query(
                "update tasks set status='completed', settled_at=coalesce(settled_at, ?),
                 updated_at=? where id=?",
            )
            .bind(&now)
            .bind(&now)
            .bind(group)
            .statement()
            .await?;
        }
    } else if removed && current.taskable_id.is_some() {
        let exists = tx
            .query("select 1 from instances where id=?")
            .bind(current.taskable_id)
            .scalar::<i64>()
            .await?
            .is_some();
        if !exists {
            tx.query(
                "update tasks set taskable_type=null, taskable_id=null, updated_at=? where id=?",
            )
            .bind(&now)
            .bind(group)
            .statement()
            .await?;
        }
    }
    let data = read_group_data(&mut tx, group).await?;
    if data.status != row.status
        || data.taskable_id != row.taskable_id
        || data.assistance_requested != row.assistance_requested
        || data.assistance_kind != row.assistance_kind
        || data.assistance_reason != row.assistance_reason
        || data.assistance_question != row.assistance_question
    {
        stage_group(&mut tx, group, false).await?;
    }
    let body = crate::php_json::encode_ordered(&Envelope {
        data,
        meta: Meta { request_id: id },
    })?;
    crate::credential_admission::task_deadline::commit(tx).await?;

    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE.as_str(), "application/json"),
            ("x-orbit-request-id", id),
        ],
        body,
    )
        .into_response())
}

async fn owned_copy_id(
    tx: &mut AnyTransaction<'_>,
    row: &GroupRow,
) -> laravel::Result<Option<i64>> {
    let Some(taskable_id) = row.taskable_id else {
        return Ok(None);
    };
    if !matches!(
        row.taskable_type.as_deref(),
        Some("instance" | "App\\Models\\Instance")
    ) {
        return Ok(None);
    }
    tx.query(
        "select i.id from instances i
         join instance_runtimes r on r.instance_id=i.id and r.node_id=i.node_id
         where i.id=? and i.task_workspace_owner_id=? and i.project_id=?",
    )
    .bind(taskable_id)
    .bind(row.id)
    .bind(row.project_id)
    .scalar::<i64>()
    .await
}

async fn parked_publication(
    tx: &mut AnyTransaction<'_>,
    row: &GroupRow,
    copy_id: Option<i64>,
) -> laravel::Result<Result<String, Answer>> {
    let Some(instance_id) = copy_id else {
        return Ok(Err(not_ready("status")));
    };
    if row.status != "backlog" {
        return Ok(Err(not_ready("status")));
    }
    let child_statuses = tx
        .query("select status from tasks where parent_id=? and type is not 'work'")
        .bind(row.id)
        .select_as::<(String,)>()
        .await?;
    if child_statuses.is_empty()
        || !child_statuses
            .iter()
            .all(|(s,)| matches!(s.as_str(), "completed" | "failed" | "cancelled"))
    {
        return Ok(Err(not_ready("status")));
    }
    for (target_type, target_id) in [("task_group", row.id), ("instance", instance_id)] {
        let holder = tx
            .query(
                "select id from operations where lock_key=?
                 or (target_type=? and target_id=? and status in ('queued','running'))
                 order by id limit 1",
            )
            .bind(format!("{target_type}:{target_id}"))
            .bind(target_type)
            .bind(target_id)
            .scalar::<i64>()
            .await?;
        if let Some(op_id) = holder {
            return Ok(Err(error(
                StatusCode::CONFLICT,
                "operation.target_busy",
                "An Operation still holds the task group or its copy. Retry when it releases the target.",
                json!({"operation_id": op_id}),
            )));
        }
    }
    let Some(commit) = watched_publication_commit(tx, row).await? else {
        return Ok(Err(not_ready("publication")));
    };
    Ok(Ok(commit))
}

async fn watched_publication_commit(
    tx: &mut AnyTransaction<'_>,
    row: &GroupRow,
) -> laravel::Result<Option<String>> {
    let Some(pr_url) = row.pr_url.as_deref() else {
        return Ok(None);
    };
    if row.watched_pr_url.as_deref() != Some(pr_url) {
        return Ok(None);
    }
    let url = tx
        .query(
            "select json_extract(result, '$.pull_request_url') from operations
             where kind='tasks.publish' and target_type='task_group' and target_id=?
               and status='succeeded' and json_extract(result, '$.pull_request_url') is not null
             order by id desc limit 1",
        )
        .bind(row.id)
        .scalar::<String>()
        .await?;
    let commit = tx
        .query(
            "select json_extract(result, '$.commit') from operations
             where kind='tasks.publish' and target_type='task_group' and target_id=?
               and status='succeeded'
             order by id desc limit 1",
        )
        .bind(row.id)
        .scalar::<String>()
        .await?;
    if url.as_deref() == Some(pr_url) {
        Ok(commit.filter(|c| !c.is_empty()))
    } else {
        Ok(None)
    }
}

async fn ended_pull_request(
    row: &GroupRow,
    published_commit: Option<&str>,
) -> laravel::Result<Result<Option<PullInfo>, Answer>> {
    if published_commit.is_none()
        && matches!(
            row.watched_pr_completion.as_deref(),
            Some("merged" | "closed")
        )
    {
        return Ok(Ok(None));
    }
    let reason = if published_commit.is_none() {
        "pull_request_not_ended"
    } else {
        "publication_not_merged"
    };
    let Some(origin) = row.repository_url.as_deref() else {
        return Ok(Err(not_ready(reason)));
    };
    let Some(repo_name) = project_merge::repository(origin)? else {
        return Ok(Err(not_ready(reason)));
    };
    let Some(url) = row.watched_pr_url.as_deref() else {
        return Ok(Err(not_ready(reason)));
    };
    let Some(number) = pull_request_number(&repo_name, url) else {
        return Ok(Err(not_ready(reason)));
    };
    let Some((client, jwt)) = project_merge::app_client().await? else {
        return Ok(Err(not_ready(reason)));
    };
    let Some(repo) = ReadRepository::open(&client, API, &jwt, &repo_name).await else {
        return Ok(Err(not_ready(reason)));
    };
    let Some(token) = repo.grant("pull_requests").await else {
        return Ok(Err(not_ready(reason)));
    };
    let Some(pull) =
        project_merge::send(client.get(format!("{}/pulls/{number}", repo.base)), &token).await
    else {
        return Ok(Err(not_ready(reason)));
    };
    let state = if pull["merged"] == true || pull["merged_at"].is_string() {
        "merged"
    } else if pull["state"] == "closed" {
        "closed"
    } else {
        "open"
    };
    let base_ref = pull["base"]["ref"].as_str().map(str::to_owned);
    let head_sha = pull["head"]["sha"].as_str().map(str::to_owned);
    let merged_at = pull["merged_at"].as_str().map(normalize_github_ts);
    let created_at = pull["created_at"].as_str().map(normalize_github_ts);

    let ready = match published_commit {
        None => matches!(state, "merged" | "closed"),
        Some(commit) => {
            if state != "merged"
                || row.default_branch.is_none()
                || base_ref.as_deref() != row.default_branch.as_deref()
            {
                false
            } else if let Some(head) = head_sha.as_deref() {
                if head == commit {
                    true
                } else if let Some(contents_token) = repo.grant("contents").await {
                    let cmp = project_merge::send(
                        client.get(format!("{}/compare/{commit}...{head}", repo.base)),
                        &contents_token,
                    )
                    .await;
                    cmp.as_ref()
                        .and_then(|v| v["status"].as_str())
                        .is_some_and(|s| matches!(s, "ahead" | "identical"))
                } else {
                    false
                }
            } else {
                false
            }
        }
    };
    if !ready {
        return Ok(Err(not_ready(reason)));
    }
    Ok(Ok(Some(PullInfo {
        state: state.to_owned(),
        merged_at,
        created_at,
    })))
}

fn pull_request_number(repository: &str, url: &str) -> Option<i64> {
    let prefix = format!("https://github.com/{repository}/pull/");
    let tail = url
        .get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(&prefix))
        .map(|_| &url[prefix.len()..])?;
    if tail.is_empty() || !tail.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    tail.parse::<i64>().ok().filter(|n| *n > 0)
}

fn normalize_github_ts(raw: &str) -> String {
    raw.parse::<jiff::Timestamp>()
        .map(|ts| ts.strftime("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|_| raw.to_owned())
}

async fn assert_carried(
    row: &GroupRow,
    copy_id: Option<i64>,
    not_ended: Answer,
) -> laravel::Result<Option<Answer>> {
    let Some(instance_id) = copy_id else {
        return Ok(Some(not_ended));
    };
    let read = crate::families::instance::workspace_read::read(instance_id, &[]).await?;
    let head = read["head_commit"].as_str();
    let store = gateway_db()?;
    let sync = store
        .query(
            "select result from operations
             where kind='tasks.sync' and target_type='task_group' and target_id=?
               and status='succeeded' order by id desc limit 1",
        )
        .bind(row.id)
        .scalar::<String>()
        .await?;
    let work = sync
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.get("work").cloned());
    let Some(work) = work.filter(|w| {
        w["head"].is_string() && w["empty"].is_boolean() && w["paths"]["count"].as_i64().is_some()
    }) else {
        return Ok(Some(not_ready("work_unread")));
    };
    if head.is_none() || work["head"].as_str() != head {
        return Ok(Some(not_ready("work_unread")));
    }
    if work["paths"]["count"].as_i64().unwrap_or(0) > 0 {
        return Ok(Some(not_ready("work_not_on_default")));
    }
    if work["empty"] == true {
        return Ok(Some(not_ready("work_empty")));
    }
    Ok(None)
}

async fn record_ended_pull_request(
    tx: &mut AnyTransaction<'_>,
    initial: &GroupRow,
    pull: &PullInfo,
    parked_commit: Option<&str>,
) -> laravel::Result<Option<Answer>> {
    tx.query("update tasks set id=id where 0")
        .statement()
        .await?;
    let Some(locked) = load_group_row(tx, initial.id).await? else {
        return Ok(Some(missing()));
    };
    if locked.watched_pr_url != initial.watched_pr_url {
        return Ok(Some(not_ready("status")));
    }
    let now = engine::now();
    if let Some(commit) = parked_commit {
        let copy_id = owned_copy_id(tx, &locked).await?;
        let recheck = parked_publication(tx, &locked, copy_id).await?;
        if locked.taskable_id != initial.taskable_id
            || !matches!(recheck, Ok(ref found) if found == commit)
        {
            return Ok(Some(not_ready("publication")));
        }
        let merged_at = if pull.state == "merged" {
            pull.merged_at.as_deref()
        } else {
            None
        };
        tx.query(
            "update tasks set status='completed', settled_at=coalesce(settled_at, ?),
             watched_pr_state=?, watched_pr_completion=?,
             merged_at=coalesce(merged_at, ?), pr_opened_at=coalesce(pr_opened_at, ?),
             updated_at=? where id=?",
        )
        .bind(&now)
        .bind(&pull.state)
        .bind(&pull.state)
        .bind(merged_at)
        .bind(pull.created_at.as_deref())
        .bind(&now)
        .bind(locked.id)
        .statement()
        .await?;
        return Ok(None);
    }
    if !matches!(locked.status.as_str(), "running" | "reviewing") {
        return Ok(Some(not_ready("status")));
    }
    if locked.watched_pr_completion.is_some() {
        return Ok(None);
    }
    let merged_at = if pull.state == "merged" {
        pull.merged_at.as_deref()
    } else {
        None
    };
    tx.query(
        "update tasks set watched_pr_state=?, watched_pr_completion=?,
         merged_at=coalesce(merged_at, ?), pr_opened_at=coalesce(pr_opened_at, ?),
         updated_at=? where id=?",
    )
    .bind(&pull.state)
    .bind(&pull.state)
    .bind(merged_at)
    .bind(pull.created_at.as_deref())
    .bind(&now)
    .bind(locked.id)
    .statement()
    .await?;
    Ok(None)
}

async fn complete_open_subtasks(group: i64, carried: bool) -> laravel::Result<Option<Answer>> {
    let store = gateway_db()?;
    let running_checks = store
        .query(
            "select c.pid, coalesce(c.process_started, '') from task_checks c
             join tasks t on t.id=c.task_id
             where t.parent_id=? and t.type is not 'work'
               and t.status in ('running','reviewing') and c.status='running'
             order by t.id, c.id",
        )
        .bind(group)
        .select_as::<(Option<i64>, String)>()
        .await?;
    for (pid, started) in running_checks {
        if pid.unwrap_or(0) < 1 || started.trim().is_empty() {
            return Ok(Some(error(
                StatusCode::BAD_GATEWAY,
                "tasks.subtask_interrupt_failed",
                "The subtask remains running because its implementer or check could not be stopped: The running check has no recorded process identity; its start may have been interrupted.",
                json!([]),
            )));
        }
    }

    let mut tx = store.begin().await?;
    tx.query("update tasks set id=id where 0")
        .statement()
        .await?;
    let Some((status, pr_completion)) = tx
        .query("select status, watched_pr_completion from tasks where parent_id is null and id=?")
        .bind(group)
        .select_one_as::<(String, Option<String>)>()
        .await?
    else {
        return Ok(Some(missing()));
    };
    if status == "completed" {
        crate::credential_admission::task_deadline::commit(tx).await?;
        return Ok(None);
    }
    if !matches!(status.as_str(), "running" | "reviewing")
        || (!carried && !matches!(pr_completion.as_deref(), Some("merged" | "closed")))
    {
        return Ok(Some(not_ready("status")));
    }
    let now = engine::now();
    tx.query(
        "update task_checks set status='cancelled', finished_at=?, updated_at=?
         where status='running' and task_id in (
             select id from tasks where parent_id=? and type is not 'work'
               and status in ('todo','running','reviewing')
         )",
    )
    .bind(&now)
    .bind(&now)
    .bind(group)
    .statement()
    .await?;
    tx.query(
        "update tasks set status='cancelled', completion_summary='Cancelled by operator.', updated_at=?
         where parent_id=? and type is not 'work' and status in ('todo','running','reviewing')",
    )
    .bind(&now)
    .bind(group)
    .statement()
    .await?;
    tx.query(
        "update tasks set status='completed', settled_at=coalesce(settled_at, ?), updated_at=?
         where id=?",
    )
    .bind(&now)
    .bind(&now)
    .bind(group)
    .statement()
    .await?;
    crate::credential_admission::task_deadline::commit(tx).await?;
    Ok(None)
}

async fn end_open_work(tx: &mut AnyTransaction<'_>, group: i64, now: &str) -> laravel::Result<()> {
    let Some(work_id) = tx
        .query(
            "select id from tasks where parent_id=? and type='work'
             and status in ('todo','running','reviewing') order by id limit 1",
        )
        .bind(group)
        .scalar::<i64>()
        .await?
    else {
        return Ok(());
    };
    tx.query(
        "update task_checks set status='cancelled', finished_at=?, updated_at=?
         where task_id=? and status='running'",
    )
    .bind(now)
    .bind(now)
    .bind(work_id)
    .statement()
    .await?;
    tx.query(
        "update tasks set status='cancelled', completion_summary='Cancelled by operator.', updated_at=?
         where id=?",
    )
    .bind(now)
    .bind(work_id)
    .statement()
    .await?;
    Ok(())
}

/// Remove the workspace if owned. Returns true when no workspace remains (or was removed),
/// false when an `instance.destroy` is waiting or removal failed (in which case assistance was recorded).
async fn remove_or_finish(
    caller: &NodeRow,
    row: &GroupRow,
    request_id: &str,
) -> laravel::Result<bool> {
    let store = gateway_db()?;
    let workspace = store
        .query(
            "select i.id, exists(select 1 from instance_runtimes r where r.instance_id=i.id)
             from instances i where i.task_workspace_owner_id=? order by i.id limit 1",
        )
        .bind(row.id)
        .select_one_as::<(i64, bool)>()
        .await?;

    let Some((instance_id, has_runtime)) = workspace else {
        finish_removal(row, request_id).await?;
        return Ok(true);
    };

    if !has_runtime {
        record_removal_failure(
            row.id,
            "This workspace is no task copy. Task VMs and their release are removed, so Orbit cannot remove it.",
            request_id,
        )
        .await?;
        return Ok(false);
    }

    let open_destroy = store
        .query(
            "select id from operations where kind='instance.destroy' and target_type='instance'
             and target_id=? and status not in ('succeeded','failed','cancelled','interrupted')
             order by id limit 1",
        )
        .bind(instance_id)
        .scalar::<i64>()
        .await?;
    if open_destroy.is_some() {
        // Reuses the open destroy (`TaskWorkspaceWaiting`): no failure recorded, group keeps taskable_id.
        return Ok(false);
    }

    let live = match LiveCancel::read(row.id, row.project_id, instance_id).await {
        Ok(Some(live)) => live,
        Ok(None) => {
            record_removal_failure(row.id, "This workspace is no task copy.", request_id).await?;
            return Ok(false);
        }
        Err(err) => {
            record_removal_failure(row.id, &err.to_string(), request_id).await?;
            return Ok(false);
        }
    };
    let prepared = match live.prepare(caller.id, request_id).await {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(refusal)) => {
            let message = refusal.1["error"]["message"]
                .as_str()
                .unwrap_or("Workspace removal failed.");
            record_removal_failure(row.id, message, request_id).await?;
            return Ok(false);
        }
        Err(err) => {
            record_removal_failure(row.id, &err.to_string(), request_id).await?;
            return Ok(false);
        }
    };
    let mut tx = admission_transaction().await?;
    match live
        .record_standalone_destroy(&mut tx, prepared, "tasks", None)
        .await
    {
        Ok(Ok(_operation)) => {
            crate::credential_admission::task_deadline::commit(tx).await?;
            // Waiting for the admitted destroy (`TaskWorkspaceWaiting`): no failure recorded.
            Ok(false)
        }
        Ok(Err(refusal)) => {
            tx.rollback().await?;
            let message = refusal.1["error"]["message"]
                .as_str()
                .unwrap_or("Workspace removal failed.");
            record_removal_failure(row.id, message, request_id).await?;
            Ok(false)
        }
        Err(err) => {
            tx.rollback().await?;
            record_removal_failure(row.id, &err.to_string(), request_id).await?;
            Ok(false)
        }
    }
}

async fn finish_removal(row: &GroupRow, request_id: &str) -> laravel::Result<()> {
    let store = gateway_db()?;
    let has_commit_check = store
        .query(
            "select 1 from task_checks c join tasks t on t.id=c.task_id
             where t.parent_id=? and c.commit_sha is not null limit 1",
        )
        .bind(row.id)
        .scalar::<i64>()
        .await?
        .is_some();
    if has_commit_check && !delete_handoff_branch(row).await? {
        return Ok(());
    }
    let mut tx = admission_transaction().await?;
    let Some(previous) = tx
        .query(
            "select assistance_requested as requested, assistance_kind as kind,
             assistance_question as question, assistance_reason as reason
             from tasks where id=?",
        )
        .bind(row.id)
        .select_one_as::<Assistance>()
        .await?
    else {
        return Ok(());
    };
    if previous.requested && previous.kind.as_deref() == Some("removal_failure") {
        let now = engine::now();
        apply_assistance(
            &mut tx,
            row.id,
            row.id,
            &previous,
            &Assistance::default(),
            request_id,
            &now,
        )
        .await?;
    }
    crate::credential_admission::task_deadline::commit(tx).await?;
    Ok(())
}

async fn delete_handoff_branch(row: &GroupRow) -> laravel::Result<bool> {
    let Some(origin) = row.repository_url.as_deref() else {
        return Ok(false);
    };
    let Some(repo_name) = project_merge::repository(origin)? else {
        return Ok(false);
    };
    let Some((client, jwt)) = project_merge::app_client().await? else {
        return Ok(false);
    };
    let Some(repo) = ReadRepository::open(&client, API, &jwt, &repo_name).await else {
        return Ok(false);
    };
    let Some(token) = repo.grant_write("contents").await else {
        return Ok(false);
    };
    let branch = format!("task-{}-handoff", row.id);
    let Some(response) = project_merge::github_response(
        client.delete(format!("{}/git/refs/heads/{branch}", repo.base)),
        &token,
    )
    .await
    else {
        return Ok(false);
    };
    let status = response.status();
    if status.is_success() || status == StatusCode::NOT_FOUND {
        return Ok(true);
    }
    if status == StatusCode::UNPROCESSABLE_ENTITY {
        let body = response.text().await.unwrap_or_default();
        if body.contains("Reference does not exist") {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn record_removal_failure(
    group: i64,
    message: &str,
    request_id: &str,
) -> laravel::Result<()> {
    let mut tx = admission_transaction().await?;
    let Some(previous) = tx
        .query(
            "select assistance_requested as requested, assistance_kind as kind,
             assistance_question as question, assistance_reason as reason
             from tasks where id=?",
        )
        .bind(group)
        .select_one_as::<Assistance>()
        .await?
    else {
        return Ok(());
    };
    let next = Assistance {
        requested: true,
        kind: Some("removal_failure".to_owned()),
        question: None,
        reason: Some(format!("{REMOVAL_FAILED_PREFIX}{message}")),
    };
    if previous != next {
        let now = engine::now();
        apply_assistance(&mut tx, group, group, &previous, &next, request_id, &now).await?;
    }
    crate::credential_admission::task_deadline::commit(tx).await?;
    Ok(())
}

async fn load_group_row(
    tx: &mut AnyTransaction<'_>,
    group: i64,
) -> laravel::Result<Option<GroupRow>> {
    tx.query(
        "select t.id, t.project_id, p.slug as project_slug, p.code as project_code,
            p.repository_url, p.default_branch, p.merge_check, p.source_access,
            t.handoffs_gated, coalesce(p.review_and_merge, 0) as review_and_merge,
            p.task_pr_mode as project_pr_mode,
            p.task_implementer_provider, p.task_implementer_model, p.task_implementer_effort,
            p.task_reviewer_provider, p.task_reviewer_model, p.task_reviewer_effort,
            t.taskable_type, t.taskable_id, t.title, coalesce(t.brief, '') as brief,
            t.status, t.mode, t.orchestration, t.review_mode,
            coalesce(t.preview, 0) as preview, coalesce(t.current_recipe, 0) as current_recipe,
            t.reviewer_agent_thread_id, t.pr_url, t.watched_pr_url, t.watched_pr_number,
            t.watched_pr_state, t.watched_pr_completion, t.pr_branch, t.merge_status,
            t.merge_reason, t.merged_sha,
            coalesce(t.assistance_requested, 0) as assistance_requested,
            t.assistance_kind, t.assistance_question, t.assistance_reason,
            t.capacity_wait_reason,
            t.implementer_agent_provider, t.implementer_agent_model, t.implementer_agent_effort,
            t.reviewer_agent_provider, t.reviewer_agent_model, t.reviewer_agent_effort,
            t.pr_mode, t.issue_number, t.tokens, t.line_diff, t.lines_added, t.lines_deleted,
            t.duration_ms, coalesce(t.questions, 0) as questions,
            coalesce(t.escalations, 0) as escalations,
            strftime('%Y-%m-%dT%H:%M:%S+00:00', t.pr_opened_at) as pr_opened_at,
            strftime('%Y-%m-%dT%H:%M:%S+00:00', t.deployed_at) as deployed_at
         from tasks t join projects p on p.id=t.project_id
         where t.parent_id is null and t.id=?",
    )
    .bind(group)
    .select_one_as()
    .await
}

#[derive(Serialize)]
struct Envelope<'a> {
    data: TaskGroupData,
    meta: Meta<'a>,
}

#[derive(Serialize)]
struct Meta<'a> {
    request_id: &'a str,
}

#[derive(Serialize)]
struct TaskGroupData {
    id: i64,
    parent_id: Option<i64>,
    project_id: i64,
    project: String,
    project_code: String,
    taskable_type: Option<String>,
    taskable_id: Option<i64>,
    title: String,
    brief: String,
    status: String,
    reviewer_agent_thread_id: Option<i64>,
    pr_url: Option<String>,
    watched_pr_url: Option<String>,
    watched_pr_number: Option<i64>,
    watched_pr_state: Option<String>,
    assistance_requested: bool,
    assistance_kind: Option<String>,
    assistance_question: Option<String>,
    assistance_reason: Option<String>,
    implementer_model: Option<String>,
    reviewer_model: Option<String>,
    tokens: Option<i64>,
    line_diff: Option<i64>,
    lines_added: Option<i64>,
    lines_deleted: Option<i64>,
    duration_ms: Option<i64>,
    questions: i64,
    escalations: i64,
    subtasks: Vec<TaskData>,
    capacity_wait_reason: Option<String>,
    vm_power: Option<String>,
    preview: bool,
    current_recipe: bool,
    review: String,
    review_and_merge: Option<TaskReviewAndMergeData>,
    orchestration: String,
    mode: String,
    last_activity_at: Option<String>,
    preview_url: Option<String>,
    implementer_provider: Option<String>,
    implementer_effort: Option<String>,
    reviewer_provider: Option<String>,
    reviewer_effort: Option<String>,
    resolved_agents: ResolvedAgents,
    pr_mode: Option<String>,
    pr_mode_source: Option<String>,
    issue: Option<i64>,
    publication: Option<TaskPublicationData>,
    work: Option<TaskData>,
    work_review: Option<String>,
    pr_opened_at: Option<String>,
    deployed_at: Option<String>,
    todo_readiness: Option<Value>,
}

#[derive(Serialize)]
struct TaskReviewAndMergeData {
    enabled: bool,
    pr_branch: Option<String>,
    merge_status: Option<String>,
    merge_reason: Option<String>,
    merged_sha: Option<String>,
    reviewed_commits: Vec<TaskReviewedCommitData>,
}

#[derive(Serialize, laravel::db::FromRow)]
struct TaskReviewedCommitData {
    sha: String,
    source: String,
    review_task_id: Option<i64>,
    pushed_at: Option<String>,
    github_review_id: Option<i64>,
    recorded_at: String,
}

#[derive(Serialize)]
struct ResolvedAgents {
    implementer: ResolvedRole,
    reviewer: ResolvedRole,
}

#[derive(Serialize)]
struct ResolvedRole {
    provider: ResolvedValue,
    model: ResolvedValue,
    effort: ResolvedValue,
}

#[derive(Serialize)]
struct ResolvedValue {
    value: String,
    source: &'static str,
}

#[derive(Serialize)]
struct TaskPublicationData {
    mode: Option<String>,
    mode_source: Option<String>,
    state: &'static str,
    check_id: Option<i64>,
    commit: Option<String>,
    operation_id: Option<i64>,
    error_code: Option<String>,
    pr_text: Option<Value>,
}

async fn read_group_data(
    tx: &mut AnyTransaction<'_>,
    group: i64,
) -> laravel::Result<TaskGroupData> {
    let row = load_group_row(tx, group)
        .await?
        .ok_or_else(|| engine::fail("tasks.complete.group_missing"))?;

    let child_rows = tx
        .query(
            "select id, coalesce(type, 'implementation') from tasks
             where parent_id=? order by position, id",
        )
        .bind(group)
        .select_as::<(i64, String)>()
        .await?;
    let mut subtasks = Vec::new();
    let mut work: Option<TaskData> = None;
    let mut work_id_status: Option<(i64, String)> = None;
    for (child_id, child_type) in child_rows {
        let task = TaskData::read(tx, child_id).await?;
        if child_type == "work" {
            if work.is_none() {
                work_id_status = Some((child_id, task.status.clone()));
                work = Some(task);
            }
        } else {
            subtasks.push(task);
        }
    }

    let taskable_is_instance = match row.taskable_id {
        Some(instance_id)
            if matches!(
                row.taskable_type.as_deref(),
                Some("instance" | "App\\Models\\Instance")
            ) =>
        {
            tx.query("select 1 from instances where id=?")
                .bind(instance_id)
                .scalar::<i64>()
                .await?
                .is_some()
        }
        _ => false,
    };
    let taskable_type = if taskable_is_instance {
        Some("instance".to_owned())
    } else {
        row.taskable_type.clone()
    };

    let preview_url = if let Some(instance_id) = row.taskable_id.filter(|_| taskable_is_instance) {
        let owned = tx
            .query("select 1 from instances where id=? and task_workspace_owner_id=?")
            .bind(instance_id)
            .bind(group)
            .scalar::<i64>()
            .await?
            .is_some();
        if owned {
            let domain = tx
                .query(
                    "select r.domain from routes r
                     join route_targets rt on rt.route_id=r.id
                     where rt.instance_id=? and r.status in ('active','activating')
                     order by (r.web_root is not null), r.id limit 1",
                )
                .bind(instance_id)
                .scalar::<String>()
                .await?;
            domain.map(|d| format!("https://{d}"))
        } else {
            None
        }
    } else {
        None
    };

    let last_activity_at = read_last_activity(tx, group).await?;
    let (pr_mode, pr_mode_source) = resolve_pr_mode(&row);
    let has_copy = owned_copy_id(tx, &row).await?.is_some();
    let publication = if has_copy {
        Some(read_completed_publication(tx, &row, pr_mode.clone(), pr_mode_source.clone()).await?)
    } else {
        None
    };
    let review_and_merge = read_review_and_merge(tx, &row).await?;
    let work_review = match work_id_status {
        Some((work_id, ref status)) => Some(read_work_review(tx, &row, work_id, status).await?),
        None => None,
    };

    let resolved_agents = ResolvedAgents {
        implementer: resolve_role(
            "IMPLEMENTER",
            row.implementer_agent_provider.as_deref(),
            row.implementer_agent_model.as_deref(),
            row.implementer_agent_effort.as_deref(),
            row.task_implementer_provider.as_deref(),
            row.task_implementer_model.as_deref(),
            row.task_implementer_effort.as_deref(),
            ("claude", "claude-opus-5-5", "medium"),
        ),
        reviewer: resolve_role(
            "REVIEWER",
            row.reviewer_agent_provider.as_deref(),
            row.reviewer_agent_model.as_deref(),
            row.reviewer_agent_effort.as_deref(),
            row.task_reviewer_provider.as_deref(),
            row.task_reviewer_model.as_deref(),
            row.task_reviewer_effort.as_deref(),
            ("claude", "claude-opus-5-5", "high"),
        ),
    };

    Ok(TaskGroupData {
        id: row.id,
        parent_id: None,
        project_id: row.project_id,
        project: row.project_slug,
        project_code: row.project_code,
        taskable_type,
        taskable_id: row.taskable_id,
        title: row.title,
        brief: row.brief,
        status: row.status,
        reviewer_agent_thread_id: row.reviewer_agent_thread_id,
        pr_url: row.pr_url,
        watched_pr_url: row.watched_pr_url,
        watched_pr_number: row.watched_pr_number,
        watched_pr_state: row.watched_pr_state,
        assistance_requested: row.assistance_requested,
        assistance_kind: row.assistance_kind,
        assistance_question: row.assistance_question,
        assistance_reason: row.assistance_reason,
        implementer_model: row.implementer_agent_model,
        reviewer_model: row.reviewer_agent_model,
        tokens: row.tokens,
        line_diff: row.line_diff,
        lines_added: row.lines_added,
        lines_deleted: row.lines_deleted,
        duration_ms: row.duration_ms,
        questions: row.questions,
        escalations: row.escalations,
        subtasks,
        capacity_wait_reason: row.capacity_wait_reason,
        vm_power: None,
        preview: row.preview,
        current_recipe: row.current_recipe,
        review: row.review_mode.unwrap_or_else(|| "manual".to_owned()),
        review_and_merge,
        orchestration: row.orchestration.unwrap_or_else(|| "external".to_owned()),
        mode: row.mode.unwrap_or_else(|| "automatic".to_owned()),
        last_activity_at,
        preview_url,
        implementer_provider: row.implementer_agent_provider,
        implementer_effort: row.implementer_agent_effort,
        reviewer_provider: row.reviewer_agent_provider,
        reviewer_effort: row.reviewer_agent_effort,
        resolved_agents,
        pr_mode,
        pr_mode_source,
        issue: row.issue_number,
        publication,
        work,
        work_review,
        pr_opened_at: row.pr_opened_at,
        deployed_at: row.deployed_at,
        todo_readiness: None,
    })
}

async fn read_last_activity(
    tx: &mut AnyTransaction<'_>,
    group: i64,
) -> laravel::Result<Option<String>> {
    let row = tx
        .query(
            "select max(strftime('%Y-%m-%dT%H:%M:%S+00:00', created_at)),
                    max(strftime('%Y-%m-%dT%H:%M:%S+00:00', started_at)),
                    max(strftime('%Y-%m-%dT%H:%M:%S+00:00', finished_at))
             from operations where target_type='task_group' and target_id=?",
        )
        .bind(group)
        .select_one_as::<(Option<String>, Option<String>, Option<String>)>()
        .await?;
    Ok(row.and_then(|(c, s, f)| [c, s, f].into_iter().flatten().max()))
}

fn resolve_pr_mode(row: &GroupRow) -> (Option<String>, Option<String>) {
    if let Some(mode) = row.pr_mode.as_deref().filter(|m| !m.is_empty()) {
        return (Some(mode.to_owned()), Some("group".to_owned()));
    }
    if let Some(mode) = row.project_pr_mode.as_deref().filter(|m| !m.is_empty()) {
        return (Some(mode.to_owned()), Some("project".to_owned()));
    }
    let gateway = std::env::var("ORBIT_TASKS_PR_MODE")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "review_before_pr".to_owned());
    if matches!(gateway.as_str(), "review_before_pr" | "pr_when_done") {
        (Some(gateway), Some("gateway".to_owned()))
    } else {
        (None, None)
    }
}

async fn read_completed_publication(
    tx: &mut AnyTransaction<'_>,
    row: &GroupRow,
    mode: Option<String>,
    mode_source: Option<String>,
) -> laravel::Result<TaskPublicationData> {
    if row.pr_url.is_some() {
        let published = tx
            .query(
                "select id, input from operations
                 where kind='tasks.publish' and target_type='task_group' and target_id=?
                   and status='succeeded' order by id desc limit 1",
            )
            .bind(row.id)
            .select_one_as::<(i64, Option<String>)>()
            .await?;
        let (operation_id, check_id, commit) = extract_publish_meta(published);
        return Ok(TaskPublicationData {
            mode,
            mode_source,
            state: "published",
            check_id,
            commit,
            operation_id,
            error_code: None,
            pr_text: None,
        });
    }
    let running = tx
        .query(
            "select id, input from operations
             where kind='tasks.publish' and target_type='task_group' and target_id=?
               and status not in ('succeeded','failed','cancelled','interrupted')
             order by id desc limit 1",
        )
        .bind(row.id)
        .select_one_as::<(i64, Option<String>)>()
        .await?;
    if running.is_some() {
        let (operation_id, check_id, commit) = extract_publish_meta(running);
        return Ok(TaskPublicationData {
            mode,
            mode_source,
            state: "publishing",
            check_id,
            commit,
            operation_id,
            error_code: None,
            pr_text: None,
        });
    }
    // Completed groups are in TaskGroupStatus::endedStatuses(), so TaskGroupDone::check() is null -> "working".
    Ok(TaskPublicationData {
        mode,
        mode_source,
        state: "working",
        check_id: None,
        commit: None,
        operation_id: None,
        error_code: None,
        pr_text: None,
    })
}

fn extract_publish_meta(
    op: Option<(i64, Option<String>)>,
) -> (Option<i64>, Option<i64>, Option<String>) {
    let Some((id, input)) = op else {
        return (None, None, None);
    };
    let parsed = input
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    let check_id = parsed.as_ref().and_then(|v| v["check"].as_i64());
    let commit = parsed
        .as_ref()
        .and_then(|v| v["commit"].as_str().map(str::to_owned));
    (Some(id), check_id, commit)
}

async fn read_review_and_merge(
    tx: &mut AnyTransaction<'_>,
    row: &GroupRow,
) -> laravel::Result<Option<TaskReviewAndMergeData>> {
    let reviewed_commits = tx
        .query(
            "select sha, source, review_task_id,
                strftime('%Y-%m-%dT%H:%M:%S+00:00', pushed_at) as pushed_at,
                github_review_id,
                strftime('%Y-%m-%dT%H:%M:%S+00:00', created_at) as recorded_at
             from task_reviewed_commits where task_id=? order by id",
        )
        .bind(row.id)
        .select_as::<TaskReviewedCommitData>()
        .await?;
    let project_enabled = row.review_and_merge
        && row
            .merge_check
            .as_deref()
            .is_some_and(|c| !c.trim().is_empty())
        && row.source_access.as_deref() == Some("github_app");
    let incoming = row.pr_branch.as_deref().is_some_and(|b| !b.is_empty());
    let enabled = project_enabled || incoming;
    if !enabled
        && reviewed_commits.is_empty()
        && row.pr_branch.is_none()
        && row.merge_status.is_none()
    {
        return Ok(None);
    }
    Ok(Some(TaskReviewAndMergeData {
        enabled,
        pr_branch: row.pr_branch.clone(),
        merge_status: row.merge_status.clone(),
        merge_reason: row.merge_reason.clone(),
        merged_sha: row.merged_sha.clone(),
        reviewed_commits,
    }))
}

async fn read_work_review(
    tx: &mut AnyTransaction<'_>,
    row: &GroupRow,
    work_id: i64,
    work_status: &str,
) -> laravel::Result<String> {
    let turn = match row.reviewer_agent_thread_id {
        Some(thread_id) => {
            tx.query(
                "select status,
                    json_extract(input, '$.subtask'),
                    json_extract(input, '$.candidate'),
                    json_extract(result, '$.state'),
                    json_type(result, '$.ended')
                 from operations
                 where kind='tasks.copy_turn' and target_type='task_group' and target_id=?
                   and (json_extract(result, '$.agent_id')=? or json_extract(input, '$.thread_id')=?)
                 order by id desc limit 1",
            )
            .bind(row.id)
            .bind(thread_id)
            .bind(thread_id)
            .select_one_as::<(String, Option<i64>, Option<String>, Option<String>, Option<String>)>()
            .await?
        }
        None => None,
    };
    if let Some((ref status, _, _, _, _)) = turn
        && !matches!(
            status.as_str(),
            "succeeded" | "failed" | "cancelled" | "interrupted"
        )
    {
        return Ok("reviewing".to_owned());
    }
    if work_status != "completed" {
        return Ok("not_approved".to_owned());
    }
    let check = tx
        .query(
            "select id, status, commit_sha, approval_carried_from_check_id from task_checks
             where task_id=? and kind='handoff' order by id desc limit 1",
        )
        .bind(work_id)
        .select_one_as::<(i64, String, Option<String>, Option<i64>)>()
        .await?;
    let Some((check_id, check_status, commit_sha, carried_from)) = check else {
        return Ok("not_approved".to_owned());
    };
    if check_status != "passed" {
        return Ok("not_approved".to_owned());
    }
    let reviewed = matches!(
        turn,
        Some((ref status, Some(sub), ref candidate, Some(ref state), Some(ref ended)))
            if status == "succeeded"
                && sub == work_id
                && candidate == &commit_sha
                && state == "done"
                && ended == "true"
    );
    if reviewed
        || carried_from.is_some()
            && super::task_pr_admission::recorded_approval_valid(
                tx,
                row.id,
                row.handoffs_gated,
                check_id,
            )
            .await?
    {
        Ok("approved".to_owned())
    } else {
        Ok("not_approved".to_owned())
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_role(
    role_env: &str,
    group_provider: Option<&str>,
    group_model: Option<&str>,
    group_effort: Option<&str>,
    project_provider: Option<&str>,
    project_model: Option<&str>,
    project_effort: Option<&str>,
    defaults: (&str, &str, &str),
) -> ResolvedRole {
    let pick = |field_env: &str, group: Option<&str>, project: Option<&str>, default: &str| {
        if let Some(value) = group.filter(|v| !v.is_empty()) {
            return ResolvedValue {
                value: value.to_owned(),
                source: "group",
            };
        }
        if let Some(value) = project.filter(|v| !v.is_empty()) {
            return ResolvedValue {
                value: value.to_owned(),
                source: "project",
            };
        }
        let env_key = format!("ORBIT_TASKS_COPY_{role_env}_{field_env}");
        let value = std::env::var(&env_key)
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| default.to_owned());
        ResolvedValue {
            value,
            source: "gateway",
        }
    };
    ResolvedRole {
        provider: pick("PROVIDER", group_provider, project_provider, defaults.0),
        model: pick("MODEL", group_model, project_model, defaults.1),
        effort: pick("EFFORT", group_effort, project_effort, defaults.2),
    }
}

fn not_ready(reason: &str) -> Answer {
    error(
        StatusCode::CONFLICT,
        "tasks.not_settling",
        "The task group is not ready to complete.",
        json!({"reason": reason}),
    )
}

fn missing() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!([]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::Application;
    use laravel::axum::body::to_bytes;
    use laravel::config::{Env, database::ConnectionConfig};
    use laravel::db::sqlx::sqlite::SqliteConnectOptions;

    async fn setup_app() -> (tempfile::TempDir, Application) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway.sqlite");
        let app = Application::configure()
            .replace_env(Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    ConnectionConfig::sqlite(
                        SqliteConnectOptions::new()
                            .filename(&path)
                            .create_if_missing(true),
                    ),
                );
                config.database.default = "gateway".into();
            })
            .create();
        app.boot().await.unwrap();
        app.scope(async || {
            let db = gateway_db().unwrap();
            for sql in [
                "create table nodes (id integer primary key, name text, status text, wireguard_ip text, user text, ssh_host_key_type text, ssh_host_key text, ssh_host_fingerprint text)",
                "create table node_roles (id integer primary key, node_id integer, role text, status text)",
                "create table node_access (id integer primary key, consumer_node_id integer, serving_node_id integer)",
                "create table settings (id integer primary key, scope_type text, scope_id integer, key text, value text, is_secret integer not null default 0, created_at text, updated_at text, unique(scope_type, scope_id, key))",
                "create table projects (id integer primary key, slug text, code text, repository_url text, default_branch text, merge_check text, source_access text, review_and_merge integer not null default 0, task_pr_mode text, task_implementer_provider text, task_implementer_model text, task_implementer_effort text, task_reviewer_provider text, task_reviewer_model text, task_reviewer_effort text)",
                "create table tasks (id integer primary key, project_id integer, parent_id integer, position integer, taskable_type text, taskable_id integer, title text, brief text, deliverables text, status text, mode text, orchestration text, review_mode text, preview integer not null default 0, current_recipe integer not null default 0, implementer_agent_thread_id integer, reviewer_agent_thread_id integer, pr_url text, watched_pr_url text, watched_pr_number integer, watched_pr_state text, watched_pr_completion text, pr_branch text, merge_status text, merge_reason text, merged_sha text, handoffs_gated integer not null default 0, assistance_requested integer not null default 0, assistance_kind text, assistance_question text, assistance_reason text, capacity_wait_reason text, implementer_agent_provider text, implementer_agent_model text, implementer_agent_effort text, reviewer_agent_provider text, reviewer_agent_model text, reviewer_agent_effort text, pr_mode text, issue_number integer, tokens integer, line_diff integer, lines_added integer, lines_deleted integer, duration_ms integer, questions integer, escalations integer, type text, completion_summary text, fixup_problem text, pr_opened_at text, deployed_at text, settled_at text, auto_queued_at text, updated_at text)",
                "create table task_checks (id integer primary key, task_id integer, kind text, status text, started_at text, finished_at text, updated_at text, exit_code integer, changed_paths text, failed_step text, output text, commit_sha text, pid integer, process_started text, approval_carried_from_check_id integer, merge_facts text, review_receipt_operation_id integer, review_receipt text, pr_text_operation_id integer)",
                "create table task_comments (id integer primary key, task_group_id integer, type text, commit_sha text)",
                "create table task_reviewed_commits (id integer primary key, task_id integer, sha text, source text, review_task_id integer, pushed_at text, github_review_id integer, created_at text)",
                "create table instances (id integer primary key, project_id integer, node_id integer, name text, task_workspace_owner_id integer, checkout_path text, status text)",
                "create table instance_runtimes (id integer primary key, instance_id integer, node_id integer, incus_project text, container_name text, inner_volume text, clone_source_instance_id integer, workspace_baseline text)",
                "create table routes (id integer primary key, domain text, status text, web_root text)",
                "create table route_targets (id integer primary key, route_id integer, instance_id integer)",
                "create table operations (id integer primary key, kind text, target_type text, target_id integer, node_id integer, lock_key text, input text, write_nodes text, state text, result text, status text, error_code text, created_at text, started_at text, finished_at text, updated_at text, cancel_requested_at text, swamp_run_id text, operation_version integer, child_versions text, sequence integer, attempts integer, triggered_by text, request_id text, parent_operation_id integer)",
                "create table activity_log (id integer primary key, log_name text, description text, subject_type text, subject_id integer, properties text, request_id text, command text, status text, created_at text, updated_at text)",
                "create table rust_broadcast_outbox (event text, channel text, snapshot text)",
                "insert into nodes (id, name, status, wireguard_ip) values (1, 'gateway', 'active', '10.44.0.1'), (2, 'ungranted', 'active', '10.44.0.209')",
                "insert into node_roles (node_id, role, status) values (1, 'gateway', 'active')",
                "insert into settings (scope_type, scope_id, key, value, is_secret) values ('gateway', 0, 'extension.tasks.enabled', '1', 0)",
                "insert into projects (id, slug, code, repository_url, default_branch) values (2, 'webtest', 'WBT', 'https://github.com/example/webtest.git', 'main')",
            ] {
                db.query(sql).statement().await.unwrap();
            }
        })
        .await;
        (dir, app)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copy_destroy_admission_keeps_its_wal_snapshot_writable() -> laravel::Result<()> {
        use laravel::db::sqlx::{self, Connection, sqlite::SqliteConnection};
        use std::{sync::Mutex, time::Duration};

        let (dir, app) = setup_app().await;
        let mut other = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(dir.path().join("gateway.sqlite"))
                .busy_timeout(Duration::ZERO),
        )
        .await?;
        assert_eq!(
            sqlx::query_scalar::<_, String>("pragma journal_mode=wal")
                .fetch_one(&mut other)
                .await?,
            "wal"
        );

        app.scope(async || {
            let db = gateway_db()?;
            for sql in [
                "create table proof_warm_copies (task_id integer)",
                "create table processes (id integer, owner_type text, owner_id integer)",
                "create table operation_engine_steps (operation_id integer)",
                "create table route_withdrawal_holds (node_id integer, operation_id integer, created_at text)",
                "create table route_publication_holds (node_id integer, operation_id integer, lease_until text)",
                "create table rust_firewall_starts (operation_id integer)",
                "create table instance_removals (id text, requested_instance_id integer, kind text, force integer,
                    total integer, status text, native_intent text, route_withdrawn_at text, inventory_digest text,
                    failed_step text, error_code text, created_at text, updated_at text)",
                "create table instance_removal_members (instance_removal_id text, instance_id integer, node_id integer,
                    project_id integer, row_deleted_at text)",
                "insert into tasks (id, project_id, title, status, taskable_type, taskable_id)
                    values (10,2,'Retry removal','completed','instance',41)",
                "insert into instances (id, project_id, node_id, name, task_workspace_owner_id, status)
                    values (41,2,3,'copy',10,'removing')",
                "insert into instance_runtimes (instance_id, node_id, incus_project, container_name, clone_source_instance_id)
                    values (41,3,'orbit-instances','instance-41',40)",
                "insert into instance_removal_members values ('saved',41,3,2,null)",
            ] {
                db.query(sql).statement().await?;
            }
            let intent = json!({
                "removal_id":"saved", "instance_id":41, "project_id":2, "node_id":3, "name":"copy",
                "inventory_digest":"digest", "force":true, "additional_route_ids":[],
                "members":[{"instance_id":41,"project_id":2,"node_id":3,"name":"copy","position":0,"environment":"development"}],
                "native_destroy":{"ssh_execution":{}}, "direct_destroy":{"database":{"intent_id":15}}
            });
            db.query("insert into instance_removals (id, requested_instance_id, kind, force, total, status,
                native_intent, route_withdrawn_at, inventory_digest) values ('saved',41,'destroy',1,1,'failed',?,'earlier','digest')")
                .bind(intent.to_string()).statement().await?;

            // Commit an unrelated write on another connection after admission has read the copy
            // and just before it inserts the destroy. A deferred transaction loses its snapshot here.
            let (send, received) = std::sync::mpsc::channel();
            let other = Mutex::new(other);
            db.before_executing(move |query| {
                if query.sql.starts_with("insert into operations") {
                    let mut other = other.lock().unwrap();
                    let write = sqlx::query("insert into tasks (id) values (99)").execute(&mut *other);
                    let result = tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(write));
                    send.send(result).unwrap();
                }
                Ok(())
            });

            let mut tx = db.begin().await?;
            let row = load_group_row(&mut tx, 10).await?.unwrap();
            tx.commit().await?;
            let caller = NodeRow { id: 1, name: "gateway".into() };
            assert!(!remove_or_finish(&caller, &row, "complete").await?);
            let assistance = db.query("select assistance_reason from tasks where id=10")
                .scalar::<Option<String>>().await?;
            assert_eq!(assistance, Some(None));
            assert_eq!(db.query("select count(*) from operations where kind='instance.destroy'
                and target_id=41 and status='queued' and lock_key='instance:41'").scalar::<i64>().await?, Some(1));
            let refused = received.try_recv().unwrap().unwrap_err();
            assert_eq!(refused.as_database_error().and_then(|e| e.code()).as_deref(), Some("5"));
            Ok(())
        }).await
    }

    #[tokio::test]
    async fn completes_settling_group_without_copy_ends_open_work_and_clears_removal_failure() {
        if !super::super::run_in_isolated_task_home(true) {
            return;
        }
        let (_dir, app) = setup_app().await;
        app.scope(async || {
            let db = gateway_db().unwrap();
            for sql in [
                "insert into tasks (id, project_id, parent_id, title, brief, status, orchestration, mode, review_mode, assistance_requested, assistance_kind, assistance_reason)
                 values (10, 2, null, 'Settling group', 'Brief', 'settling', 'external', 'manual', 'manual', 1, 'removal_failure', 'Workspace removal failed: earlier')",
                "insert into tasks (id, project_id, parent_id, position, title, brief, status, type)
                 values (11, 2, 10, 1, 'Work', 'Work brief', 'running', 'work')",
                "insert into task_checks (id, task_id, kind, status, started_at)
                 values (1, 11, 'handoff', 'running', '2026-12-03 10:00:00')",
            ] {
                db.query(sql).statement().await.unwrap();
            }

            let response = admit(1, 10, "req-complete-1").await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["meta"]["request_id"], "req-complete-1");
            assert_eq!(body["data"]["id"], 10);
            assert_eq!(body["data"]["status"], "completed");
            assert_eq!(body["data"]["project"], "webtest");
            assert_eq!(body["data"]["project_code"], "WBT");
            assert_eq!(body["data"]["assistance_requested"], false);
            assert_eq!(body["data"]["work"]["id"], 11);
            assert_eq!(body["data"]["work"]["status"], "cancelled");
            assert_eq!(body["data"]["work"]["check"]["status"], "cancelled");
            assert_eq!(body["data"]["work_review"], "not_approved");
            assert_eq!(body["data"]["pr_mode"], "review_before_pr");
            assert_eq!(body["data"]["pr_mode_source"], "gateway");
            assert!(body["data"]["todo_readiness"].is_null());

            let retry = admit(1, 10, "req-retry").await.unwrap();
            assert_eq!(retry.status(), StatusCode::OK);
            let staged: i64 = db
                .query("select count(*) from rust_broadcast_outbox where event='task_group.updated'")
                .scalar()
                .await
                .unwrap()
                .unwrap();
            assert_eq!(staged, 1);
        })
        .await;
    }

    #[tokio::test]
    async fn completed_work_revalidates_its_recorded_approval_without_writing() {
        let (_dir, app) = setup_app().await;
        app.scope(async || {
            let db = gateway_db().unwrap();
            let mut tx = db.begin().await.unwrap();
            for sql in [
                "insert into tasks (id, project_id, title, status) values (10, 2, 'Group', 'completed')",
                "insert into tasks (id, project_id, parent_id, title, status, type) values (11, 2, 10, 'Work', 'completed', 'work')",
                r#"insert into task_checks (id,task_id,kind,status,commit_sha,merge_facts,review_receipt_operation_id,review_receipt)
                   values (1,11,'handoff','passed','base','{"patch_id":"p"}',20,'{"verdict":"approve"}')"#,
                r#"insert into task_checks (id,task_id,kind,status,commit_sha,merge_facts,approval_carried_from_check_id)
                   values (2,11,'handoff','passed','merge','{"parents":["base","main"],"default_parents":["main"],"patch_id":"p","git_merge":true,"tree_changed":false}',99)"#,
                r#"insert into operations (id,kind,target_type,target_id,status,input,result)
                   values (20,'tasks.copy_turn','task_group',10,'succeeded','{"role":"reviewer","subtask":11,"check":1,"candidate":"base"}','{"state":"done"}')"#,
            ] {
                tx.query(sql).statement().await.unwrap();
            }
            let group = load_group_row(&mut tx, 10).await.unwrap().unwrap();
            assert_eq!(read_work_review(&mut tx, &group, 11, "completed").await.unwrap(), "approved");
            tx.query(r#"insert into operations (id,kind,target_type,target_id,status,input)
                         values (21,'tasks.copy_turn','task_group',10,'failed','{"role":"reviewer","subtask":11}')"#)
                .statement().await.unwrap();
            assert_eq!(read_work_review(&mut tx, &group, 11, "completed").await.unwrap(), "not_approved");
            assert_eq!(tx.query("select count(*) from activity_log").scalar::<i64>().await.unwrap(), Some(0));
        }).await;
    }

    #[tokio::test]
    async fn refuses_todo_group_and_completes_legacy_workspace_with_removal_failure_assistance() {
        if !super::super::run_in_isolated_task_home(true) {
            return;
        }
        let (_dir, app) = setup_app().await;
        app.scope(async || {
            let db = gateway_db().unwrap();
            for sql in [
                "insert into tasks (id, project_id, parent_id, title, brief, status)
                 values (20, 2, null, 'Todo group', '', 'todo'),
                        (21, 2, null, 'Legacy ws group', '', 'settling')",
                "insert into instances (id, project_id, node_id, name, task_workspace_owner_id)
                 values (50, 2, 1, 'legacy-vm', 21)",
                "update tasks set taskable_type='instance', taskable_id=50 where id=21",
            ] {
                db.query(sql).statement().await.unwrap();
            }

            let refused = admit(1, 20, "req-todo").await.unwrap();
            assert_eq!(refused.status(), StatusCode::CONFLICT);
            let bytes = to_bytes(refused.into_body(), 1024 * 1024).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["error"]["code"], "tasks.not_settling");
            assert_eq!(body["error"]["details"]["reason"], "status");

            let completed = admit(1, 21, "req-legacy").await.unwrap();
            assert_eq!(completed.status(), StatusCode::OK);
            let bytes = to_bytes(completed.into_body(), 1024 * 1024).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["data"]["status"], "completed");
            assert_eq!(body["data"]["taskable_id"], 50);
            assert_eq!(body["data"]["assistance_requested"], true);
            assert_eq!(body["data"]["assistance_kind"], "removal_failure");
            assert!(
                body["data"]["assistance_reason"]
                    .as_str()
                    .unwrap()
                    .starts_with(REMOVAL_FAILED_PREFIX)
            );
        })
        .await;
    }
}
