//! `task:create`, `task:list`, `task:show`, `task:update` and `task:destroy`: the task records, their shape rules and
//! their JSON. The HTTP routes and the MCP tools both call these.
//!
//! A task is prepared in `backlog`, freely. It moves to `todo` only under the todo brief contract ([`crate::brief`]):
//! with objectives, its own deliverables or two or more subtasks that each have deliverables. Entering `todo` queues the
//! task's start in the same transaction ([`lifecycle::enter_todo`]). Queued work stays editable until reservation.
//! Subtasks keep their own lifecycle.

use chrono::{DateTime, Utc};
use orbit_extension::{
    Caller, ConnEnvironmentAccess, Host, Refusal,
    live::{self, Audience, LiveEvent, RecordId},
};
use orbit_hub_operations::task::{
    HubTaskState, TaskAction, TaskObjective, TaskPower, TaskSetup, TaskStation,
};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::brief::{self, SubtaskBrief, draft};
use crate::brief_review;
use crate::deliverable::{Deliverable, Errors};
use crate::dependencies;
use crate::lifecycle::{self, End};
use crate::model::{SubtaskStatus, TaskMode, TaskStatus};
use crate::publish;
use crate::runner::{self, Runner};
use crate::store::{self, Filter, New, Row};
use crate::trim_text;

/// The most subtasks one `task:create` takes.
const MAX_SUBTASKS: usize = 50;
pub(crate) const TITLE_MAX: usize = 160;
pub(crate) const BRIEF_MAX: usize = 8000;
/// Default and largest page of `task:list`.
pub(crate) const PAGE_DEFAULT: usize = 50;
pub(crate) const PAGE_MAX: usize = 200;

/// Runs `work` in one database transaction; any refusal rolls its writes back.
pub(crate) async fn transaction<T: Send>(
    work: impl Future<Output = Result<T, Refusal>> + Send,
) -> Result<T, Refusal> {
    orbit_extension::transaction(crate::database_error, work).await
}

pub(crate) const CREATED: &str = "task.created";
pub(crate) const UPDATED: &str = "task.updated";
pub(crate) const DELETED: &str = "task.deleted";

#[derive(Serialize)]
struct TaskChanged {
    task_id: i64,
}

/// A task list/detail invalidation. Subtask mutations invalidate their parent task.
pub(crate) async fn publish(kind: &'static str, task_id: i64) -> Result<(), Refusal> {
    live::publish(LiveEvent {
        kind,
        id: RecordId::Number(task_id),
        audience: Audience::Fleet,
        data: TaskChanged { task_id },
    })
    .await
}

pub(crate) fn status_of(row: &Row) -> Result<TaskStatus, Refusal> {
    row.status.parse().map_err(|e| {
        crate::database_error(laravel::Error::msg(format!(
            "stored task status {:?}: {e}",
            row.status
        )))
    })
}

fn subtask_status_of(row: &Row) -> Result<SubtaskStatus, Refusal> {
    row.status.parse().map_err(|e| {
        crate::database_error(laravel::Error::msg(format!(
            "stored subtask status {:?}: {e}",
            row.status
        )))
    })
}

/// How an issue names a stored subtask.
fn label(row: &Row) -> String {
    format!("#{} \"{}\"", row.id, row.title)
}

fn contract_subtasks(rows: &[Row]) -> Result<Vec<SubtaskBrief<'_>>, Refusal> {
    rows.iter()
        .map(|r| {
            Ok(SubtaskBrief {
                label: label(r),
                brief: &r.brief,
                deliverables: r.deliverables.as_deref().unwrap_or_default(),
                open: subtask_status_of(r)?.open(),
            })
        })
        .collect()
}

// ---- views ----

pub(crate) fn time(t: Option<DateTime<Utc>>) -> Value {
    json!(t)
}

fn project_view(p: Option<&store::Project>, id: i64) -> Value {
    match p {
        Some(p) => json!({"id": p.id, "slug": p.slug, "name": p.name, "code": p.code}),
        None => json!({"id": id, "slug": null, "name": null, "code": null}),
    }
}

fn subtask_view(r: &Row) -> Value {
    json!({
        "id": r.id,
        "parent_id": r.parent_id,
        "position": r.position,
        "title": r.title,
        "brief": r.brief,
        "status": r.status,
        "deliverables": r.deliverables.as_deref().unwrap_or_default(),
        "started_at": time(r.started_at),
        "ended_at": time(r.ended_at),
        "created_at": r.created_at,
        "updated_at": r.updated_at,
    })
}

#[derive(Clone, Copy)]
pub(crate) struct Reader<'a> {
    pub host: &'a dyn Host,
    pub caller: &'a Caller,
}

/// When the task group last changed or its running agent turn last showed progress: the latest of its own
/// `updated_at`, its subtasks' `updated_at` and `live_progress`, the turn's last progress. Turn progress never moves
/// `updated_at`, which `task-insights` reads as the clock of a stuck admission refusal.
fn last_activity_at(
    r: &Row,
    subtasks: &[Row],
    live_progress: Option<DateTime<Utc>>,
) -> DateTime<Utc> {
    subtasks
        .iter()
        .map(|s| s.updated_at)
        .chain(live_progress)
        .fold(r.updated_at, DateTime::max)
}

/// The running agent turn's last progress of the task group `id`.
async fn live_progress(id: i64) -> Result<Option<DateTime<Utc>>, Refusal> {
    Ok(crate::workflow::live_progress(&[id]).await?.remove(&id))
}

/// A task as `task:show` and every `task:list` row show it: its Project, status, attention, own deliverables, subtasks,
/// readiness while in `backlog`, and times. `live_progress` is its running agent turn's last progress.
async fn task_view(
    r: &Row,
    reader: Option<Reader<'_>>,
    live_progress: Option<DateTime<Utc>>,
) -> Result<Value, Refusal> {
    let project = store::project(r.project_id).await?;
    let subtasks = store::subtasks(r.id).await?;
    let status = status_of(r)?;
    let start = store::start_record(r.id).await?;
    let binding = start.as_ref().filter(|b| b.reserved);
    let instance = binding.as_ref().and_then(|i| i.instance_id);
    let queued = store::position(r.id).await?;
    let waiting = start.as_ref().and_then(|i| i.waiting.as_ref());
    // A start that waits for its blockers names the ones that have not completed.
    let blocker_ids = match waiting {
        Some(w) if w.code == dependencies::BLOCKED => Some(dependencies::waiting_for(r.id).await?),
        _ => None,
    };
    let start_waiting = waiting.map(|w| {
        json!({
            "code": w.code,
            "message": w.message,
            "since": w.since,
            "position": queued,
            "blocker_ids": blocker_ids,
        })
    });
    let review = brief_review::state(r.id).await?;
    let readiness = if status == TaskStatus::Backlog {
        Some(brief::readiness(
            &r.brief,
            r.objectives.as_deref(),
            r.deliverables.as_deref(),
            &contract_subtasks(&subtasks)?,
        ))
    } else {
        None
    };
    // A conflicting override must remain readable so it can be cleared.
    let runner = if instance.is_some() {
        crate::workflow::store::provisioned_runner(r.id).await?
    } else {
        runner::project(r.project_id)
            .await?
            .resolve(r.runner.as_ref())
            .unwrap_or_else(|_| r.runner.clone())
    };
    let interactive = crate::workflow::interactive_view(r).await?;
    // The private source link is shown only to a caller with Gateway access, never on a broadcast or an unread view.
    let source = match reader {
        Some(reader) if matches!(reader.host.gateway_access(reader.caller).await, Ok(true)) => {
            draft::SourceLink::Shown
        }
        _ => draft::SourceLink::Hidden,
    };
    let mut view = json!({
        "id": r.id,
        "parent_id": null,
        "project": project_view(project.as_ref(), r.project_id),
        "instance_id": instance,
        "start_waiting": start_waiting,
        "start_requested_at": time(start.as_ref().and_then(|i| i.requested_at)),
        "title": r.title,
        "brief": r.brief,
        "status": status,
        "mode": r.mode,
        "interactive": interactive,
        "corrections": crate::correction::history(r).await?,
        "issue": r.issue,
        "runner": runner::view(runner.as_ref()),
        "pull_request": publish::pull_request(r.id).await?,
        "last_admission_refusal": r.admission_refusal,
        "merge_commit_sha": r.deploy.merge_commit_sha,
        "deployed_at": time(r.deploy.deployed_at),
        "deploy_commit": r.deploy.commit,
        "deploy_release_id": r.deploy.release_id,
        "deploy_outcome": r.deploy.outcome,
        "needs_attention": r.attention.is_some(),
        "attention": r.attention.as_ref().map(|a| json!({
            "reason": a.reason,
            "message": a.message,
            "since": a.since,
        })),
        "deliverables": r.deliverables,
        "blocked_by": dependencies::view(r.id).await?,
        "subtasks": subtasks.iter().map(subtask_view).collect::<Vec<_>>(),
        "todo_readiness": readiness,
        "brief_review": brief_review::view(&review),
        "provenance": draft::view(r.id, source).await?,
        "ready_at": time(r.ready_at),
        "started_at": time(r.started_at),
        "ended_at": time(r.ended_at),
        "created_at": r.created_at,
        "updated_at": r.updated_at,
        "last_activity_at": last_activity_at(r, &subtasks, live_progress),
        "archived_at": time(r.archived_at),
    });
    if let Some(items) = &r.objectives {
        view["objectives"] = json!(items);
    }
    if let Some(reader) = reader {
        if r.mode.is_interactive()
            && let Some(binding) = binding.as_ref()
            && matches!(reader.host.gateway_access(reader.caller).await, Ok(true))
            && let Ok(Some(preview)) = lifecycle::preview(reader.host, r, binding).await
        {
            view["interactive"]["preview"] = json!(preview);
        }
        let hub = if project.is_some() && !status.ended() {
            hub_state(reader, r, status, binding, readiness.as_ref()).await
        } else {
            HubTaskState::default()
        };
        view["hub"] = json!(hub);
    }
    Ok(view)
}

/// Only task GETs reach here, after the Gateway access check shared with the lifecycle commands.
/// Never put caller actions on a broadcast event. Missing evidence leaves the original record readable.
async fn hub_state(
    reader: Reader<'_>,
    task: &Row,
    status: TaskStatus,
    binding: Option<&store::TaskInstance>,
    readiness: Option<&brief::Readiness>,
) -> HubTaskState {
    let mut hub = HubTaskState::default();
    let Reader { host, caller } = reader;
    if !matches!(host.gateway_access(caller).await, Ok(true)) {
        return hub;
    }
    let instance = binding.and_then(|b| b.instance_id);
    let observed = crate::wake::observe(host, task, status, binding).await;
    hub.instance_state = observed.state;
    hub.instance_id = observed.instance_id();
    if status.active() || instance.is_some() {
        // A missing, unreadable or mismatched task instance offers nothing.
        let Some(facts) = observed.facts.as_ref() else {
            return hub;
        };
        let id = facts.id;
        hub.power = match facts.power.as_str() {
            "awake" => TaskPower::Awake,
            "asleep" => TaskPower::Asleep,
            _ => TaskPower::Unknown,
        };
        hub.setup = match facts.status.as_str() {
            "active" => TaskSetup::Ready,
            "creating" | "failed" | "destroying" => TaskSetup::NotReady,
            _ => TaskSetup::Unknown,
        };
        if hub.power != TaskPower::Awake || hub.setup != TaskSetup::Ready {
            hub.station = TaskStation::Unavailable;
        } else if let Some(consumer) = caller.node()
            && let Ok(Some(environment)) = host.task_environment(id).await
            && matches!(
                host.conn_environment_access(&environment, Some(consumer))
                    .await,
                Ok(ConnEnvironmentAccess::Allowed)
            )
            && store::agents_match(task.id, &environment)
                .await
                .unwrap_or(false)
        {
            hub.station = TaskStation::Usable;
        }
    }
    // A Station is optional for lifecycle commands, including recovery before the first turn.
    if readiness.is_some_and(|r| r.ready)
        && (instance.is_some()
            || lifecycle::admit_start(host, task, lifecycle::StartAdmission::Todo)
                .await
                .is_ok())
    {
        hub.available_actions.push(TaskAction::MoveToTodo);
    }
    if lifecycle::check_start(task, instance).await.is_ok()
        && (instance.is_some()
            || lifecycle::admit_start(host, task, lifecycle::StartAdmission::Start)
                .await
                .is_ok())
    {
        hub.available_actions.push(TaskAction::Start);
    }
    // Offered with merge evidence, or with a publication whose merge `task:complete` can confirm on GitHub. The read
    // never asks GitHub itself.
    if End::Complete.check(task).is_ok()
        && (task.merged_at.is_some()
            || crate::publish::pull_request(task.id)
                .await
                .is_ok_and(|pull| pull.is_some()))
    {
        hub.available_actions.push(TaskAction::Complete);
    }
    if End::Cancel.check(task).is_ok() {
        hub.available_actions.push(TaskAction::Cancel);
    }
    if let Some(offer) = crate::correction::offer(host, task).await {
        hub.available_actions.push(TaskAction::RequestChanges);
        hub.head_sha = Some(offer.head_sha.as_str().to_owned());
        // Deprecated: kept for the hosted Tasks panel until it sends `head_sha`.
        hub.review_approval_id = offer.approval_id;
    }
    if crate::wake::offered(&observed) {
        hub.available_actions.push(TaskAction::Wake);
    }
    hub
}

/// A task, or a subtask with its Project.
async fn view(r: &Row) -> Result<Value, Refusal> {
    if r.parent_id.is_none() {
        return task_view(r, None, live_progress(r.id).await?).await;
    }
    let mut v = subtask_view(r);
    let project = store::project(r.project_id).await?;
    v["project"] = project_view(project.as_ref(), r.project_id);
    Ok(v)
}

pub(crate) async fn find(id: i64) -> Result<Row, Refusal> {
    store::get(id)
        .await?
        .ok_or_else(|| Refusal::new(404, "not_found", format!("task {id} not found")))
}

/// A task id from a path or a tool argument.
pub(crate) fn task_id(value: &Value) -> Result<i64, Refusal> {
    match value {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
    .filter(|id| *id >= 1)
    .ok_or_else(|| crate::validation("task: must be a task id, a whole number from 1"))
}

// ---- show ----

/// The authorized GET adds Hub state only to task groups.
/// It also adds the task's recorded evidence and, for a task group, its published revisions with their delivery
/// stages ([`crate::evidence::delivery`]), from stored records only.
pub(crate) async fn read(reader: Reader<'_>, id: i64) -> Result<Value, Refusal> {
    let row = find(id).await?;
    let (mut shown, evidence) = match row.parent_id {
        Some(group) => (view(&row).await?, crate::evidence::of(group, Some(row.id))),
        None => (
            task_view(&row, Some(reader), live_progress(row.id).await?).await?,
            crate::evidence::of(row.id, None),
        ),
    };
    shown["evidence"] = evidence.await?;
    // Only a top-level task's read shows its published revisions, from stored records only: never a subtask, a
    // `task:list` row or a broadcast.
    if row.parent_id.is_none() {
        let preview = shown["interactive"]["preview"]["url"]
            .as_str()
            .map(str::to_owned);
        let revisions = crate::evidence::delivery::revisions(reader.host, &row, preview).await?;
        shown["delivery_revisions"] = json!(revisions);
    }
    Ok(shown)
}

/// `task:show`.
pub(crate) async fn show(id: i64) -> Result<Value, Refusal> {
    view(&find(id).await?).await
}

// ---- list ----

/// The arguments of `task:list`, as query strings or tool arguments.
#[derive(Debug, Default)]
pub(crate) struct ListArgs {
    pub filter: Filter,
    pub limit: usize,
    pub before: Option<i64>,
}

impl ListArgs {
    /// Reads the members of a query string or tool arguments. Query strings hold text, so each member takes its
    /// typed form or its text.
    pub(crate) fn parse(args: &Map<String, Value>) -> Result<Self, Refusal> {
        let mut e = Errors::default();
        let mut parsed = Self {
            limit: PAGE_DEFAULT,
            ..Self::default()
        };
        for (key, value) in args {
            match key.as_str() {
                "project_id" => match whole(value) {
                    Some(id) if id >= 1 => parsed.filter.project_id = Some(id),
                    _ => e.add("project_id", "must be a Project id, a whole number from 1"),
                },
                "status" => match value.as_str().map(str::parse::<TaskStatus>) {
                    Some(Ok(status)) => parsed.filter.status = Some(status.as_str().to_owned()),
                    Some(Err(m)) => e.add("status", m),
                    None => e.add("status", "must be a string"),
                },
                "mode" => match value.as_str().map(str::parse::<TaskMode>) {
                    Some(Ok(mode)) => parsed.filter.mode = Some(mode),
                    Some(Err(m)) => e.add("mode", m),
                    None => e.add("mode", "must be a string"),
                },
                "needs_attention" => match value {
                    Value::Bool(b) => parsed.filter.needs_attention = Some(*b),
                    Value::String(s) if s == "true" || s == "1" => {
                        parsed.filter.needs_attention = Some(true);
                    }
                    Value::String(s) if s == "false" || s == "0" => {
                        parsed.filter.needs_attention = Some(false);
                    }
                    _ => e.add("needs_attention", "must be true or false"),
                },
                "limit" => match whole(value).and_then(|n| usize::try_from(n).ok()) {
                    Some(n @ 1..=PAGE_MAX) => parsed.limit = n,
                    _ => e.add("limit", format!("must be between 1 and {PAGE_MAX}")),
                },
                "cursor" => match value.as_str().and_then(decode_cursor) {
                    Some(id) => parsed.before = Some(id),
                    None => e.add("cursor", "is not a cursor from meta.next_cursor"),
                },
                _ => e.add(key.clone(), "is not a task:list filter"),
            }
        }
        e.finish()?;
        Ok(parsed)
    }
}

pub(crate) fn whole(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// Cursors are opaque to callers; inside they are the hex of the last id shown.
pub(crate) fn encode_cursor(id: i64) -> String {
    use std::fmt::Write as _;
    id.to_string().bytes().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

pub(crate) fn decode_cursor(cursor: &str) -> Option<i64> {
    if cursor.is_empty() || !cursor.len().is_multiple_of(2) {
        return None;
    }
    let bytes = (0..cursor.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(cursor.get(i..i + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes)
        .ok()?
        .parse()
        .ok()
        .filter(|id| *id >= 1)
}

/// `task:list`: tasks (not subtasks), newest first, as `{"data": [...], "meta": {"next_cursor"}}`.
pub(crate) async fn list(reader: Reader<'_>, args: &ListArgs) -> Result<Value, Refusal> {
    let mut rows = store::list(&args.filter, args.before, args.limit + 1).await?;
    let next = if rows.len() > args.limit {
        rows.truncate(args.limit);
        rows.last().map(|r| encode_cursor(r.id))
    } else {
        None
    };
    let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    let live = crate::workflow::live_progress(&ids).await?;
    let mut data = Vec::with_capacity(rows.len());
    for r in &rows {
        data.push(task_view(r, Some(reader), live.get(&r.id).copied()).await?);
    }
    Ok(json!({"data": data, "meta": {"next_cursor": next}}))
}

// ---- create ----

fn object(body: &Value) -> Result<&Map<String, Value>, Refusal> {
    body.as_object()
        .ok_or_else(|| crate::validation("body: must be a JSON object"))
}

fn unknown(e: &mut Errors, map: &Map<String, Value>, known: &[&str], what: &str) {
    for key in map.keys() {
        if !known.contains(&key.as_str()) {
            e.add(key.clone(), format!("is not a {what} field"));
        }
    }
}

pub(crate) fn required_text(
    e: &mut Errors,
    map: &Map<String, Value>,
    at: &str,
    key: &str,
    max: usize,
) -> Option<String> {
    let field = if at.is_empty() {
        key.to_owned()
    } else {
        format!("{at}.{key}")
    };
    match map.get(key) {
        None | Some(Value::Null) => {
            e.add(field, "is required");
            None
        }
        Some(v) => {
            let text = e.text(at, key, v, max)?;
            if trim_text(&text).is_empty() {
                e.add(field, "is required");
                return None;
            }
            Some(text)
        }
    }
}

pub(crate) fn optional_deliverables(
    e: &mut Errors,
    field: &str,
    v: Option<&Value>,
) -> Option<Vec<Deliverable>> {
    let v = v?;
    match Deliverable::parse_at(field, v) {
        Ok(d) => Some(d),
        Err(refusal) => {
            if let Some(fields) = refusal
                .details
                .as_ref()
                .and_then(|d| d["fields"].as_object())
            {
                for (f, messages) in fields {
                    for m in messages.as_array().into_iter().flatten() {
                        e.add(f.clone(), m.as_str().unwrap_or_default());
                    }
                }
            }
            None
        }
    }
}

struct NewSubtask {
    title: String,
    brief: String,
    deliverables: Vec<Deliverable>,
}

/// `task:create`. With `parent_id` it appends a subtask to a task; otherwise it creates a task, with its own
/// deliverables or its subtasks. Answers the new record.
///
/// A top-level task may come as a Backlog draft with a submission ID and provenance ([`draft`]); that needs `by`, the
/// caller, which the HTTP route and MCP always give.
pub(crate) async fn create(by: Option<Reader<'_>>, body: &Value) -> Result<Value, Refusal> {
    let map = object(body)?;
    if map.contains_key("parent_id") {
        return create_subtask(map).await;
    }
    if map.contains_key("objectives")
        && (map.contains_key("deliverables") || map.contains_key("subtasks"))
    {
        return Err(crate::validation(
            "objectives: supply a standalone checklist without subtasks or deliverables",
        ));
    }
    if map.contains_key("deliverables") && map.contains_key("subtasks") {
        return Err(crate::validation(
            "subtasks: a task takes either subtasks or its own deliverables, not both",
        ));
    }
    // A task created in todo with exactly one subtask is told to fold it before anything else is checked.
    if map.get("status").and_then(Value::as_str) == Some("todo")
        && map
            .get("subtasks")
            .and_then(Value::as_array)
            .is_some_and(|s| s.len() == 1)
    {
        return Err(brief::one_subtask());
    }
    let mut e = Errors::default();
    unknown(
        &mut e,
        map,
        &[
            "project_id",
            "title",
            "brief",
            "status",
            "mode",
            "issue",
            "runner",
            "deliverables",
            "objectives",
            "subtasks",
            "blocked_by",
            "submission_id",
            "start",
            "repo",
            "base_ref",
            "base_commit",
            "excluded_changes",
            "source_link",
        ],
        "task:create",
    );
    let project_id = match map.get("project_id").map(whole) {
        Some(Some(id)) if id >= 1 => Some(id),
        None => {
            e.add("project_id", "is required");
            None
        }
        Some(_) => {
            e.add("project_id", "must be a Project id, a whole number from 1");
            None
        }
    };
    let title = required_text(&mut e, map, "", "title", TITLE_MAX);
    let brief = required_text(&mut e, map, "", "brief", BRIEF_MAX);
    let status = match map.get("status") {
        None => Some(TaskStatus::Backlog),
        Some(Value::String(s)) if s == "backlog" => Some(TaskStatus::Backlog),
        Some(Value::String(s)) if s == "todo" => Some(TaskStatus::Todo),
        Some(_) => {
            e.add("status", "must be backlog or todo");
            None
        }
    };
    let mode = match map.get("mode") {
        None | Some(Value::Null) => Some(TaskMode::Automated),
        Some(Value::String(s)) => match s.parse::<TaskMode>() {
            Ok(mode) => Some(mode),
            Err(m) => {
                e.add("mode", m);
                None
            }
        },
        Some(_) => {
            e.add("mode", "must be automated or interactive");
            None
        }
    };
    if mode.is_some_and(TaskMode::is_interactive)
        && map.get("subtasks").is_some_and(|v| !v.is_null())
    {
        e.add(
            "subtasks",
            "an interactive task takes its own deliverables, not subtasks",
        );
    }
    let issue = match map.get("issue") {
        None | Some(Value::Null) => Some(None),
        Some(v) => {
            if let Some(n @ 1..=2_147_483_647) = v.as_i64() {
                Some(Some(n))
            } else {
                e.add("issue", "must be a GitHub issue number from 1");
                None
            }
        }
    };
    // A runner refusal keeps its own `validation.failed` code, so it does not join the field errors.
    let runner = runner::field(map)?.and_then(runner::Change::runner);
    let objectives = crate::objective::parse(&mut e, map.get("objectives"));
    let own = optional_deliverables(&mut e, "deliverables", map.get("deliverables"));
    let subtasks = parse_subtasks(&mut e, map.get("subtasks"));
    let blocked_by = dependencies::parse(&mut e, map.get("blocked_by"));
    let draft = draft::parse(&mut e, map);
    e.finish()?;
    let (Some(project_id), Some(title), Some(brief), Some(status), Some(mode), Some(issue)) =
        (project_id, title, brief, status, mode, issue)
    else {
        unreachable!("every missing field added an error");
    };
    let scope = match (&draft, by) {
        (None, _) => None,
        (Some(draft), Some(by)) => {
            Some(draft::authorize(by.host, by.caller, project_id, draft).await?)
        }
        (Some(_), None) => {
            return Err(crate::database_error(laravel::Error::msg(
                "a task:create draft needs its caller",
            )));
        }
    };
    transaction(async {
        if let (Some(draft), Some(scope)) = (&draft, &scope)
            && let Some(submission) = draft.submission
            && let Some(task) = draft::replay(scope, submission, &draft.fingerprint).await?
        {
            // A retry, or Save followed by Save and start: the same task, with its start recorded once.
            if draft.start && draft::start(task).await? {
                publish(UPDATED, task).await?;
            }
            return created(task).await;
        }
        if let Some(runner) = &runner {
            runner::check_override(project_id, runner).await?;
        }
        let id = create_group(NewTaskGroup {
            project_id,
            title,
            brief,
            status,
            mode,
            issue,
            runner,
            objectives,
            deliverables: own,
            subtasks: subtasks.unwrap_or_default(),
            blocked_by: blocked_by.unwrap_or_default(),
            approved_by: None,
        })
        .await?;
        let Some(draft) = &draft else {
            return show(id).await;
        };
        draft::record(id, scope.as_deref().unwrap_or_default(), draft, Utc::now()).await?;
        if draft.start {
            draft::start(id).await?;
        }
        created(id).await
    })
    .await
}

/// The created (or replayed) draft as `task:create` answers it. Only a caller with Gateway access records a source link,
/// and the same caller retries, so it reads the link back.
async fn created(id: i64) -> Result<Value, Refusal> {
    let mut shown = show(id).await?;
    shown["provenance"] = draft::view(id, draft::SourceLink::Shown).await?;
    Ok(shown)
}

struct NewTaskGroup {
    project_id: i64,
    title: String,
    brief: String,
    status: TaskStatus,
    mode: TaskMode,
    issue: Option<i64>,
    runner: Option<Runner>,
    objectives: Option<Vec<TaskObjective>>,
    deliverables: Option<Vec<Deliverable>>,
    subtasks: Vec<NewSubtask>,
    /// The top-level tasks this task waits for before it starts.
    blocked_by: Vec<i64>,
    /// The system reviewer whose approval of version 1 of the brief is recorded with the group.
    approved_by: Option<&'static str>,
}

pub(crate) async fn create_ready(
    project_id: i64,
    draft: orbit_extension::task_groups::ReadyTaskGroup,
) -> Result<i64, Refusal> {
    for (field, text, max) in [
        ("title", &draft.title, TITLE_MAX),
        ("brief", &draft.brief, BRIEF_MAX),
    ] {
        if trim_text(text).is_empty() || text.chars().count() > max {
            return Err(crate::validation(format!(
                "{field}: must hold 1 to {max} characters"
            )));
        }
    }
    create_group(NewTaskGroup {
        project_id,
        title: draft.title,
        brief: draft.brief,
        status: TaskStatus::Todo,
        mode: TaskMode::Automated,
        issue: None,
        runner: None,
        objectives: None,
        deliverables: Some(vec![Deliverable::Review {
            id: "review".into(),
            description: draft.review.into(),
        }]),
        subtasks: Vec::new(),
        blocked_by: Vec::new(),
        // The Gateway authored this brief, so its own version is approved with it; a later edit invalidates that verdict.
        approved_by: Some(brief_review::CREATE_READY),
    })
    .await
}

/// The interactive Backlog task an annotation batch creates ([`crate::annotator_batch`]), in the caller's transaction
/// with its provenance and requested start.
pub(crate) async fn create_annotator_task(
    project_id: i64,
    title: String,
    brief: String,
    deliverables: Vec<Deliverable>,
    source_link: Option<String>,
) -> Result<i64, Refusal> {
    let id = create_group(NewTaskGroup {
        project_id,
        title,
        brief,
        status: TaskStatus::Backlog,
        mode: TaskMode::Interactive,
        issue: None,
        runner: None,
        objectives: None,
        deliverables: Some(deliverables),
        subtasks: Vec::new(),
        blocked_by: Vec::new(),
        approved_by: None,
    })
    .await?;
    let provenance = source_link.map(|source_link| draft::Provenance {
        source_link: Some(source_link),
        ..draft::Provenance::default()
    });
    let draft = draft::Draft {
        submission: None,
        provenance,
        start: true,
        fingerprint: String::new(),
    };
    let now = Utc::now();
    draft::record(id, "", &draft, now).await?;
    draft::start(id).await?;
    Ok(id)
}

// The caller owns the transaction that admits the task, its subtasks, its queued start and the live event.
async fn create_group(group: NewTaskGroup) -> Result<i64, Refusal> {
    let NewTaskGroup {
        project_id,
        title,
        brief,
        status,
        mode,
        issue,
        runner,
        objectives,
        deliverables,
        subtasks,
        blocked_by,
        approved_by,
    } = group;
    let project = store::project(project_id)
        .await?
        .ok_or_else(|| crate::validation(format!("project_id: Project {project_id} not found")))?;
    // Tasks publish through the GitHub App.
    if project.source_access == "gh_cli" {
        return Err(Refusal::new(
            422,
            "tasks.github_app_required",
            "Tasks publish through the GitHub App, and this Project reads its repository through the GitHub CLI.",
        ));
    }
    if status == TaskStatus::Todo {
        let contract: Vec<SubtaskBrief<'_>> = subtasks
            .iter()
            .enumerate()
            .map(|(i, s)| SubtaskBrief {
                label: format!("position {} \"{}\"", i + 1, s.title),
                brief: &s.brief,
                deliverables: &s.deliverables,
                open: true,
            })
            .collect();
        brief::assert_leaves_backlog(
            &brief,
            objectives.as_deref(),
            deliverables.as_deref(),
            &contract,
        )?;
    }
    dependencies::validate(None, &blocked_by).await?;
    let now = Utc::now();
    let id = store::insert(
        &New {
            objectives: objectives.as_deref(),
            project_id,
            parent: None,
            title: &title,
            brief: &brief,
            status: status.as_str(),
            deliverables: deliverables.as_deref(),
            issue,
            runner: runner.as_ref(),
            mode: Some(mode),
            ready_at: (status == TaskStatus::Todo).then_some(now),
        },
        now,
    )
    .await?;
    for (position, s) in (1_i64..).zip(&subtasks) {
        store::insert(
            &New {
                objectives: None,
                project_id,
                parent: Some((id, position)),
                title: &s.title,
                brief: &s.brief,
                status: SubtaskStatus::Todo.as_str(),
                deliverables: Some(&s.deliverables),
                issue: None,
                runner: None,
                mode: None,
                ready_at: None,
            },
            now,
        )
        .await?;
    }
    dependencies::set(id, &blocked_by).await?;
    let version = brief_review::record(id, now).await?;
    if let Some(reviewer) = approved_by {
        brief_review::approve(id, version, reviewer, now).await?;
    }
    if status == TaskStatus::Todo {
        lifecycle::enter_todo(&find(id).await?).await?;
    }
    publish(CREATED, id).await?;
    Ok(id)
}

fn parse_subtasks(e: &mut Errors, value: Option<&Value>) -> Option<Vec<NewSubtask>> {
    let value = value?;
    let Some(items) = value.as_array() else {
        e.add("subtasks", "must be a list");
        return None;
    };
    if items.len() > MAX_SUBTASKS {
        e.add(
            "subtasks",
            format!("must hold at most {MAX_SUBTASKS} subtasks"),
        );
        return None;
    }
    let mut parsed = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let at = format!("subtasks.{i}");
        let Some(map) = item.as_object() else {
            e.add(at, "must be an object");
            continue;
        };
        for key in map.keys() {
            if !["title", "brief", "deliverables"].contains(&key.as_str()) {
                e.add(format!("{at}.{key}"), "is not a subtask field");
            }
        }
        let title = required_text(e, map, &at, "title", TITLE_MAX);
        let brief = required_text(e, map, &at, "brief", BRIEF_MAX);
        let deliverables = match map.get("deliverables") {
            None => Some(Vec::new()),
            v => optional_deliverables(e, &format!("{at}.deliverables"), v),
        };
        if let (Some(title), Some(brief), Some(deliverables)) = (title, brief, deliverables) {
            parsed.push(NewSubtask {
                title,
                brief,
                deliverables,
            });
        }
    }
    Some(parsed)
}

async fn create_subtask(map: &Map<String, Value>) -> Result<Value, Refusal> {
    let mut e = Errors::default();
    unknown(
        &mut e,
        map,
        &["parent_id", "project_id", "title", "brief", "deliverables"],
        "subtask",
    );
    let parent_id = match map.get("parent_id").map(whole) {
        Some(Some(id)) if id >= 1 => Some(id),
        _ => {
            e.add("parent_id", "must be a task id, a whole number from 1");
            None
        }
    };
    let project_id = match map.get("project_id").map(whole) {
        None => Some(None),
        Some(Some(id)) => Some(Some(id)),
        Some(None) => {
            e.add("project_id", "must be a Project id, a whole number from 1");
            None
        }
    };
    let title = required_text(&mut e, map, "", "title", TITLE_MAX);
    let brief = required_text(&mut e, map, "", "brief", BRIEF_MAX);
    let deliverables = match map.get("deliverables") {
        None => Some(Vec::new()),
        v => optional_deliverables(&mut e, "deliverables", v),
    };
    e.finish()?;
    let (Some(parent_id), Some(project_id), Some(title), Some(brief), Some(deliverables)) =
        (parent_id, project_id, title, brief, deliverables)
    else {
        unreachable!("every missing field added an error");
    };

    transaction(async {
        let mut parent = store::get(parent_id)
            .await?
            .filter(|p| p.parent_id.is_none())
            .ok_or_else(|| crate::validation(format!("parent_id: task {parent_id} not found")))?;
        if project_id.is_some_and(|p| p != parent.project_id) {
            return Err(crate::validation(
                "project_id: a subtask belongs to its task's Project",
            ));
        }
        let status = status_of(&parent)?;
        if status.ended() || status == TaskStatus::WaitingForReview {
            return Err(Refusal::conflict(
                "tasks.group_closed",
                "A task cannot take new subtasks after its work has ended.",
            ));
        }
        if parent.mode.is_interactive() {
            return Err(Refusal::conflict(
                "tasks.own_work",
                "An interactive task takes its own deliverables, not subtasks.",
            ));
        }
        // A task with deliverables of its own does its work itself; an outcome found later is a new task. In backlog,
        // an empty list of its own gives way to the first subtask.
        let now = Utc::now();
        if parent.objectives.is_some() {
            return Err(Refusal::conflict("tasks.own_work", "A task with objectives cannot take subtasks."));
        }
        if let Some(own) = &parent.deliverables {
            if status != TaskStatus::Backlog || !own.is_empty() {
                return Err(Refusal::conflict(
                    "tasks.own_work",
                    if status == TaskStatus::Backlog {
                        "This task holds its own deliverables. Clear them before you split it into subtasks."
                    } else {
                        "A started task with no subtask takes no subtask. Create a new task for the new outcome."
                    },
                ));
            }
            parent.deliverables = None;
            store::save(&parent, now).await?;
        }
        if status != TaskStatus::Backlog {
            brief::assert_added_subtask(&parent.brief, &format!("\"{title}\""), &brief, &deliverables)?;
        }
        let position = store::subtasks(parent.id)
            .await?
            .iter()
            .filter_map(|s| s.position)
            .max()
            .unwrap_or(0)
            + 1;
        let id = store::insert(
            &New {
                objectives: None,
                project_id: parent.project_id,
                parent: Some((parent.id, position)),
                title: &title,
                brief: &brief,
                status: SubtaskStatus::Todo.as_str(),
                deliverables: Some(&deliverables),
                issue: None,
                runner: None,
                mode: None,
                ready_at: None,
            },
            now,
        )
        .await?;
        brief_review::record(parent.id, now).await?;
        publish(UPDATED, parent.id).await?;
        show(id).await
    })
    .await
}

// ---- update ----

fn not_in_backlog() -> Refusal {
    Refusal::conflict(
        "tasks.not_in_backlog",
        "This change is allowed only while the task is in backlog.",
    )
}

fn deliverables_locked() -> Refusal {
    Refusal::conflict(
        "tasks.deliverables_locked",
        "Deliverables change only while the task is in backlog or the work has not started.",
    )
}

/// What a `task:update` body asks for.
#[derive(Default)]
struct Changes {
    title: Option<String>,
    brief: Option<String>,
    status: Option<String>,
    mode: Option<TaskMode>,
    position: Option<i64>,
    runner: Option<runner::Change>,
    objectives: Option<Vec<TaskObjective>>,
    deliverables: Option<Vec<Deliverable>>,
    /// The new `blocked_by` list, replacing the old one; empty clears it.
    blocked_by: Option<Vec<i64>>,
}

impl Changes {
    /// Whether the update changes only `blocked_by`.
    fn only_blocked_by(&self) -> bool {
        self.blocked_by.is_some()
            && self.title.is_none()
            && self.brief.is_none()
            && self.status.is_none()
            && self.mode.is_none()
            && self.position.is_none()
            && self.runner.is_none()
            && self.objectives.is_none()
            && self.deliverables.is_none()
    }
}

/// Reads a `task:update` body for a task, or for a subtask of `parent`.
fn parse_changes(map: &Map<String, Value>, parent: Option<i64>) -> Result<Changes, Refusal> {
    let subtask = parent.is_some();
    if map.is_empty() {
        return Err(Refusal::new(
            422,
            "tasks.update_required",
            "provide at least one task update",
        ));
    }
    let mut e = Errors::default();
    let known: &[&str] = if subtask {
        &["title", "brief", "position", "deliverables"]
    } else {
        &[
            "title",
            "brief",
            "status",
            "mode",
            "deliverables",
            "objectives",
            "runner",
            "blocked_by",
        ]
    };
    for key in map.keys() {
        if !known.contains(&key.as_str()) {
            let message = match key.as_str() {
                "status" => "the Gateway moves a subtask's status",
                "position" => "only a subtask has a position",
                "blocked_by" => "only a top-level task waits for other tasks",
                _ => "is not a task:update field",
            };
            e.add(key.clone(), message);
        }
    }
    let title = map
        .contains_key("title")
        .then(|| required_text(&mut e, map, "", "title", TITLE_MAX))
        .flatten();
    let brief = map
        .contains_key("brief")
        .then(|| required_text(&mut e, map, "", "brief", BRIEF_MAX))
        .flatten();
    let status = match map.get("status").filter(|_| !subtask) {
        None => None,
        Some(Value::String(s)) => match s.parse::<TaskStatus>() {
            Ok(status) => Some(status.as_str().to_owned()),
            Err(m) => {
                e.add("status", m);
                None
            }
        },
        Some(_) => {
            e.add("status", "must be a string");
            None
        }
    };
    let mode = match map.get("mode").filter(|_| !subtask) {
        None => None,
        Some(Value::String(s)) => match s.parse::<TaskMode>() {
            Ok(mode) => Some(mode),
            Err(m) => {
                e.add("mode", m);
                None
            }
        },
        Some(_) => {
            e.add("mode", "must be automated or interactive");
            None
        }
    };
    let position = match map.get("position").filter(|_| subtask) {
        None => None,
        Some(v) => match v.as_i64() {
            Some(n) if n >= 1 => Some(n),
            _ => {
                e.add("position", "must be a whole number from 1");
                None
            }
        },
    };
    let objectives = crate::objective::parse(&mut e, map.get("objectives"));
    let deliverables = optional_deliverables(&mut e, "deliverables", map.get("deliverables"));
    let blocked_by = if subtask {
        None
    } else {
        dependencies::parse(&mut e, map.get("blocked_by"))
    };
    e.finish()?;
    let runner = if subtask { None } else { runner::field(map)? };
    Ok(Changes {
        title,
        brief,
        status,
        mode,
        position,
        runner,
        objectives,
        deliverables,
        blocked_by,
    })
}

/// `task:update`: a task's title, brief, status (`backlog` or `todo`) and own deliverables, or a subtask's title,
/// brief, position and deliverables. Answers the updated record.
pub(crate) async fn update(id: i64, body: &Value) -> Result<Value, Refusal> {
    let map = object(body)?;
    transaction(async {
        let row = find(id).await?;
        let changes = parse_changes(map, row.parent_id)?;
        let task = row.parent_id.unwrap_or(row.id);
        let updated = match row.parent_id {
            None => update_task(row, changes).await?,
            Some(parent) => update_subtask(find(parent).await?, row, changes).await?,
        };
        publish(UPDATED, task).await?;
        if store::start_record(task)
            .await?
            .is_some_and(|b| b.requested)
            && find(task).await?.status == "backlog"
        {
            promote_after_commit(task).await?;
        }
        show(updated).await
    })
    .await
}

/// A refusal of the move must not undo the saved draft or its request.
pub(crate) async fn promote_after_commit(task: i64) -> Result<(), Refusal> {
    laravel::db::after_commit(move || async move {
        promote(task).await;
        Ok(())
    })
    .await
    .map_err(crate::database_error)
}

pub(crate) async fn recover_requested() -> Result<(), Refusal> {
    for task in store::requested_backlog().await? {
        promote(task).await;
    }
    Ok(())
}

pub(crate) async fn promote(task: i64) {
    if let Err(error) = transaction(async {
        if let Some(row) = store::get(task).await?
            && row.parent_id.is_none()
            && row.status == "backlog"
            && store::start_record(task)
                .await?
                .is_some_and(|b| b.requested && b.instance_id.is_none())
        {
            promote_requested(row).await?;
        }
        Ok(())
    })
    .await
    {
        tracing::warn!(
            task,
            code = error.code,
            "Requested start remains in backlog"
        );
    }
}

/// Use the same transaction and checks as a manual move to todo.
async fn promote_requested(task: Row) -> Result<(), Refusal> {
    let id = task.id;
    let changes = Changes {
        status: Some(TaskStatus::Todo.as_str().to_owned()),
        ..Changes::default()
    };
    update_task(task, changes).await?;
    publish(UPDATED, id).await
}

pub(crate) async fn check_todo(task: &Row) -> Result<(), Refusal> {
    brief::assert_leaves_backlog(
        &task.brief,
        task.objectives.as_deref(),
        task.deliverables.as_deref(),
        &contract_subtasks(&store::subtasks(task.id).await?)?,
    )
}

fn provisioning() -> Refusal {
    Refusal::conflict(
        "tasks.provisioning",
        "The task has reserved an Instance. Retry start or cancel the task.",
    )
}

/// Applies `c` to a task and answers its id.
async fn update_task(mut task: Row, c: Changes) -> Result<i64, Refusal> {
    let current = status_of(&task)?;
    if c.blocked_by.is_some() && !matches!(current, TaskStatus::Backlog | TaskStatus::Todo) {
        return Err(Refusal::conflict(
            "tasks.blocked_by_locked",
            "A task's blocked_by changes only in backlog or todo, before it starts.",
        ));
    }
    if current == TaskStatus::Todo
        && let Some(binding) = store::task_instance(task.id).await?
    {
        // A start that waits for its blockers still takes a change of only its blockers.
        let waits_for_blockers = binding.instance_id.is_none()
            && binding
                .waiting
                .as_ref()
                .is_some_and(|w| w.code == dependencies::BLOCKED);
        if !(c.only_blocked_by() && waits_for_blockers) {
            return Err(provisioning());
        }
    }
    if let Some(ids) = &c.blocked_by {
        dependencies::validate(Some(task.id), ids).await?;
        dependencies::set(task.id, ids).await?;
        if current == TaskStatus::Todo {
            dependencies::changed_after_commit(task.id).await?;
        }
        if c.only_blocked_by() {
            if current == TaskStatus::Todo {
                check_todo(&task).await?;
            }
            return Ok(task.id);
        }
    }
    let subtasks = store::subtasks(task.id).await?;
    if current != TaskStatus::Backlog
        && (c.mode.is_some_and(|m| m != task.mode)
            || (current != TaskStatus::Todo && (c.title.is_some() || c.brief.is_some())))
    {
        return Err(not_in_backlog());
    }
    if let Some(mode) = c.mode {
        if mode.is_interactive() && !subtasks.is_empty() {
            return Err(crate::validation(
                "mode: clear subtasks before switching a task to interactive",
            ));
        }
        task.mode = mode;
    }
    if let Some(objectives) = c.objectives {
        if !matches!(current, TaskStatus::Backlog | TaskStatus::Todo) {
            return Err(not_in_backlog());
        }
        if !subtasks.is_empty() || task.deliverables.as_ref().is_some_and(|d| !d.is_empty()) {
            return Err(crate::validation(
                "objectives: a checklist requires a standalone task without deliverables",
            ));
        }
        task.objectives = Some(objectives);
    }
    if let Some(deliverables) = c.deliverables {
        if task.objectives.is_some() {
            return Err(crate::validation("deliverables: this task has objectives"));
        }
        if !subtasks.is_empty() {
            return Err(Refusal::conflict(
                "tasks.deliverables_locked",
                "This task has subtasks: each subtask holds its own deliverables.",
            ));
        }
        if !matches!(current, TaskStatus::Backlog | TaskStatus::Todo) {
            return Err(deliverables_locked());
        }
        task.deliverables = Some(deliverables);
    }
    if let Some(change) = c.runner {
        if !matches!(current, TaskStatus::Backlog | TaskStatus::Todo) {
            return Err(Refusal::conflict(
                "tasks.runner_locked",
                "The task's runner changes only in backlog or todo.",
            ));
        }
        let runner = change.runner();
        if let Some(runner) = &runner {
            runner::check_override(task.project_id, runner).await?;
        }
        task.runner = runner;
    }
    task.title = c.title.unwrap_or(task.title);
    task.brief = c.brief.unwrap_or(task.brief);
    let now = Utc::now();
    if let Some(next) = c.status {
        let next: TaskStatus = next.parse().map_err(|m: String| crate::validation(m))?;
        if next != current {
            // task:update moves a task only between backlog and todo; the Gateway moves it from there.
            let allowed = matches!(
                (current, next),
                (TaskStatus::Backlog, TaskStatus::Todo) | (TaskStatus::Todo, TaskStatus::Backlog)
            );
            if !allowed {
                return Err(Refusal::new(
                    422,
                    "tasks.status_move_refused",
                    "task:update moves a task only between backlog and todo; task:start, task:cancel and task:complete move it from there.",
                ));
            }
            if next == TaskStatus::Todo {
                task.ready_at = task.ready_at.or(Some(now));
            } else {
                store::dequeue(task.id).await?;
            }
            next.as_str().clone_into(&mut task.status);
        }
    }
    if status_of(&task)? == TaskStatus::Todo {
        brief::assert_leaves_backlog(
            &task.brief,
            task.objectives.as_deref(),
            task.deliverables.as_deref(),
            &contract_subtasks(&subtasks)?,
        )?;
    }
    store::save(&task, now).await?;
    // A material change makes a new brief version, which no earlier verdict covers, before the task can queue.
    brief_review::record(task.id, now).await?;
    if current == TaskStatus::Backlog && status_of(&task)? == TaskStatus::Todo {
        lifecycle::enter_todo(&task).await?;
    }
    Ok(task.id)
}

/// Applies `c` to a subtask of `task` and answers the subtask's id.
async fn update_subtask(task: Row, mut subtask: Row, c: Changes) -> Result<i64, Refusal> {
    let task_status = status_of(&task)?;
    let status = subtask_status_of(&subtask)?;
    let backlog = task_status == TaskStatus::Backlog;
    // A subtask that has not started still changes after its task left backlog, under the todo contract.
    let todo_outside_backlog = status == SubtaskStatus::Todo && task_status.open_after_backlog();
    if !backlog && !todo_outside_backlog {
        return Err(
            if c.deliverables.is_some() && status != SubtaskStatus::Todo {
                deliverables_locked()
            } else {
                not_in_backlog()
            },
        );
    }
    if todo_outside_backlog {
        let label = format!(
            "#{} \"{}\"",
            subtask.id,
            c.title.as_deref().unwrap_or(&subtask.title)
        );
        if let Some(brief) = &c.brief {
            brief::assert_subtask_brief(&label, brief)?;
        }
        if let Some(deliverables) = &c.deliverables {
            brief::assert_subtask_deliverables(&task.brief, Some(&label), deliverables)?;
        }
    }
    let now = Utc::now();
    subtask.title = c.title.unwrap_or(subtask.title);
    subtask.brief = c.brief.unwrap_or(subtask.brief);
    if let Some(deliverables) = c.deliverables {
        subtask.deliverables = Some(deliverables);
    }
    store::save(&subtask, now).await?;
    if let Some(position) = c.position
        && Some(position) != subtask.position
    {
        let siblings = store::subtasks(task.id).await?;
        let count = i64::try_from(siblings.len()).unwrap_or(i64::MAX);
        let current = subtask.position.unwrap_or(0);
        if todo_outside_backlog {
            // Only within the todo tail: after every subtask that has started or ended.
            let mut tail_start = 1;
            for s in &siblings {
                if subtask_status_of(s)? != SubtaskStatus::Todo {
                    tail_start = tail_start.max(s.position.unwrap_or(0) + 1);
                }
            }
            if current < tail_start || position < tail_start || position > count {
                return Err(crate::validation(
                    "position: a todo subtask can move only within the todo tail",
                ));
            }
        } else if position > count {
            return Err(crate::validation(format!(
                "position: must be between 1 and {count}"
            )));
        }
        let mut ids: Vec<i64> = siblings
            .iter()
            .map(|s| s.id)
            .filter(|id| *id != subtask.id)
            .collect();
        let at = usize::try_from(position - 1).unwrap_or(0).min(ids.len());
        ids.insert(at, subtask.id);
        store::assign_positions(task.id, &ids, now).await?;
    }
    // A subtask is part of its task's brief: changing it makes a new version of the task's brief.
    brief_review::record(task.id, now).await?;
    Ok(subtask.id)
}

// ---- destroy ----

/// Delete an unreserved todo task or a backlog subtask and return its last view.
pub(crate) async fn destroy(id: i64) -> Result<Value, Refusal> {
    transaction(async {
        let subtask = find(id).await?;
        let Some(parent) = subtask.parent_id else {
            if status_of(&subtask)? != TaskStatus::Todo {
                return Err(Refusal::conflict(
                    "tasks.not_a_subtask",
                    "Delete an unreserved todo task or a subtask of a backlog task.",
                ));
            }
            if store::task_instance(id).await?.is_some() {
                return Err(provisioning());
            }
            let gone = view(&subtask).await?;
            dependencies::task_deleting(id).await?;
            store::delete(id).await?;
            publish(DELETED, id).await?;
            return Ok(gone);
        };
        let task = find(parent).await?;
        if status_of(&task)? != TaskStatus::Backlog {
            return Err(not_in_backlog());
        }
        let gone = view(&subtask).await?;
        store::delete(subtask.id).await?;
        let ids: Vec<i64> = store::subtasks(task.id)
            .await?
            .iter()
            .map(|s| s.id)
            .collect();
        let now = Utc::now();
        store::assign_positions(task.id, &ids, now).await?;
        brief_review::record(task.id, now).await?;
        publish(UPDATED, task.id).await?;
        Ok(gone)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_round_trip_and_refuse_garbage() {
        assert_eq!(decode_cursor(&encode_cursor(42)), Some(42));
        assert_eq!(decode_cursor("zz"), None);
        assert_eq!(decode_cursor("3"), None);
        assert_eq!(decode_cursor(&encode_cursor(0)), None);
    }

    #[test]
    fn list_arguments_take_typed_values_or_text() {
        let typed = ListArgs::parse(
            json!({"project_id": 3, "status": "todo", "needs_attention": true, "limit": 5})
                .as_object()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(typed.filter.project_id, Some(3));
        assert_eq!(typed.filter.status.as_deref(), Some("todo"));
        assert_eq!(typed.filter.needs_attention, Some(true));
        assert_eq!(typed.limit, 5);
        let text = ListArgs::parse(
            json!({"project_id": "3", "needs_attention": "false", "limit": "200"})
                .as_object()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(text.filter.needs_attention, Some(false));
        assert_eq!(text.limit, 200);
        let refused = ListArgs::parse(
            json!({"status": "settling", "limit": 0, "needs_attention": "maybe", "parent_id": 1})
                .as_object()
                .unwrap(),
        )
        .unwrap_err();
        let fields = refused.details.unwrap()["fields"].clone();
        for field in ["status", "limit", "needs_attention", "parent_id"] {
            assert!(fields[field].is_array(), "{field}");
        }
    }

    #[test]
    fn task_ids_are_whole_numbers_from_one() {
        assert_eq!(task_id(&json!(7)).unwrap(), 7);
        assert_eq!(task_id(&json!("7")).unwrap(), 7);
        assert!(task_id(&json!(0)).is_err());
        assert!(task_id(&json!("x")).is_err());
    }
}
