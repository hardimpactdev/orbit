//! `task:create`, `task:list`, `task:show`, `task:update` and `task:destroy`: the task records, their shape rules and
//! their JSON. The HTTP routes and the MCP tools both call these.
//!
//! A task is prepared in `backlog`, freely. It moves to `todo` only under the todo brief contract ([`crate::brief`]):
//! Ordered objectives belong to the task. Queued work stays editable until reservation.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use orbit_extension::{
    Caller, Host, Refusal, TaskPageAsk, TaskPageFacts,
    insights::{FinishedPlace, finished_window},
    live::{self, Audience, LiveEvent, RecordId},
    task_groups::TaskEnd,
};
use orbit_hub_operations::task::{
    HubTaskState, TaskAction, TaskConnServer, TaskInstanceState, TaskObjective, TaskPower,
    TaskSetup,
};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::brief::{self, draft};
use crate::brief_review;
use crate::dependencies;
use crate::lifecycle::{self, End};
use crate::model::{TaskMode, TaskStatus};
use crate::owner::Owner;
use crate::problem;
use crate::runner::{self, Runner};
use crate::store::{
    self, DONE_TIME, Filter, New, Row,
    summary::{self, Depth, ProjectInfo, Summary},
};
use crate::trim_text;
use crate::validation::Errors;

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

/// Invalidate the task list and detail, and tell the task's owner what changed ([`crate::deliveries`]). Called in the
/// change's own transaction.
pub(crate) async fn publish(kind: &'static str, task_id: i64) -> Result<(), Refusal> {
    live::publish(LiveEvent {
        kind,
        id: RecordId::Number(task_id),
        audience: Audience::Fleet,
        data: TaskChanged { task_id },
    })
    .await?;
    crate::deliveries::observe(task_id).await
}

pub(crate) fn status_of(row: &Row) -> Result<TaskStatus, Refusal> {
    row.status.parse().map_err(|e| {
        crate::database_error(laravel::Error::msg(format!(
            "stored task status {:?}: {e}",
            row.status
        )))
    })
}

// ---- views ----

/// Historical board rows are readable, but have no lifecycle commands.
pub(crate) fn board_status(row: &Row) -> Result<Option<TaskStatus>, Refusal> {
    match row.status.as_str() {
        "reserved" | "settling" => Ok(None),
        _ => status_of(row).map(Some),
    }
}

/// Why the task needs attention, with the failed Conn run behind a `turn_failed` flag.
fn attention_view(task: &Row, data: &Summary) -> Option<Value> {
    task.attention.as_ref().map(|attention| {
        json!({
            "reason": attention.reason,
            "message": attention.message,
            "since": attention.since,
            "failure": data.failure,
        })
    })
}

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

/// The tasks of one read with everything they show, loaded in a number of queries that does not grow with the page.
struct Loaded {
    records: summary::Page,
    /// When the page was read, which decides how long a merge refusal stands.
    now: DateTime<Utc>,
    /// Whether an API read shows the page, which adds each task's `hub`. A broadcast or a write's answer does not.
    read: bool,
    /// Present only for a caller with Hub access. Missing evidence leaves the task records readable.
    fleet: Option<Fleet>,
}

/// What the fleet says about the page's open tasks.
struct Fleet {
    /// None when it could not be read, which leaves every task instance unknown and offers no start.
    facts: Option<TaskPageFacts>,
    /// The preview domain of each manual task that can have one.
    domains: HashMap<i64, String>,
}

impl Loaded {
    async fn new(reader: Option<Reader<'_>>, rows: &[Row], depth: Depth) -> Result<Self, Refusal> {
        let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
        let mut records = summary::load(&ids, depth).await?;
        let authorized = match reader {
            Some(reader) if matches!(reader.host.hub_access(reader.caller).await, Ok(true)) => {
                Some(reader)
            }
            _ => None,
        };
        crate::workflow::page_state(rows, depth, &mut records).await?;
        let fleet = match authorized {
            Some(reader) => Some(Fleet::new(reader, rows, &records, depth).await),
            None => None,
        };
        Ok(Self {
            records,
            now: Utc::now(),
            read: reader.is_some(),
            fleet,
        })
    }
}

impl Fleet {
    async fn new(reader: Reader<'_>, rows: &[Row], page: &summary::Page, depth: Depth) -> Self {
        let mut ask = TaskPageAsk {
            consumer: reader.caller.node().map(str::to_owned),
            ..TaskPageAsk::default()
        };
        let mut domains = HashMap::new();
        for task in rows {
            // Historical board statuses and ended tasks show no fleet state.
            let Ok(Some(status)) = board_status(task) else {
                continue;
            };
            let data = page.tasks.get(&task.id);
            let binding = data.and_then(Summary::binding);
            if status.ended() {
                if status == TaskStatus::Completed
                    && let Some(binding) = binding
                {
                    match binding.instance_id {
                        Some(id) => ask.instances.push(id),
                        None => ask.reserved.push((task.project_id, binding.name.clone())),
                    }
                }
                continue;
            }
            match binding.map(|b| (b, b.instance_id)) {
                Some((binding, Some(id))) => {
                    ask.instances.push(id);
                    ask.operations
                        .extend(data.and_then(|data| data.wake.operation()));
                    if depth == Depth::Full
                        && let Some(domain) = lifecycle::preview_domain(reader.host, task, binding)
                    {
                        ask.domains.push(domain.clone());
                        domains.insert(task.id, domain);
                    }
                    continue;
                }
                Some((binding, None)) => {
                    ask.reserved.push((task.project_id, binding.name.clone()));
                }
                None => {}
            }
            if matches!(status, TaskStatus::Backlog | TaskStatus::Todo) {
                ask.projects.push(task.project_id);
            }
        }
        let facts = reader
            .host
            .task_page(&ask)
            .await
            .inspect_err(|error| {
                tracing::warn!(
                    code = error.code,
                    "Could not read the fleet for a task page"
                );
            })
            .ok();
        Self { facts, domains }
    }
}

/// Reads `rows` and shows each with `view`.
async fn shown(
    reader: Option<Reader<'_>>,
    rows: &[Row],
    depth: Depth,
    lane: Option<&str>,
) -> Result<Vec<Value>, Refusal> {
    let mut page = Loaded::new(reader, rows, depth).await?;
    rows.iter()
        .map(|task| {
            let data = page.records.tasks.remove(&task.id).unwrap_or_default();
            match depth {
                Depth::Full => task_view(task, &data, &page, lane),
                Depth::Summary => summary_view(task, &data, &page),
            }
        })
        .collect()
}

/// One top-level task as `task:show` shows it.
async fn shown_task(reader: Option<Reader<'_>>, task: &Row) -> Result<Value, Refusal> {
    let mut views = shown(reader, std::slice::from_ref(task), Depth::Full, None).await?;
    Ok(views.pop().unwrap_or_default())
}

fn start_waiting(data: &Summary) -> Value {
    let waiting = data.start.as_ref().and_then(|s| s.waiting.as_ref());
    json!(waiting.map(|w| {
        json!({
            "code": w.code,
            "message": w.message,
            "since": w.since,
            "position": data.position,
            // A start that waits for its blockers names the ones that have not completed.
            "blocker_ids": data.blocked().then_some(&data.blockers),
        })
    }))
}

/// Why a requested wake waits for capacity or its owner. Null once admitted or no longer needed.
fn wake_waiting(data: &Summary) -> Value {
    json!(
        data.wake
            .waiting
            .as_ref()
            .map(|w| { json!({"code": w.code, "message": w.message, "since": w.since}) })
    )
}

fn readiness(r: &Row, project: Option<&ProjectInfo>) -> Option<brief::Readiness> {
    (r.status == "backlog").then(|| {
        brief::readiness(
            &r.brief,
            r.objectives.as_deref(),
            project.and_then(|p| p.check.as_deref()),
        )
    })
}

/// When the task group last changed or its running agent turn last showed progress: the latest of its own
/// `updated_at`, its subtasks' `updated_at` and the turn's last progress. Turn progress never moves
/// `updated_at`, which `task-insights` reads as the clock of a stuck admission refusal.
fn last_activity_at(r: &Row, data: &Summary) -> DateTime<Utc> {
    data.latest
        .map_or(r.updated_at, |time| time.max(r.updated_at))
}

/// A verbatim Markdown link (`[Title](orbit://task/<id>)`) that opens the task in Conn. The label's
/// brackets and backslashes are escaped, so a title reads as written.
fn task_link(id: i64, title: &str) -> String {
    let mut label = String::with_capacity(title.len());
    for ch in title.trim().chars() {
        match ch {
            '\\' | '[' | ']' => label.extend(['\\', ch]),
            '\r' | '\n' => label.push(' '),
            _ => label.push(ch),
        }
    }
    format!("[{label}](orbit://task/{id})")
}

/// A task as `task:show` and the default `task:list` show it: its Project, status, attention, own deliverables, subtasks,
/// readiness while in `backlog`, and times.
fn task_view(r: &Row, data: &Summary, page: &Loaded, lane: Option<&str>) -> Result<Value, Refusal> {
    let status = if lane.is_some() {
        board_status(r)?
    } else {
        Some(status_of(r)?)
    };
    let project = page.records.projects.get(&r.project_id);
    let details = &data.details;
    let binding = data.binding();
    let instance = binding.and_then(|i| i.instance_id);
    let readiness = readiness(r, project);
    // A conflicting override must remain readable so it can be cleared.
    let runner = if instance.is_some() {
        details.runner.clone()
    } else {
        project.map_or_else(
            || r.runner.clone(),
            |project| {
                project
                    .placement
                    .resolve(r.runner.as_ref())
                    .unwrap_or_else(|_| r.runner.clone())
            },
        )
    };
    let hub = hub_state(
        r,
        status,
        project,
        data,
        readiness.as_ref(),
        page.fleet.as_ref(),
    );
    // The private source link is shown only to a caller with Hub access, never on a broadcast or an unread view.
    let source = if page.fleet.is_some() {
        draft::SourceLink::Shown
    } else {
        draft::SourceLink::Hidden
    };
    let mut view = json!({
        "id": r.id,
        "parent_id": null,
        "project": project_view(project.map(|p| &p.project), r.project_id),
        "instance_id": instance,
        "start_waiting": start_waiting(data),
        "wake_waiting": wake_waiting(data),
        "start_requested_at": time(data.start.as_ref().and_then(|i| i.requested_at)),
        "title": r.title,
        "link": task_link(r.id, &r.title),
        "brief": r.brief,
        "status": r.status,
        "mode": r.mode,
        "owner": r.owner,
        "manual_gate": data.gate.as_ref().map(|gate| &gate["gate"]),
        "manual_gate_context": data.gate,
        "interactive": data.interactive,
        "corrections": crate::correction::history(&details.corrections, status),
        "issue": r.issue,
        "runner": runner::view(runner.as_ref()),
        "last_admission_refusal": r.admission_refusal,
        "merge_commit_sha": r.deploy.merge_commit_sha,
        "deployed_at": time(r.deploy.deployed_at),
        "deploy_commit": r.deploy.commit,
        "deploy_release_id": r.deploy.release_id,
        "deploy_outcome": r.deploy.outcome,
        "needs_attention": r.attention.is_some(),
        "attention": attention_view(r, data),
        "problem": problem::of(r, data, page.now),
        "deliverables": r.deliverables,
        "blocked_by": dependencies::view(&details.blocked_by),
        "subtasks": details.subtasks.iter().map(subtask_view).collect::<Vec<_>>(),
        "todo_readiness": readiness,
        "brief_review": brief_review::view(&details.review),
        "provenance": draft::shown(details.provenance.as_ref(), source),
        "ready_at": time(r.ready_at),
        "started_at": time(r.started_at),
        "ended_at": time(r.ended_at),
        "created_at": r.created_at,
        "updated_at": r.updated_at,
        "last_activity_at": last_activity_at(r, data),
        "archived_at": time(r.archived_at),
    });
    data.card.show(r, &mut view);
    if let Some(items) = &r.objectives {
        view["objectives"] = json!(items);
    }
    if status.is_some()
        && let Some(binding) = binding
        && let Some(Fleet {
            facts: Some(facts),
            domains,
        }) = &page.fleet
        && let Some(domain) = domains.get(&r.id)
    {
        let copy = facts.instances.iter().find(|i| Some(i.id) == instance);
        let route = facts.routes.iter().find(|route| route.domain == *domain);
        if let Some(preview) = lifecycle::live_preview(r, binding, domain, copy, route) {
            view["interactive"]["preview"] = json!(preview);
        }
    }
    if page.read {
        view["hub"] = json!(hub);
    }
    Ok(view)
}

/// What the caller may do with the task and how its task instance stands. Never put caller actions on a broadcast
/// event. Without Hub access, for an ended or historical task or without its Project, it offers nothing.
fn hub_state(
    task: &Row,
    status: Option<TaskStatus>,
    project: Option<&ProjectInfo>,
    data: &Summary,
    readiness: Option<&brief::Readiness>,
    fleet: Option<&Fleet>,
) -> HubTaskState {
    let mut hub = HubTaskState::default();
    let (Some(status), Some(project), Some(fleet)) = (status, project, fleet) else {
        return hub;
    };
    if status.ended() {
        let binding = data.binding();
        if status == TaskStatus::Completed && binding.is_some() {
            let facts = fleet.facts.as_ref();
            let observed = crate::wake::observe(facts, task, status, binding, &data.wake);
            hub.instance_state = observed.state;
            hub.instance_id = observed.instance_id();
            if let Some(copy) = observed.facts.as_ref() {
                hub.power = match copy.power.as_str() {
                    "awake" => TaskPower::Awake,
                    "asleep" => TaskPower::Asleep,
                    _ => TaskPower::Unknown,
                };
                hub.setup = match copy.status.as_str() {
                    "active" => TaskSetup::Ready,
                    "creating" | "failed" | "destroying" => TaskSetup::NotReady,
                    _ => TaskSetup::Unknown,
                };
                if hub.power != TaskPower::Awake || hub.setup != TaskSetup::Ready {
                    hub.conn_server = TaskConnServer::Unavailable;
                } else if facts
                    .and_then(|facts| facts.environments.get(&copy.id))
                    .is_some_and(|environment| data.agents_match(environment))
                {
                    hub.conn_server = TaskConnServer::Usable;
                }
            }
            if End::Complete.check(task).is_ok() {
                hub.available_actions.push(TaskAction::Complete);
            }
        }
        return hub;
    }
    let facts = fleet.facts.as_ref();
    let binding = data.binding();
    let instance = binding.and_then(|b| b.instance_id);
    let observed = crate::wake::observe(facts, task, status, binding, &data.wake);
    hub.instance_state = observed.state;
    hub.instance_id = observed.instance_id();
    if status.active() || instance.is_some() {
        // A missing, unreadable or mismatched task instance offers nothing.
        let Some(copy) = observed.facts.as_ref() else {
            return hub;
        };
        hub.power = match copy.power.as_str() {
            "awake" => TaskPower::Awake,
            "asleep" => TaskPower::Asleep,
            _ => TaskPower::Unknown,
        };
        hub.setup = match copy.status.as_str() {
            "active" => TaskSetup::Ready,
            "creating" | "failed" | "destroying" => TaskSetup::NotReady,
            _ => TaskSetup::Unknown,
        };
        if hub.power != TaskPower::Awake || hub.setup != TaskSetup::Ready {
            hub.conn_server = TaskConnServer::Unavailable;
        } else if facts
            .and_then(|facts| facts.environments.get(&copy.id))
            .is_some_and(|environment| data.agents_match(environment))
        {
            hub.conn_server = TaskConnServer::Usable;
        }
    }
    // A Conn Server is optional for lifecycle commands, including recovery before the first turn.
    let admitted = |admission| {
        instance.is_some()
            || facts
                .is_some_and(|facts| lifecycle::admits(facts, task, &admission, &project.placement))
    };
    if readiness.is_some_and(|r| r.ready) && admitted(lifecycle::StartAdmission::Todo) {
        hub.available_actions.push(TaskAction::MoveToTodo);
    }
    // A task paused at a gate goes on with task:step.
    if (data.gate.is_none() || crate::wake::flagged(task))
        && lifecycle::judge_start(task, instance, project.check.as_deref(), &data.publication)
            .is_ok()
        && admitted(lifecycle::StartAdmission::Start)
    {
        hub.available_actions.push(TaskAction::Start);
    }
    if task.mode.is_manual()
        && status.active()
        && task.merged_at.is_none()
        && matches!(
            observed.state,
            TaskInstanceState::Awake | TaskInstanceState::Asleep
        )
        && data.gate.as_ref().is_some_and(|gate| {
            gate.get("actions")
                .and_then(Value::as_array)
                .is_some_and(|actions| {
                    actions.iter().any(|action| {
                        action
                            .as_str()
                            .is_some_and(|name| name != "implement" || task.owner.is_some())
                    })
                })
        })
    {
        hub.available_actions.push(TaskAction::Step);
    }
    // Complete may confirm a publication on GitHub. The read never asks GitHub itself.
    if End::Complete.check(task).is_ok() && (task.merged_at.is_some() || data.card.pull.is_some()) {
        hub.available_actions.push(TaskAction::Complete);
    }
    if End::Cancel.check(task).is_ok() {
        hub.available_actions.push(TaskAction::Cancel);
    }
    if let Some(offer) = crate::correction::summary_offer(data, &observed) {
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
        return shown_task(None, r).await;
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
    let (mut shown, evidence) = if let Some(group) = row.parent_id {
        (view(&row).await?, crate::evidence::of(group, Some(row.id)))
    } else {
        (
            shown_task(Some(reader), &row).await?,
            crate::evidence::of(row.id, None),
        )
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
        shown["interventions"] = crate::interventions::view(row.id).await?;
        // Only this authorized read shows the prompt a gate holds.
        if shown["manual_gate_context"]["next_turn"].is_object() {
            shown["manual_gate_context"]["next_turn"]["prompt"] =
                json!(crate::workflow::gate::held_prompt(row.id).await?);
        }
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
    /// The end key and ID of the last task shown in Done or a finished span.
    pub after: Option<(String, i64)>,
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
                "view" if value == "summary" => parsed.filter.summary = true,
                "view" => e.add("view", "must be summary"),
                "lane" => match value.as_str() {
                    Some(lane @ ("backlog" | "todo" | "in_progress" | "done" | "open")) => {
                        parsed.filter.lane = Some(lane.to_owned());
                    }
                    _ => e.add("lane", "must be backlog, todo, in_progress, done or open"),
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
                "finished_from" | "finished_before" if value.is_string() => {}
                "finished_from" | "finished_before" => e.add(key.clone(), "must be a string"),
                // It is read below, as what it holds depends on the order.
                "cursor" => {}
                _ => e.add(key.clone(), "is not a task:list filter"),
            }
        }
        if args.contains_key("status") && args.contains_key("lane") {
            e.add("lane", "cannot be combined with status");
        }
        let text = |name: &str| args.get(name).and_then(Value::as_str);
        match finished_window(text("finished_from"), text("finished_before")) {
            Ok(ended) => parsed.filter.ended = ended,
            Err((name, message)) => e.add(name, message),
        }
        let status = parsed.filter.status.as_deref();
        if parsed.filter.ended.is_some()
            && !matches!(status, Some("completed" | "failed" | "cancelled"))
        {
            e.add(
                "status",
                "must be completed, failed or cancelled with finished_from",
            );
        }
        if let Some(cursor) = args.get("cursor") {
            let cursor = cursor.as_str().and_then(cursor_text);
            let known = match &parsed.filter.ended {
                None if parsed.filter.lane.as_deref() == Some("done") => {
                    parsed.after = cursor.as_deref().and_then(done_position);
                    parsed.after.is_some()
                }
                None => {
                    parsed.before = cursor.and_then(|text| task_position(&text));
                    parsed.before.is_some()
                }
                Some(ended) => {
                    let place = cursor.and_then(|text| FinishedPlace::parse(&text, ended));
                    parsed.after = place.and_then(|p| Some((p.at, task_position(&p.id)?)));
                    parsed.after.is_some()
                }
            };
            if !known {
                e.add("cursor", "is not a cursor from meta.next_cursor");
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

fn done_position(text: &str) -> Option<(String, i64)> {
    let (at, id) = text.strip_prefix("done|")?.split_once('|')?;
    if !at.is_empty() {
        let instant = chrono::NaiveDateTime::parse_from_str(at, DONE_TIME).ok()?;
        if instant.format(DONE_TIME).to_string() != at {
            return None;
        }
    }
    Some((at.to_owned(), task_position(id)?))
}

/// The opaque cursor for lists ordered by ID alone.
pub(crate) fn encode_cursor(id: i64) -> String {
    encode_text(&id.to_string())
}

fn encode_text(position: &str) -> String {
    use std::fmt::Write as _;
    position.bytes().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

pub(crate) fn decode_cursor(cursor: &str) -> Option<i64> {
    task_position(&cursor_text(cursor)?)
}

fn task_position(text: &str) -> Option<i64> {
    text.parse().ok().filter(|id| *id >= 1)
}

fn cursor_text(cursor: &str) -> Option<String> {
    if cursor.is_empty() || !cursor.len().is_multiple_of(2) {
        return None;
    }
    let bytes = (0..cursor.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(cursor.get(i..i + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes).ok()
}

/// Top-level tasks with a cursor in the same order as the SQL page.
pub(crate) async fn list(reader: Reader<'_>, args: &ListArgs) -> Result<Value, Refusal> {
    let (filter, limit) = (&args.filter, args.limit + 1);
    let (mut rows, next) = match &filter.ended {
        None if filter.lane.as_deref() == Some("done") => {
            let found = store::list_done(filter, args.after.as_ref(), limit).await?;
            let next = (found.len() > args.limit).then(|| {
                let (key, row) = &found[args.limit - 1];
                encode_text(&format!("done|{key}|{}", row.id))
            });
            (found.into_iter().map(|(_, row)| row).collect(), next)
        }
        None => {
            let rows = store::list(filter, args.before, limit).await?;
            let next = (rows.len() > args.limit).then(|| encode_cursor(rows[args.limit - 1].id));
            (rows, next)
        }
        Some(ended) => {
            let found = store::list_ended(filter, ended, args.after.as_ref(), limit).await?;
            let next = (found.len() > args.limit).then(|| {
                let (at, row) = &found[args.limit - 1];
                encode_text(
                    &FinishedPlace {
                        at: at.clone(),
                        id: row.id.to_string(),
                    }
                    .position(),
                )
            });
            (found.into_iter().map(|(_, row)| row).collect(), next)
        }
    };
    rows.truncate(args.limit);
    let depth = if args.filter.summary {
        Depth::Summary
    } else {
        Depth::Full
    };
    let data = shown(Some(reader), &rows, depth, args.filter.lane.as_deref()).await?;
    let mut meta = json!({"next_cursor": next});
    // The totals are the board's, over every task there is. A span reads only what ended in it.
    if filter.ended.is_none() {
        meta["lane_counts"] = json!(store::lane_counts(filter).await?);
    }
    Ok(json!({"data": data, "meta": meta}))
}

fn summary_view(r: &Row, data: &Summary, page: &Loaded) -> Result<Value, Refusal> {
    let status = board_status(r)?;
    let project = page.records.projects.get(&r.project_id);
    let readiness = readiness(r, project);
    let hub = hub_state(
        r,
        status,
        project,
        data,
        readiness.as_ref(),
        page.fleet.as_ref(),
    );
    let mut view = json!({
        "id": r.id,
        "parent_id": null,
        "project": project_view(project.map(|p| &p.project), r.project_id),
        "instance_id": data.binding().and_then(|s| s.instance_id),
        "start_waiting": start_waiting(data),
        "wake_waiting": wake_waiting(data),
        "start_requested_at": data.start.as_ref().and_then(|s| s.requested_at),
        "title": r.title,
        "link": task_link(r.id, &r.title),
        "status": r.status,
        "mode": r.mode,
        "owner": r.owner,
        "manual_gate": data.gate.as_ref().map(|gate| &gate["gate"]),
        "manual_gate_context": data.gate,
        "issue": r.issue,
        "last_admission_refusal": r.admission_refusal,
        "merge_commit_sha": r.deploy.merge_commit_sha,
        "deployed_at": r.deploy.deployed_at,
        "deploy_commit": r.deploy.commit,
        "deploy_release_id": r.deploy.release_id,
        "deploy_outcome": r.deploy.outcome,
        "needs_attention": r.attention.is_some(),
        "attention": attention_view(r, data),
        "problem": problem::of(r, data, page.now),
        "subtask_counts": data.counts,
        "todo_readiness": readiness,
        "ready_at": r.ready_at,
        "started_at": r.started_at,
        "ended_at": r.ended_at,
        "created_at": r.created_at,
        "updated_at": r.updated_at,
        "last_activity_at": last_activity_at(r, data),
        "archived_at": r.archived_at,
        "hub": hub,
    });
    data.card.show(r, &mut view);
    Ok(view)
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

pub(crate) async fn create(by: Option<Reader<'_>>, body: &Value) -> Result<Value, Refusal> {
    let map = object(body)?;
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
            "owner",
            "issue",
            "runner",
            "objectives",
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
    let title = e.required_text(map, "", "title", TITLE_MAX);
    let brief = e.required_text(map, "", "brief", BRIEF_MAX);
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
        // The Project's `task_mode` decides once the task is made.
        None | Some(Value::Null) => Some(None),
        Some(Value::String(s)) => match s.parse::<TaskMode>() {
            Ok(mode) => Some(Some(mode)),
            Err(m) => {
                e.add("mode", m);
                None
            }
        },
        Some(_) => {
            e.add("mode", "must be manual or autopilot");
            None
        }
    };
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
    let mut runner = runner::field(map)?.and_then(runner::Change::runner);
    let objectives = crate::objective::parse(&mut e, map.get("objectives"));
    if objectives.is_none() && !map.contains_key("objectives") {
        e.add("objectives", "is required");
    }
    let blocked_by = dependencies::parse(&mut e, map.get("blocked_by"));
    let owner = crate::owner::parse(&mut e, map).flatten();
    let draft = draft::parse(&mut e, map);
    e.finish()?;
    let (
        Some(project_id),
        Some(title),
        Some(brief),
        Some(status),
        Some(mode),
        Some(issue),
        Some(objectives),
    ) = (project_id, title, brief, status, mode, issue, objectives)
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
            && let Some(task) = draft::replay(scope, submission, &draft.fingerprint, map).await?
        {
            // A retry, or Save followed by Save and start: the same task, with its start recorded once.
            if draft.start && draft::start(task).await? {
                publish(UPDATED, task).await?;
            }
            return created(task).await;
        }
        if let Some(runner) = &mut runner {
            runner::check_override(project_id, runner).await?;
        }
        let mode = match mode {
            Some(mode) => mode,
            None => crate::maintenance::settings::task_mode(project_id).await?,
        };
        let id = insert_task(NewTask {
            project_id,
            title,
            brief,
            status,
            mode,
            issue,
            runner,
            objectives,
            blocked_by: blocked_by.unwrap_or_default(),
            owner,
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

/// The created (or replayed) draft as `task:create` answers it. Only a caller with Hub access records a source link,
/// and the same caller retries, so it reads the link back.
async fn created(id: i64) -> Result<Value, Refusal> {
    let mut shown = show(id).await?;
    shown["provenance"] = draft::view(id, draft::SourceLink::Shown).await?;
    Ok(shown)
}

pub(crate) struct NewTask {
    pub project_id: i64,
    pub title: String,
    pub brief: String,
    pub status: TaskStatus,
    pub mode: TaskMode,
    pub issue: Option<i64>,
    pub runner: Option<Runner>,
    pub objectives: Vec<TaskObjective>,
    /// The top-level tasks this task waits for before it starts.
    pub blocked_by: Vec<i64>,
    /// The Conn thread that steers it.
    pub owner: Option<Owner>,
    /// The system reviewer whose approval of version 1 of the brief is recorded with the group.
    pub approved_by: Option<&'static str>,
}

pub(crate) async fn create_ready(
    project_id: i64,
    draft: orbit_extension::task_groups::ReadyTaskGroup,
) -> Result<i64, Refusal> {
    insert_task(ready(project_id, draft)?).await
}

/// [`create_ready`] without its queued start, for a caller that binds the task to an Instance itself.
pub(crate) async fn record_ready(
    project_id: i64,
    draft: orbit_extension::task_groups::ReadyTaskGroup,
) -> Result<i64, Refusal> {
    record_task(ready(project_id, draft)?).await
}

fn ready(
    project_id: i64,
    draft: orbit_extension::task_groups::ReadyTaskGroup,
) -> Result<NewTask, Refusal> {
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
    if draft.review.trim().is_empty() || draft.review.contains('\0') {
        return Err(crate::validation("review: provide a verification note"));
    }
    let mut objective = crate::objective::review("review", draft.review);
    if !draft.items.is_empty() {
        objective.verify_note = Some(format!("{}\n{}", draft.review, draft.items.join("\n")));
    }
    Ok(NewTask {
        project_id,
        title: draft.title,
        brief: draft.brief,
        status: TaskStatus::Todo,
        mode: TaskMode::Autopilot,
        issue: None,
        runner: None,
        objectives: vec![objective],
        blocked_by: Vec::new(),
        owner: None,
        // The Hub authored this brief, so its own version is approved with it; a later edit invalidates that verdict.
        approved_by: Some(brief_review::CREATE_READY),
    })
}

/// The manual Backlog task an annotation batch creates ([`crate::annotator_batch`]), in the caller's transaction
/// with its provenance and requested start.
pub(crate) async fn create_annotator_task(
    project_id: i64,
    title: String,
    brief: String,
    objectives: Vec<TaskObjective>,
    source_link: Option<String>,
) -> Result<i64, Refusal> {
    let id = insert_task(NewTask {
        project_id,
        title,
        brief,
        status: TaskStatus::Backlog,
        mode: TaskMode::Manual,
        issue: None,
        runner: None,
        objectives,
        blocked_by: Vec::new(),
        owner: None,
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

/// Whether the Project can hold tasks.
async fn check_project(project_id: i64) -> Result<(), Refusal> {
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
    Ok(())
}

/// Whether a new task of the Project may be in `todo`.
pub(crate) async fn check_ready(
    project_id: i64,
    brief: &str,
    objectives: &[TaskObjective],
) -> Result<(), Refusal> {
    check_project(project_id).await?;
    brief::assert_leaves_backlog(
        brief,
        Some(objectives),
        crate::check::command(project_id).await?.as_deref(),
    )
}

// The caller owns the transaction that admits the task, its queued start and the live event.
pub(crate) async fn insert_task(group: NewTask) -> Result<i64, Refusal> {
    let todo = group.status == TaskStatus::Todo;
    let id = record_task(group).await?;
    if todo {
        lifecycle::enter_todo(&find(id).await?).await?;
    }
    publish(CREATED, id).await?;
    Ok(id)
}

/// The rows of a new task alone: nothing starts it, and no event names it yet.
async fn record_task(group: NewTask) -> Result<i64, Refusal> {
    let NewTask {
        project_id,
        title,
        brief,
        status,
        mode,
        issue,
        runner,
        objectives,
        blocked_by,
        owner,
        approved_by,
    } = group;
    if status == TaskStatus::Todo {
        check_ready(project_id, &brief, &objectives).await?;
    } else {
        check_project(project_id).await?;
    }
    dependencies::validate(None, &blocked_by).await?;
    let now = Utc::now();
    let id = store::insert(
        &New {
            objectives: Some(&objectives),
            project_id,
            #[cfg(test)]
            parent: None,
            title: &title,
            brief: &brief,
            status: status.as_str(),
            issue,
            runner: runner.as_ref(),
            mode: Some(mode),
            owner: owner.as_ref(),
            ready_at: (status == TaskStatus::Todo).then_some(now),
        },
        now,
    )
    .await?;
    dependencies::set(id, &blocked_by, now).await?;
    let version = brief_review::record(id, now).await?;
    if let Some(reviewer) = approved_by {
        brief_review::approve(id, version, reviewer, now).await?;
    }
    Ok(id)
}

// ---- update ----

fn not_in_backlog() -> Refusal {
    Refusal::conflict(
        "tasks.not_in_backlog",
        "This change is allowed only while the task is in backlog.",
    )
}

/// What a `task:update` body asks for.
#[derive(Default)]
struct Changes {
    title: Option<String>,
    brief: Option<String>,
    status: Option<String>,
    mode: Option<TaskMode>,
    runner: Option<runner::Change>,
    objectives: Option<Vec<TaskObjective>>,
    /// The new `blocked_by` list, replacing the old one; empty clears it.
    blocked_by: Option<Vec<i64>>,
    /// The new owner; `Some(None)` unbinds the task.
    #[expect(
        clippy::option_option,
        reason = "absent and null ask for different things"
    )]
    owner: Option<Option<Owner>>,
}

impl Changes {
    /// Whether the update changes nothing but the owner.
    fn only_owner(&self) -> bool {
        self.owner.is_some()
            && self.blocked_by.is_none()
            && self.title.is_none()
            && self.brief.is_none()
            && self.status.is_none()
            && self.mode.is_none()
            && self.runner.is_none()
            && self.objectives.is_none()
    }

    /// Whether the update changes only `blocked_by`.
    fn only_blocked_by(&self) -> bool {
        self.blocked_by.is_some()
            && self.title.is_none()
            && self.brief.is_none()
            && self.status.is_none()
            && self.mode.is_none()
            && self.runner.is_none()
            && self.objectives.is_none()
    }
}

fn parse_changes(map: &Map<String, Value>) -> Result<Changes, Refusal> {
    if map.is_empty() {
        return Err(Refusal::new(
            422,
            "tasks.update_required",
            "provide at least one task update",
        ));
    }
    let mut e = Errors::default();
    let known: &[&str] = &[
        "title",
        "brief",
        "status",
        "mode",
        "objectives",
        "runner",
        "blocked_by",
        "owner",
    ];
    unknown(&mut e, map, known, "task:update");
    let title = map
        .contains_key("title")
        .then(|| e.required_text(map, "", "title", TITLE_MAX))
        .flatten();
    let brief = map
        .contains_key("brief")
        .then(|| e.required_text(map, "", "brief", BRIEF_MAX))
        .flatten();
    let status = match map.get("status") {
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
    let mode = match map.get("mode") {
        None => None,
        Some(Value::String(s)) => match s.parse::<TaskMode>() {
            Ok(mode) => Some(mode),
            Err(m) => {
                e.add("mode", m);
                None
            }
        },
        Some(_) => {
            e.add("mode", "must be manual or autopilot");
            None
        }
    };
    let objectives = crate::objective::parse(&mut e, map.get("objectives"));
    let blocked_by = dependencies::parse(&mut e, map.get("blocked_by"));
    let owner = crate::owner::parse(&mut e, map);
    e.finish()?;
    let runner = runner::field(map)?;
    Ok(Changes {
        title,
        brief,
        status,
        mode,
        runner,
        objectives,
        blocked_by,
        owner,
    })
}

pub(crate) async fn update(id: i64, body: &Value) -> Result<Value, Refusal> {
    let map = object(body)?;
    // A started task's text changes under its lock: a check or turn is sent for the text it was read with.
    let started = status_of(&find(id).await?)?.active();
    let lock = if started && (map.contains_key("brief") || map.contains_key("objectives")) {
        let host = laravel::resolve::<dyn Host>()
            .await
            .map_err(crate::database_error)?;
        Some(host.try_lock(crate::SLUG, &id.to_string())?)
    } else {
        None
    };
    transaction(async {
        let row = find(id).await?;
        if row.parent_id.is_some() {
            return Err(crate::validation("Historical subtasks are read-only."));
        }
        let task = row.id;
        let changes = parse_changes(map)?;
        // It started since the lock was looked for, so its first turn is under way.
        if lock.is_none()
            && row.mode.is_manual()
            && status_of(&row)?.active()
            && (changes.brief.is_some() || changes.objectives.is_some())
        {
            return Err(crate::workflow::gate::step_in_flight());
        }
        // Entering todo already checks blockers and schedules a start. For an existing todo,
        // check the final edit here, including changes to the brief or status made with blocked_by.
        let recheck = changes.blocked_by.is_some() && status_of(&row)? == TaskStatus::Todo;
        let updated = Box::pin(update_task(row, changes)).await?;
        if recheck {
            dependencies::changed(task).await?;
        } else {
            publish(UPDATED, task).await?;
        }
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
    Box::pin(update_task(task, changes)).await?;
    publish(UPDATED, id).await
}

pub(crate) async fn check_todo(task: &Row) -> Result<(), Refusal> {
    brief::assert_leaves_backlog(
        &task.brief,
        task.objectives.as_deref(),
        crate::check::command(task.project_id).await?.as_deref(),
    )
}

fn provisioning() -> Refusal {
    Refusal::conflict(
        "tasks.provisioning",
        "The task has reserved an Instance. Retry start or cancel the task.",
    )
}

/// Applies `c` to a task and answers its id. An edit of a started task needs the task lock.
async fn update_task(mut task: Row, mut c: Changes) -> Result<i64, Refusal> {
    let current = status_of(&task)?;
    let now = Utc::now();
    if let Some(owner) = &c.owner {
        if current.ended() {
            return Err(Refusal::conflict(
                "tasks.owner_locked",
                "A task's owner changes only until the task ends.",
            ));
        }
        if task.owner != *owner && task.owner_unreachable() {
            store::clear(task.id, now).await?;
        }
        // A pending owner RPC has not admitted a copy yet. Its fenced reply checks
        // the winning owner's slot and parks the start if that owner is busy.
        let claiming = current == TaskStatus::Todo
            && task.mode.is_manual()
            && task.owner.is_none()
            && owner.is_some()
            && store::sql("SELECT EXISTS (SELECT 1 FROM task_owner_spawns WHERE task_id = ?1)")?
                .bind(task.id)
                .scalar::<bool>()
                .await
                .map_err(crate::database_error)?
                .unwrap_or(false);
        task.owner.clone_from(owner);
        if !claiming {
            crate::owner::check_slot(&task).await?;
        }
        store::save(&task, now).await?;
        crate::owner::changed(&task, now).await?;
        if c.only_owner() {
            // A change of the owner alone needs no draft and reaches a task at any step.
            return Ok(task.id);
        }
        c.owner = None;
    }
    let before = task.clone();
    let edits = current.active() && (c.brief.is_some() || c.objectives.is_some());
    if edits {
        if !task.mode.is_manual() {
            return Err(not_in_backlog());
        }
        if c.objectives.is_some() {
            crate::workflow::gate::check_objective_edit(&task).await?;
        } else {
            crate::workflow::gate::check_brief_edit(&task).await?;
        }
    }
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
        dependencies::set(task.id, ids, now).await?;
        if c.only_blocked_by() {
            if current == TaskStatus::Todo {
                check_todo(&task).await?;
            }
            return Ok(task.id);
        }
    }
    if current != TaskStatus::Backlog
        && (c.mode.is_some_and(|m| m != task.mode)
            || (current != TaskStatus::Todo
                && (c.title.is_some() || (c.brief.is_some() && !edits))))
    {
        return Err(not_in_backlog());
    }
    if let Some(mode) = c.mode {
        task.mode = mode;
    }
    if let Some(objectives) = c.objectives {
        if !edits && !matches!(current, TaskStatus::Backlog | TaskStatus::Todo) {
            return Err(not_in_backlog());
        }
        task.objectives = Some(objectives);
    }
    if let Some(change) = c.runner {
        if !matches!(current, TaskStatus::Backlog | TaskStatus::Todo) {
            return Err(Refusal::conflict(
                "tasks.runner_locked",
                "The task's runner changes only in backlog or todo.",
            ));
        }
        let mut runner = change.runner();
        if let Some(runner) = &mut runner {
            runner::check_override(task.project_id, runner).await?;
        }
        task.runner = runner;
    }
    task.title = c.title.unwrap_or(task.title);
    task.brief = c.brief.unwrap_or(task.brief);
    if let Some(next) = c.status {
        let next: TaskStatus = next.parse().map_err(|m: String| crate::validation(m))?;
        if next != current {
            // task:update moves a task only between backlog and todo; the Hub moves it from there.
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
                task.todo_since = Some(now);
            } else {
                store::dequeue(task.id).await?;
            }
            next.as_str().clone_into(&mut task.status);
        }
    }
    if edits || status_of(&task)? == TaskStatus::Todo {
        check_todo(&task).await?;
    }
    store::save(&task, now).await?;
    if edits {
        crate::workflow::gate::edited(&before, &task).await?;
    }
    // A material change makes a new brief version, which no earlier verdict covers, before the task can queue.
    brief_review::record(task.id, now).await?;
    if current == TaskStatus::Backlog && status_of(&task)? == TaskStatus::Todo {
        store::track_blocked_wait(task.id).await?;
        lifecycle::enter_todo(&task).await?;
    }
    Ok(task.id)
}

pub(crate) async fn destroy(id: i64) -> Result<Value, Refusal> {
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(crate::database_error)?;
    transaction(async {
        let task = find(id).await?;
        if task.parent_id.is_some() || status_of(&task)? != TaskStatus::Todo {
            return Err(Refusal::conflict(
                "tasks.not_ready",
                "Delete an unreserved todo task.",
            ));
        }
        if store::task_instance(id).await?.is_some() {
            return Err(provisioning());
        }
        let gone = view(&task).await?;
        dependencies::task_deleting(id).await?;
        crate::deliveries::deleting(&task).await?;
        store::delete(id).await?;
        crate::deliveries::deleted(&task).await?;
        host.task_ended(id, TaskEnd::Deleted).await?;
        publish(DELETED, id).await?;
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

#[cfg(test)]
mod card_tests;
#[cfg(test)]
mod list_tests;
