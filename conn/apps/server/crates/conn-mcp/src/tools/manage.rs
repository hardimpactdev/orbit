//! Thread management tools on existing engine commands (`toolkits/thread/handlers.ts`):
//! organize, queue, configure.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use conn_contract::from_json;
use conn_engine::{OrbitCompletion, OrbitSettleTarget, OrbitTaskSync};
use serde_json::{Value, json};

use super::{
    Args, Cx, SelectionRefused, ToolError, ToolResult, fail, has_active_run, str_arg, threads,
    u64_arg,
};
use crate::{FilingError, McpService, TaskOwner, TaskOwnerError, view};

/// `readThread`: the target (`threadId`, else the caller's own thread) and its projection.
async fn read_thread(cx: &Cx<'_>, args: &Args) -> Result<(String, Value), ToolError> {
    let id = str_arg(args, "threadId")
        .or_else(|| cx.caller_thread_id())
        .ok_or_else(|| {
            fail(
                "target_required",
                "Pass threadId: this MCP client is not running inside a Conn thread.",
            )
        })?
        .to_owned();
    let projection = cx.projection(&id).await.map_err(|error| match error {
        ToolError::Failure {
            code: "thread_not_found",
            ..
        } => fail("thread_not_found", "The thread was not found."),
        other => other,
    })?;
    Ok((id, projection))
}

/// `newCommandId`.
fn new_command_id() -> String {
    format!("mcp:{}", conn_support::uuid_v4())
}

/// A field the chosen action needs (TS `required`). `null` counts as given.
fn required<'a>(args: &'a Args, name: &str) -> Result<&'a Value, ToolError> {
    args.get(name)
        .ok_or_else(|| fail("invalid_request", format!("This action needs `{name}`.")))
}

/// `conn_thread_organize`: `writesThreads([threadId])`, then one engine command. A thread's own
/// agent that settles its thread mid-turn gets `settlesWhenTurnEnds` and the thread settles
/// after the run completes (`ThreadManagementService.settleThread`). `file_project` and
/// `unfile_project` write the Hub's filing instead ([`file_thread`]) and answer `filing`;
/// `bind_orbit_task` writes a task's owner there ([`bind_task`]).
pub(super) async fn organize(cx: &Cx<'_>, args: &Args) -> ToolResult {
    cx.writes_threads(&[str_arg(args, "threadId")]).await?;
    let (id, projection) = read_thread(cx, args).await?;
    let action = str_arg(args, "action").unwrap_or_default();
    let command_id = new_command_id();
    let command = match action {
        "file_project" | "unfile_project" => {
            // Filing is the Hub's: it never becomes an engine command or local metadata.
            let thread_id = projection["thread"]["id"].as_str().unwrap_or(id.as_str());
            return file_thread(cx, thread_id, action == "file_project", args).await;
        }
        "bind_orbit_task" => {
            let thread_id = projection["thread"]["id"].as_str().unwrap_or(id.as_str());
            return bind_task(cx, thread_id, args).await;
        }
        "settle" => {
            let by_own_agent = cx.caller_thread_id() == Some(id.as_str());
            if by_own_agent
                && has_active_run(&projection)
                && let Some(run) = view::active_run(&projection)
            {
                let run_id = run["id"].as_str().unwrap_or_default().to_owned();
                settle_after_run(cx.service, id, run_id, None);
                return Ok(json!({"settlesWhenTurnEnds": true}));
            }
            json!({"type": "thread.settle", "commandId": command_id, "threadId": id})
        }
        "snooze" => {
            let Some(until) = args.get("snoozedUntil") else {
                return Err(fail("invalid_request", "snooze requires snoozedUntil."));
            };
            json!({"type": "thread.snooze", "commandId": command_id, "threadId": id,
                   "snoozedUntil": until})
        }
        "unsnooze" | "unsettle" => json!({
            "type": format!("thread.{action}"), "commandId": command_id, "threadId": id,
            "reason": "user",
        }),
        "mark_unread" => {
            json!({"type": "thread.mark-unread", "commandId": command_id, "threadId": id})
        }
        // pin, unpin, archive, unarchive: the catalog allows no other action.
        _ => json!({"type": format!("thread.{action}"), "commandId": command_id, "threadId": id}),
    };
    let sequence = cx.dispatch(command).await?;
    Ok(json!({ "sequence": sequence }))
}

/// The largest id an Orbit project may have (`Number.MAX_SAFE_INTEGER`).
const MAX_ORBIT_PROJECT_ID: i64 = 9_007_199_254_740_991;
/// The longest slug, in UTF-16 units.
const MAX_ORBIT_SLUG_UNITS: usize = 255;

/// The project id of a `file_project` call's `orbitProject` (`{ id, slug }`), checked as the
/// engine once checked it. Only the id goes to the Hub; the answer carries the current slug.
fn orbit_project_id(value: &Value) -> Result<i64, ToolError> {
    let invalid = || fail("invalid_request", "Invalid Orbit project id or slug.");
    let id = value["id"].as_i64().ok_or_else(invalid)?;
    let slug = value["slug"].as_str().map(str::trim).ok_or_else(invalid)?;
    if !(1..=MAX_ORBIT_PROJECT_ID).contains(&id)
        || slug.is_empty()
        || slug.encode_utf16().count() > MAX_ORBIT_SLUG_UNITS
    {
        return Err(invalid());
    }
    Ok(id)
}

/// A Hub filing failure in words an agent can act on, with a code a linked environment passes
/// on (`peers::FAILURE_CODES`). Nothing here changed local metadata.
fn filing_failure(error: FilingError, environment_id: &str) -> ToolError {
    match error {
        FilingError::Unavailable => fail(
            "orchestration_error",
            "The Orbit Hub did not answer, so the thread's filing is unchanged. Try again later.",
        ),
        FilingError::Invalid => fail(
            "orchestration_error",
            "The Orbit Hub answered with a filing this version cannot read. Read the thread with conn_thread_read to see its filing.",
        ),
        FilingError::Denied => fail(
            "capability_denied",
            format!(
                "Orbit refused the filing: this machine's Node needs access to environment {environment_id} and to the Orbit project."
            ),
        ),
        FilingError::UnknownEnvironment => fail(
            "orchestration_error",
            format!(
                "Orbit does not know environment {environment_id}, so it holds no filings for it. Check that this server is registered with Orbit."
            ),
        ),
        FilingError::Rejected => fail(
            "invalid_request",
            "Orbit refused the filing: the Orbit project does not exist. Pass an id from Orbit.",
        ),
    }
}

/// `file_project` / `unfile_project`: one `PUT` or `DELETE` of this environment's filing on the
/// Hub. A call for a linked environment was forwarded and runs there, so `environment_id` is
/// always the destination's own. The answer names the project as the Hub holds it.
async fn file_thread(cx: &Cx<'_>, thread_id: &str, filing: bool, args: &Args) -> ToolResult {
    let project_id = if filing {
        Some(orbit_project_id(required(args, "orbitProject")?)?)
    } else {
        None
    };
    let config = cx.config();
    let environment_id = config.environment_id.clone();
    let Some(hub) = config.thread_filings.as_ref() else {
        return Err(fail(
            "orchestration_error",
            "Thread filings live in Orbit, and this server does not reach Orbit.",
        ));
    };
    let project = match project_id {
        Some(project_id) => {
            let filed = hub
                .put(environment_id.clone(), thread_id.to_owned(), project_id)
                .await
                .map_err(|error| filing_failure(error, &environment_id))?;
            if filed.thread_id != thread_id || filed.project.id != project_id {
                return Err(filing_failure(FilingError::Invalid, &environment_id));
            }
            filed.project.to_json()
        }
        None => {
            hub.delete(environment_id.clone(), thread_id.to_owned())
                .await
                .map_err(|error| filing_failure(error, &environment_id))?;
            Value::Null
        }
    };
    Ok(json!({"filing": {"threadId": thread_id, "orbitProject": project}}))
}

/// A Hub task refusal in words an agent can act on.
fn task_owner_failure(error: TaskOwnerError) -> ToolError {
    let (code, text) = match error {
        TaskOwnerError::Unavailable => (
            "orchestration_error",
            "The Orbit Hub did not answer, so the task's owner may be unchanged. Try again later.",
        ),
        TaskOwnerError::Invalid => (
            "orchestration_error",
            "The Orbit Hub answered with a task this version cannot read.",
        ),
        TaskOwnerError::Denied => (
            "capability_denied",
            "Orbit refused: this machine's Node needs access to the task's Orbit project.",
        ),
        TaskOwnerError::UnknownTask => (
            "invalid_request",
            "Orbit knows no such task. Pass the task's id from Orbit, not the number in its key.",
        ),
        TaskOwnerError::Ended => (
            "invalid_request",
            "The task has ended, so Orbit keeps its owner.",
        ),
        TaskOwnerError::OwnerBusy => (
            "invalid_request",
            "This thread already owns a running Orbit task, so it cannot take another running one. Finish or park that task first.",
        ),
        TaskOwnerError::Rejected => ("invalid_request", "Orbit refused the owner change."),
    };
    fail(code, text)
}

/// `bind_orbit_task`: makes this thread the owner of an Orbit task. The owner is always the
/// target thread in this environment, as for a filing. The thread's `orbitTasks` shows the task
/// at once, unless a delivery of the Hub already said more about it: then the next one does.
async fn bind_task(cx: &Cx<'_>, thread_id: &str, args: &Args) -> ToolResult {
    let task_id = required(args, "orbitTask")?["taskId"]
        .as_i64()
        .filter(|id| (1..=MAX_ORBIT_PROJECT_ID).contains(id))
        .ok_or_else(|| fail("invalid_request", "Invalid Orbit task id."))?;
    let config = cx.config();
    let Some(hub) = config.thread_filings.as_ref() else {
        return Err(fail(
            "orchestration_error",
            "Task owners live in Orbit, and this server does not reach Orbit.",
        ));
    };
    let owner = TaskOwner {
        environment_id: config.environment_id.clone(),
        thread_id: thread_id.to_owned(),
    };
    let bound = hub
        .set_task_owner(task_id, owner.clone())
        .await
        .map_err(task_owner_failure)?;
    if bound.owner.as_ref() != Some(&owner) || bound.task.task_id != task_id {
        return Err(task_owner_failure(TaskOwnerError::Invalid));
    }
    let task = json!(bound.task);
    let sync = OrbitTaskSync::bound(bound.task);
    if let Err(error) = config.engine.sync_orbit_task(thread_id, sync).await {
        // The Hub holds the change; its next delivery brings the thread up to date.
        eprintln!("mcp: orbit task {task_id} on {thread_id}: {error}");
    }
    Ok(json!({"taskOwner": {"threadId": thread_id, "orbitTask": task}}))
}

/// `SETTLE_AFTER_RUN_WAIT_MS`.
const SETTLE_AFTER_RUN_WAIT: Duration = Duration::from_secs(24 * 60 * 60);

/// Run statuses after which a run never changes (`isTerminalRunStatus`).
const TERMINAL_RUN_STATUSES: [&str; 4] = ["completed", "failed", "cancelled", "interrupted"];

fn is_terminal(run: &Value) -> bool {
    TERMINAL_RUN_STATUSES.contains(&run["status"].as_str().unwrap_or_default())
}

/// `settleAfterRun`, in the background: for the thread's own agent, or for `completion`, whose
/// settle the engine checks again. At most one of each waits per thread: a second request while
/// it waits adds nothing, and a completion never stands in for the agent's explicit settle. Each
/// waiting task holds one engine subscription, so their number is bounded by the threads with an
/// active run and the completions they wait for.
pub(crate) fn settle_after_run(
    service: &Arc<McpService>,
    thread_id: String,
    run_id: String,
    completion: Option<OrbitCompletion>,
) {
    let key = (thread_id, completion);
    if !crate::lock(&service.settling).insert(key.clone()) {
        return;
    }
    let service = Arc::clone(service);
    tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + SETTLE_AFTER_RUN_WAIT;
        let (thread_id, completion) = &key;
        if let Err(message) =
            settle_when_run_ends(&service, thread_id, &run_id, completion.as_ref(), deadline).await
        {
            eprintln!("mcp: settle after run {run_id}: {message}");
        }
        crate::lock(&service.settling).remove(&key);
    });
}

/// Waits until `run_id` ends. A completed run then settles the thread once only automatic
/// messages (notifications, delegated completions) followed it; anything a person sent, or a
/// following run that failed, leaves the thread active.
async fn settle_when_run_ends(
    service: &McpService,
    thread_id: &str,
    run_id: &str,
    completion: Option<&OrbitCompletion>,
    deadline: tokio::time::Instant,
) -> Result<(), String> {
    let engine = service.config.engine.as_ref();
    let input = from_json(json!({"threadId": thread_id})).map_err(|e| e.to_string())?;
    let mut stream = engine
        .subscribe_thread(input)
        .await
        .map_err(|e| format!("{e:?}"))?;
    let origin_run_id = match completion {
        Some(completion) => engine.orbit_wake_origin_run(completion).await?,
        None => None,
    };
    let mut run_id = run_id.to_owned();
    let mut waiting_for_end = true;
    let mut sequence = 0;
    loop {
        if let Some(completion) = completion {
            match engine.orbit_settle_target(completion).await? {
                Some(OrbitSettleTarget::AfterRun(target)) if target != run_id => {
                    run_id = target;
                    waiting_for_end = true;
                }
                Some(OrbitSettleTarget::AfterRun(_)) => {}
                _ => return Ok(()),
            }
        }
        let projection = engine
            .get_thread_projection(thread_id.into())
            .await
            .map_err(|e| format!("{e:?}"))?;
        let Some(run) = view::run_by_id(&projection, &run_id) else {
            return Ok(());
        };
        if waiting_for_end && is_terminal(run) {
            if let Some(completion) = completion {
                // A steered wake's outbox effect can still be in flight when its target run ends;
                // wait for it so a declined steer's follow-up run is tracked before deciding.
                match tokio::time::timeout_at(
                    deadline,
                    engine.await_orbit_settle_target(completion),
                )
                .await
                {
                    Ok(Ok(Some(OrbitSettleTarget::AfterRun(target)))) if target != run_id => {
                        run_id = target;
                        continue;
                    }
                    Ok(Ok(Some(OrbitSettleTarget::AfterRun(_)))) => {}
                    Ok(Ok(_)) | Err(_) => return Ok(()),
                    Ok(Err(error)) => return Err(error),
                }
                waiting_for_end = false;
                // Re-read after waiting on an in-flight steer so any run that arrived meanwhile
                // is seen before deciding whether to settle.
                continue;
            }
            waiting_for_end = false;
        }
        if !waiting_for_end {
            let decision = if run["status"] == "completed" {
                following_work(run, completion, origin_run_id.as_deref(), &projection)
            } else {
                Settlement::Keep
            };
            match decision {
                Settlement::Keep => {
                    if let Some(completion) = completion
                        && !engine.keep_orbit_completion(completion, &run_id).await?
                    {
                        waiting_for_end = true;
                        continue;
                    }
                    return Ok(());
                }
                Settlement::Ready => {
                    if try_settle(service, thread_id, run, completion, &projection, sequence)
                        .await?
                    {
                        return Ok(());
                    }
                }
                Settlement::Wait => {}
            }
        }
        // The next run change, or the end of the wait.
        loop {
            let item = match tokio::time::timeout_at(deadline, stream.recv()).await {
                Err(_) | Ok(None) | Ok(Some(Err(_))) => return Ok(()),
                Ok(Some(Ok(item))) => conn_contract::to_json(&item),
            };
            sequence = item["sequence"].as_u64().unwrap_or(sequence);
            if item["event"]["type"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("run."))
            {
                break;
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Settlement {
    Ready,
    Wait,
    Keep,
}

fn active_server_wake(message: &Value) -> bool {
    message["creationSource"] == "server" && message["activeWake"] == true
}

fn automatic_message(message: &Value) -> bool {
    !message["notification"].is_null()
        || !message["delegatedCompletion"].is_null()
        || active_server_wake(message)
}

/// A withdrawn queue entry is harmless. Promotion also cancels the queued run,
/// but moves its message onto the target turn, where user instructions still count.
fn following_work(
    run: &Value,
    completion: Option<&OrbitCompletion>,
    origin_run_id: Option<&str>,
    projection: &Value,
) -> Settlement {
    let target_ordinal = run["ordinal"].as_u64().unwrap_or(0);
    // When a wake was rebound to a later follow-up or promoted run, runs queued after the
    // wake's original run (e.g. a user follow-up between run 1 and an unread-steer run 3) still
    // count as subsequent work and must prevent automatic settlement.
    let since_ordinal = match origin_run_id {
        Some(origin_id) => view::run_by_id(projection, origin_id)
            .and_then(|r| r["ordinal"].as_u64())
            .unwrap_or(0)
            .min(target_ordinal),
        None => target_ordinal,
    };
    let wake_id = completion.map(OrbitCompletion::wake_id);
    let target_id = run["id"].as_str();
    let mut cancelled = HashSet::new();
    let mut following = Vec::new();
    for r in projection["runs"].as_array().into_iter().flatten() {
        // A promotion can move an earlier queued message into a later run after reordering.
        if r["status"] == "cancelled"
            && (r["startedAt"].is_null()
                || wake_id
                    .as_deref()
                    .is_some_and(|id| r["userMessageId"] == id))
        {
            if let Some(id) = r["userMessageId"].as_str() {
                cancelled.insert(id);
            }
        } else if r["ordinal"].as_u64().unwrap_or(0) > since_ordinal
            && r["id"].as_str() != target_id
        {
            following.push(r);
        }
    }
    let users = projection["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["role"] == "user");
    if !cancelled.is_empty()
        && users.clone().any(|m| {
            let run_id = m["runId"].as_str();
            // A cross-provider promotion reuses the message as the new run's opening prompt.
            (run_id == target_id || (origin_run_id.is_some() && run_id == origin_run_id))
                && m["id"] != run["userMessageId"]
                && m["id"].as_str().is_some_and(|id| cancelled.contains(id))
                && !automatic_message(m)
        })
    {
        return Settlement::Keep;
    }
    if !following.is_empty() {
        let by_id: HashMap<_, _> = following
            .iter()
            .filter_map(|r| r["id"].as_str().map(|id| (id, *r)))
            .collect();
        let mut automatic = HashSet::new();
        let mut needs_delivery = HashSet::new();
        for message in users {
            let Some(run) = message["runId"].as_str().and_then(|id| by_id.get(id)) else {
                continue;
            };
            let Some(id) = message["id"].as_str() else {
                return Settlement::Keep;
            };
            // Recovery may append a continuation after an already queued merge.
            // Only its initial server message is automatic. A user steer still counts.
            let continuation = run["restartContinuationOfRunId"].is_string()
                && run["userMessageId"] == id
                && message["creationSource"] == "server"
                && message["createdBy"] == "agent";
            if !continuation && !automatic_message(message) {
                return Settlement::Keep;
            }
            automatic.insert(id);
            if active_server_wake(message) || continuation {
                needs_delivery.insert(id);
            }
        }
        let by_person = following.iter().any(|r| {
            !r["userMessageId"]
                .as_str()
                .is_some_and(|id| automatic.contains(id))
        });
        if by_person
            || following
                .iter()
                .any(|r| is_terminal(r) && r["status"] != "completed")
        {
            return Settlement::Keep;
        }
        // A server wake can carry the last task result. Let it run before settling.
        if following.iter().any(|r| {
            (r["status"] != "queued" && !is_terminal(r))
                || (r["status"] == "queued"
                    && r["userMessageId"]
                        .as_str()
                        .is_some_and(|id| needs_delivery.contains(id)))
        }) {
            return Settlement::Wait;
        }
    }
    Settlement::Ready
}

/// Guard the write with the highest ordinal, including cancelled queue entries, just
/// as the engine does. A new run between the read and the write calls for another look.
async fn try_settle(
    service: &McpService,
    thread_id: &str,
    run: &Value,
    completion: Option<&OrbitCompletion>,
    projection: &Value,
    sequence: u64,
) -> Result<bool, String> {
    let Some(latest) = view::latest_run(projection) else {
        return Ok(true);
    };
    if let Some(completion) = completion {
        let latest = latest["id"].as_str();
        let settled = service
            .config
            .engine
            .settle_orbit_completion(completion, latest);
        return Ok(settled.await.is_ok());
    }
    let command = json!({
        "type": "thread.settle",
        "commandId": format!("server:settle-after-run:{}:{sequence}", run["id"].as_str().unwrap_or_default()),
        "threadId": thread_id,
        "expectedLatestRunId": latest["id"],
    });
    let command = from_json(command).map_err(|e| e.to_string())?;
    // A notification can start between the read and the guarded dispatch: then wait.
    Ok(service.config.engine.dispatch(command).await.is_ok())
}

/// `QUEUE_LIST_TEXT_LIMIT` and the `read` limit, in code points (`Array.from`).
const QUEUE_LIST_TEXT_CHARS: usize = 1_000;
const QUEUE_READ_TEXT_CHARS: usize = 16_000;
const QUEUE_DEFAULT_LIMIT: usize = 20;

/// `queuedRunsInDeliveryOrder`: the order the engine starts them in.
fn queued_in_delivery_order(projection: &Value) -> Vec<&Value> {
    let completions: HashSet<&str> = projection["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| !m["delegatedCompletion"].is_null())
        .filter_map(|m| m["id"].as_str())
        .collect();
    let queued = projection["runs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["status"] == "queued")
        .collect();
    conn_engine::queued_in_delivery_order(queued, |run| {
        run["userMessageId"]
            .as_str()
            .is_some_and(|id| completions.contains(id))
    })
}

/// `queueEntry`: a queued run and the start of its message.
fn queue_entry(projection: &Value, run_id: &str, limit: usize) -> Option<Value> {
    let run = projection["runs"]
        .as_array()?
        .iter()
        .find(|r| r["id"] == run_id && r["status"] == "queued")?;
    let message = projection["messages"]
        .as_array()?
        .iter()
        .find(|m| m["id"] == run["userMessageId"])?;
    let text = message["text"].as_str().unwrap_or_default();
    let mut chars = text.chars();
    let kept: String = chars.by_ref().take(limit).collect();
    Some(json!({
        "queuedRunId": run["id"],
        "text": kept,
        "truncated": chars.next().is_some(),
    }))
}

/// `conn_queue`: `list` and `read` read; the other actions are `writesThreads([threadId])` and
/// one queued-run command each.
pub(super) async fn queue(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let action = str_arg(args, "action").unwrap_or_default();
    if action == "list" || action == "read" {
        let (_, projection) = read_thread(cx, args).await?;
        if action == "list" {
            let runs = queued_in_delivery_order(&projection);
            let cursor = u64_arg(args, "cursor").unwrap_or(0) as usize;
            // `clampedPositiveInt(100)`: a larger limit is clamped, not refused.
            let limit = u64_arg(args, "limit").map_or(QUEUE_DEFAULT_LIMIT, |l| l.min(100) as usize);
            let end = cursor.saturating_add(limit);
            let items: Vec<Value> = runs
                .iter()
                .skip(cursor)
                .take(limit)
                .filter_map(|run| {
                    queue_entry(
                        &projection,
                        run["id"].as_str().unwrap_or_default(),
                        QUEUE_LIST_TEXT_CHARS,
                    )
                })
                .collect();
            return Ok(json!({
                "items": items,
                "nextCursor": if end < runs.len() { json!(end) } else { Value::Null },
            }));
        }
        let run_id = required(args, "queuedRunId")?.as_str().unwrap_or_default();
        return queue_entry(&projection, run_id, QUEUE_READ_TEXT_CHARS)
            .ok_or_else(|| fail("invalid_request", "The queued message was not found."));
    }
    cx.writes_threads(&[str_arg(args, "threadId")]).await?;
    let run_id = required(args, "queuedRunId")?.clone();
    let mut command = match action {
        "edit" => json!({"type": "queued-run.edit", "runId": run_id,
                         "text": required(args, "text")?}),
        "reorder" => json!({"type": "queued-run.reorder", "runId": run_id,
                            "beforeRunId": required(args, "beforeRunId")?}),
        "promote_to_steer" => json!({"type": "queued-message.promote-to-steer",
                                     "queuedRunId": run_id,
                                     "targetRunId": required(args, "targetRunId")?}),
        _ => json!({"type": "queued-run.cancel", "runId": run_id}),
    };
    let (id, _) = read_thread(cx, args).await?;
    command["commandId"] = json!(new_command_id());
    command["threadId"] = json!(id);
    let sequence = cx.dispatch(command).await?;
    Ok(json!({ "sequence": sequence }))
}

/// `conn_thread_configure`: without `modelSelection` it reads the thread's selection and
/// modes; with it, `writesThreads([threadId])` and `thread.model-selection.set` (same
/// provider instance) or `provider.switch` (`modelSelectionCommandType`).
pub(super) async fn configure(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let Some(selection) = args.get("modelSelection") else {
        let (_, projection) = read_thread(cx, args).await?;
        let thread = &projection["thread"];
        return Ok(json!({
            "threadId": thread["id"],
            "modelSelection": thread["modelSelection"],
            "runtimeMode": thread["runtimeMode"],
            "interactionMode": thread["interactionMode"],
        }));
    };
    cx.writes_threads(&[str_arg(args, "threadId")]).await?;
    let mut selection = threads::normalize_selection(selection.clone());
    // A task's selection (`exact`, or a neutral `effort`) is checked against the listing, and its
    // `effort` becomes the model's effort option, or the call is refused before it changes the
    // thread.
    let exact = threads::take_exact(&mut selection)?;
    if exact || selection.get("effort").is_some() {
        threads::resolve_task_selection(cx, &mut selection)?;
    }
    let (id, projection) = read_thread(cx, args).await?;
    let kind = if projection["thread"]["providerInstanceId"] == selection["instanceId"] {
        "thread.model-selection.set"
    } else {
        "provider.switch"
    };
    // The engine's provider admission hook checks the new selection against the listing.
    let sequence = cx
        .dispatch_selection(json!({
            "type": kind, "threadId": id, "commandId": new_command_id(),
            "modelSelection": selection,
        }))
        .await?
        .map_err(|refused| configure_refusal(&refused, before_first_prompt(&projection)))?;
    Ok(json!({ "sequence": sequence }))
}

/// Whether a thread has done no work yet: it is not a delegated child, and has no messages,
/// no runs and no provider session. Without a session the engine applies a selection change
/// at the next turn without asking the provider (`Engine::plan_selection`), so this is the
/// only check an idle thread's new effort meets before its first prompt.
fn before_first_prompt(projection: &Value) -> bool {
    let empty = |key: &str| projection[key].as_array().is_none_or(Vec::is_empty);
    !projection["thread"]["delegatedFrom"].is_object()
        && empty("messages")
        && empty("runs")
        && empty("providerSessions")
}

/// The engine's refusal of a new selection. An idle thread's refused effort is an
/// `invalid_request` that says the saved selection stays: without a session the engine applies
/// the change at the next turn without asking the provider, so this is the only check it meets
/// before its first prompt. The selection's instance is checked, so a switch to another
/// instance is too. Any other refusal keeps the dispatch's own `orchestration_error`. None
/// carries `task_refusal`.
fn configure_refusal(refused: &SelectionRefused, idle: bool) -> ToolError {
    let text = &refused.message;
    if !idle || refused.kind != conn_engine::SelectionRefusalKind::Effort {
        return fail("orchestration_error", text.clone());
    }
    refused.failure(
        format!(
            "{text} orchestrator_capabilities lists each model's current options. The thread keeps its saved selection, unchanged; call conn_thread_configure again with a listed effort."
        ),
        false,
    )
}

/// `conn_thread_transfer` (`toolkits/thread/handlers.ts`): `status` reads the thread's context
/// transfers; `fork` and `merge_back` are `writesThreads([threadId, targetThreadId])` and one
/// engine command each.
pub(super) async fn transfer(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let action = str_arg(args, "action").unwrap_or_default();
    if action == "status" {
        let (_, projection) = read_thread(cx, args).await?;
        let transfers: Vec<Value> = projection["contextTransfers"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| {
                json!({"id": t["id"], "sourceThreadId": t["sourceThreadId"],
                    "targetThreadId": t["targetThreadId"], "status": t["status"]})
            })
            .collect();
        return Ok(json!({ "transfers": transfers }));
    }
    let limits = cx
        .writes_threads(&[str_arg(args, "threadId"), str_arg(args, "targetThreadId")])
        .await?;
    let source_point = args
        .get("sourcePoint")
        .cloned()
        .unwrap_or_else(|| json!({"type": "latest_stable"}));
    let (id, source) = read_thread(cx, args).await?;
    // Upstream checks the modes of the snapshot it copies; this is the latest read before dispatch.
    cx.within_limits(&limits, &source["thread"])?;
    let command_id = new_command_id();
    if action == "merge_back" {
        let target = required(args, "targetThreadId")?.clone();
        let mut target_args = Args::new();
        target_args.insert("threadId".into(), target.clone());
        read_thread(cx, &target_args).await?;
        let sequence = cx
            .dispatch(json!({
                "type": "thread.merge_back", "commandId": command_id, "sourceThreadId": id,
                "targetThreadId": target, "sourcePoint": source_point,
                "createdBy": "agent", "creationSource": "mcp",
            }))
            .await?;
        return Ok(json!({ "sequence": sequence, "targetThreadId": target }));
    }
    let target = format!("{command_id}:fork");
    let mut command = json!({
        "type": "thread.fork", "commandId": command_id, "sourceThreadId": id,
        "targetThreadId": target, "sourcePoint": source_point,
        "createdBy": "agent", "creationSource": "mcp",
    });
    if let Some(title) = args.get("title") {
        command["title"] = title.clone();
    }
    let sequence = cx.dispatch(command).await?;
    Ok(json!({ "sequence": sequence, "targetThreadId": target }))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::{Value, json};

    use crate::{
        Caller, ClientCaller, FilingError, McpConfig, McpService, PeerCall, PeerFailure, Peers,
        filings::fake::FakeFilings,
        tests::{Client, agent_of, client, fixture, launch_as_swamp, thread_field},
    };

    #[test]
    fn promotion_from_an_earlier_queue_position_blocks_both_settlements() {
        use super::{Settlement, following_work};
        let run = json!({"id":"merge","ordinal":3,"status":"completed","userMessageId":"wake"});
        let mut p = json!({
            "runs":[{"id":"earlier","ordinal":2,"userMessageId":"m","status":"cancelled","startedAt":null}],
            "messages":[{"id":"m","runId":"earlier","role":"user","creationSource":"web"}],
        });
        let completion = conn_engine::OrbitCompletion {
            thread_id: "t".into(),
            task_id: 1,
            event_key: "merge".into(),
        };
        assert_eq!(following_work(&run, None, None, &p), Settlement::Ready);
        // Reordering let run 3 start first. Promotion moved run 2's message into it.
        p["messages"][0]["runId"] = json!("merge");
        assert_eq!(following_work(&run, None, None, &p), Settlement::Keep);
        assert_eq!(
            following_work(&run, Some(&completion), Some("merge"), &p),
            Settlement::Keep
        );
    }

    #[test]
    fn only_the_restart_continuation_itself_is_automatic() {
        use super::{Settlement, following_work};
        let run = json!({"id":"merge","ordinal":2,"status":"completed"});
        let mut p = json!({
            "runs":[{"id":"restart","ordinal":3,"userMessageId":"initial","status":"completed","restartContinuationOfRunId":"earlier"}],
            "messages":[{"id":"initial","runId":"restart","role":"user","createdBy":"agent","creationSource":"server"}],
        });
        assert_eq!(following_work(&run, None, None, &p), Settlement::Ready);
        p["messages"].as_array_mut().unwrap().push(json!({
            "id":"steer","runId":"restart","role":"user","createdBy":"user","creationSource":"web"
        }));
        assert_eq!(following_work(&run, None, None, &p), Settlement::Keep);
    }

    #[test]
    fn only_a_cancelled_run_that_never_started_is_ignored_and_server_wakes_are_automatic() {
        use super::{Settlement, following_work};
        let run = json!({"id":"active","ordinal":6,"status":"completed"});
        let mut p = json!({
            "runs":[{"id":"later","ordinal":7,"userMessageId":"m","status":"cancelled","startedAt":null}],
            "messages":[{"id":"m","runId":"later","role":"user","creationSource":"web"}],
        });
        let decide = |p: &Value| following_work(&run, None, None, p);
        assert_eq!(decide(&p), Settlement::Ready);
        p["runs"][0]["startedAt"] = json!("2026-01-01T00:00:00Z");
        assert_eq!(decide(&p), Settlement::Keep);
        p["messages"][0]["creationSource"] = json!("server");
        p["messages"][0]["activeWake"] = json!(true);
        assert_eq!(decide(&p), Settlement::Keep);
        for (status, decision) in [
            ("failed", Settlement::Keep),
            ("interrupted", Settlement::Keep),
            ("running", Settlement::Wait),
            ("completed", Settlement::Ready),
            ("queued", Settlement::Wait),
        ] {
            p["runs"][0]["status"] = json!(status);
            assert_eq!(decide(&p), decision, "{status}");
        }
        p["messages"][0]["activeWake"] = json!(false);
        assert_eq!(decide(&p), Settlement::Keep);
    }

    /// The organize result schema takes a Hub filing (third branch) besides `sequence` and
    /// `settlesWhenTurnEnds`, and refuses a malformed filing.
    #[test]
    fn result_schemas_take_a_hub_filing_for_organize() {
        for good in [
            json!({"sequence": 3}),
            json!({"settlesWhenTurnEnds": true}),
            json!({"filing": {"threadId": "t", "orbitProject": {"id": 7, "slug": "acme"}}}),
            json!({"filing": {"threadId": "t", "orbitProject": null}}),
            json!({"taskOwner": {"threadId": "t", "orbitTask": {"taskId": 7, "taskKey": "A-1"}}}),
        ] {
            assert!(
                crate::tool_result_matches("conn_thread_organize", &good),
                "{good}"
            );
        }
        for bad in [
            json!({}),
            json!({"filing": {"threadId": "t"}}),
            json!({"taskOwner": {"threadId": "t"}}),
            json!({"taskOwner": {"threadId": "t", "orbitTask": {"taskKey": "A-1"}}}),
            json!({"filing": {"orbitProject": null}}),
            json!({"filing": {"threadId": "t", "orbitProject": {"id": 0, "slug": "a"}}}),
            json!({"filing": {"threadId": "t", "orbitProject": {"id": 7, "slug": ""}}}),
            json!({"filing": {"threadId": "t", "orbitProject": {"id": 7}}}),
            json!({"filing": {"threadId": "t", "orbitProject": "acme"}}),
        ] {
            assert!(
                !crate::tool_result_matches("conn_thread_organize", &bad),
                "{bad}"
            );
        }
    }

    /// `file_project` sends one PUT under this environment and answers the project as the Hub
    /// holds it (its current slug, not the one passed). The thread's physical project, folder
    /// and local metadata stay as they were; no engine command runs.
    #[tokio::test(flavor = "current_thread")]
    async fn file_project_writes_the_hub_and_answers_its_project() {
        let f = fixture("organize-hub-file");
        let mut swamp = Client::open(&f.service, client(true)).await;
        let thread = launch_as_swamp(&mut swamp, "File", "hang", "full-access", "default").await;
        let physical = thread_field(&f, &thread, "projectId").await;
        let cwd = thread_field(&f, &thread, "worktreePath").await;
        let filed = swamp
            .ok(
                "conn_thread_organize",
                json!({"threadId": thread, "action": "file_project",
                       "orbitProject": {"id": 84, "slug": "an-old-slug"}}),
            )
            .await;
        assert_eq!(
            filed,
            json!({"filing": {"threadId": thread, "orbitProject": {"id": 84, "slug": "nick"}}})
        );
        assert_eq!(
            f.filings.calls(),
            [("PUT", "env-test".to_owned(), Some(thread.clone()))]
        );
        assert!(thread_field(&f, &thread, "orbitProject").await.is_null());
        assert_eq!(thread_field(&f, &thread, "projectId").await, physical);
        assert_eq!(thread_field(&f, &thread, "worktreePath").await, cwd);

        let unfiled = swamp
            .ok(
                "conn_thread_organize",
                json!({"threadId": thread, "action": "unfile_project"}),
            )
            .await;
        assert_eq!(
            unfiled,
            json!({"filing": {"threadId": thread, "orbitProject": null}})
        );
        assert_eq!(f.filings.calls().last().unwrap().0, "DELETE");
        // Unfiling again is a no-op on the Hub, not a failure.
        swamp
            .ok(
                "conn_thread_organize",
                json!({"threadId": thread, "action": "unfile_project"}),
            )
            .await;
    }

    /// Authorization, target and input checks run before the Hub is asked; each Hub refusal or
    /// outage comes back as an error and changes nothing here.
    #[tokio::test(flavor = "current_thread")]
    async fn refusals_reach_the_caller_without_a_local_change() {
        let f = fixture("organize-hub-refusals");
        let mut swamp = Client::open(&f.service, client(true)).await;
        let full = launch_as_swamp(&mut swamp, "Full", "hang", "full-access", "default").await;
        let narrow =
            launch_as_swamp(&mut swamp, "Narrow", "hang", "approval-required", "plan").await;
        let project = json!({"id": 84, "slug": "nick"});

        // A read-only client, an agent below the target's modes, an unknown thread, bad input.
        let mut reader = Client::open(&f.service, client(false)).await;
        let (code, _) = reader
            .failure(
                "conn_thread_organize",
                json!({"threadId": full, "action": "file_project", "orbitProject": project}),
            )
            .await;
        assert_eq!(code, "capability_denied");
        let mut agent = Client::open(&f.service, agent_of(&f, &narrow)).await;
        let (code, _) = agent
            .failure(
                "conn_thread_organize",
                json!({"threadId": full, "action": "file_project", "orbitProject": project}),
            )
            .await;
        assert_eq!(code, "runtime_mode_escalation_denied");
        let (code, _) = swamp
            .failure(
                "conn_thread_organize",
                json!({"threadId": "missing", "action": "file_project", "orbitProject": project}),
            )
            .await;
        assert_eq!(code, "thread_not_found");
        let (code, _) = swamp
            .failure(
                "conn_thread_organize",
                json!({"threadId": full, "action": "file_project",
                       "orbitProject": {"id": 84, "slug": " "}}),
            )
            .await;
        assert_eq!(code, "invalid_request");
        let (code, _) = swamp
            .failure(
                "conn_thread_organize",
                json!({"threadId": full, "action": "file_project"}),
            )
            .await;
        assert_eq!(code, "invalid_request");
        assert!(f.filings.calls().is_empty(), "{:?}", f.filings.calls());

        // A project the Hub does not know.
        let (code, _) = swamp
            .failure(
                "conn_thread_organize",
                json!({"threadId": full, "action": "file_project",
                       "orbitProject": {"id": 999, "slug": "gone"}}),
            )
            .await;
        assert_eq!(code, "invalid_request");
        for (failure, expected) in [
            (FilingError::Denied, "capability_denied"),
            (FilingError::Unavailable, "orchestration_error"),
            (FilingError::UnknownEnvironment, "orchestration_error"),
            (FilingError::Invalid, "orchestration_error"),
        ] {
            f.filings.fail(Some(failure));
            for args in [
                json!({"threadId": full, "action": "file_project", "orbitProject": project}),
                json!({"threadId": full, "action": "unfile_project"}),
            ] {
                let (code, _) = swamp.failure("conn_thread_organize", args).await;
                assert_eq!(code, expected, "{failure:?}");
            }
        }
        f.filings.fail(None);
        assert!(thread_field(&f, &full, "orbitProject").await.is_null());
        assert!(f.filings.state.lock().unwrap().filings.is_empty());
        // Other actions still dispatch their engine command.
        let pinned = swamp
            .ok(
                "conn_thread_organize",
                json!({"threadId": full, "action": "pin"}),
            )
            .await;
        assert!(pinned["sequence"].as_u64().unwrap() > 0);
    }

    /// Binding names the target thread in this environment, whatever the caller, and the thread
    /// shows the task at once. Any delivery of the Hub replaces what the bind wrote, and a bind
    /// never brings back a task the Hub took away. There is no unbind.
    #[tokio::test(flavor = "current_thread")]
    async fn bind_orbit_task_names_the_target_thread_and_yields_to_the_hub() {
        use conn_engine::{OrbitTaskChange, OrbitTaskSync};
        let f = fixture("organize-task-owner");
        let mut swamp = Client::open(&f.service, client(true)).await;
        let thread = launch_as_swamp(&mut swamp, "Owner", "hang", "full-access", "default").await;
        let task = crate::OwnedTask {
            owner: None,
            task: conn_contract::from_json(json!({
                "taskId": 41, "taskKey": "ACME-3", "projectSlug": "acme", "title": "Menu",
                "stage": "todo", "needsAttention": false, "updatedAt": "2026-01-01T00:00:00Z",
            }))
            .unwrap(),
        };
        f.filings.state.lock().unwrap().tasks = [(41, task.clone())].into();
        let args = |action: &str, id: i64| json!({"threadId": thread, "action": action, "orbitTask": {"taskId": id}});

        let bound = swamp
            .ok("conn_thread_organize", args("bind_orbit_task", 41))
            .await;
        assert_eq!(bound["taskOwner"]["orbitTask"]["taskKey"], "ACME-3");
        let owner = f.filings.state.lock().unwrap().tasks[&41].owner.clone();
        assert_eq!(
            owner,
            Some(crate::TaskOwner {
                environment_id: "env-test".into(),
                thread_id: thread.clone(),
            })
        );
        assert_eq!(
            thread_field(&f, &thread, "orbitTasks").await[0]["taskId"],
            41
        );
        let read = swamp
            .ok("conn_thread_read", json!({"threadId": thread}))
            .await;
        assert_eq!(read["thread"]["orbitTasks"][0]["taskKey"], "ACME-3");

        // The Hub's first delivery wins, though its task is older than the bind's answer.
        let deliver = async |sequence: u64, change: OrbitTaskChange| {
            let sync = OrbitTaskSync {
                task_id: 41,
                sequence,
                updated_at: "2025-12-31T00:00:00Z".into(),
                change,
                completes: None,
            };
            let engine = &f.service.config.engine;
            engine.sync_orbit_task(&thread, sync).await.unwrap();
        };
        let mut reviewing = task.task.clone();
        reviewing.stage = "reviewing".into();
        deliver(1, OrbitTaskChange::Upsert(Box::new(reviewing))).await;
        assert_eq!(
            thread_field(&f, &thread, "orbitTasks").await[0]["stage"],
            "reviewing"
        );
        deliver(2, OrbitTaskChange::Unbound).await;
        assert!(thread_field(&f, &thread, "orbitTasks").await.is_null());
        swamp
            .ok("conn_thread_organize", args("bind_orbit_task", 41))
            .await;
        assert!(thread_field(&f, &thread, "orbitTasks").await.is_null());

        for (failure, expected) in [
            (crate::TaskOwnerError::Denied, "capability_denied"),
            (crate::TaskOwnerError::Unavailable, "orchestration_error"),
            (crate::TaskOwnerError::OwnerBusy, "invalid_request"),
        ] {
            f.filings.state.lock().unwrap().owner_failure = Some(failure);
            let (code, _) = swamp
                .failure("conn_thread_organize", args("bind_orbit_task", 41))
                .await;
            assert_eq!(code, expected);
        }
        let (code, _) = swamp
            .failure("conn_thread_organize", args("bind_orbit_task", 0))
            .await;
        assert_eq!(code, "invalid_request");
        let catalog = include_str!("../catalog.jsonl");
        assert!(!catalog.contains("unbind_orbit_task"));
    }

    /// A server that does not reach Orbit refuses a filing and never writes it locally.
    #[tokio::test(flavor = "current_thread")]
    async fn without_a_hub_a_filing_is_refused() {
        let f = fixture("organize-hub-none");
        let service = with(&f, "env-test", None, None);
        let mut swamp = Client::open(&service, client(true)).await;
        let thread = launch_as_swamp(&mut swamp, "None", "hang", "full-access", "default").await;
        let (code, message) = swamp
            .failure(
                "conn_thread_organize",
                json!({"threadId": thread, "action": "file_project",
                       "orbitProject": {"id": 84, "slug": "nick"}}),
            )
            .await;
        assert_eq!(code, "orchestration_error");
        assert!(message.contains("Orbit"), "{message}");
        assert!(thread_field(&f, &thread, "orbitProject").await.is_null());
    }

    /// `f`'s engine behind a new service in `environment`, with `filings` and `peers`.
    fn with(
        f: &crate::tests::Fixture,
        environment: &str,
        filings: Option<FakeFilings>,
        peers: Option<Arc<dyn Peers>>,
    ) -> Arc<McpService> {
        let config = &f.service.config;
        McpService::new(McpConfig {
            listen_address: "0.0.0.0:4711".parse().unwrap(),
            refresh_provider: None,
            files: config.files.clone(),
            features: crate::Features::default(),
            worktrees: None,
            peers,
            settings: None,
            pull_requests: None,
            clone_repository: None,
            thread_filings: filings.map(|f| Arc::new(f) as Arc<dyn crate::ThreadFilings>),
            engine: config.engine.clone(),
            environment_id: environment.into(),
            label: config.label.clone(),
            server_version: config.server_version.clone(),
            platform: config.platform.clone(),
            providers: config.providers.clone(),
        })
    }

    /// Forwards every call to the one linked environment, as its link client.
    struct Link {
        there: Mutex<Option<Arc<McpService>>>,
    }

    impl Peers for Link {
        fn list(&self) -> conn_engine::BoxFuture<'_, Result<Vec<Value>, String>> {
            Box::pin(async { Ok(vec![]) })
        }

        fn get(
            &self,
            environment_id: &str,
        ) -> conn_engine::BoxFuture<'_, Result<Option<crate::LinkInfo>, String>> {
            let known = environment_id == "env-peer";
            Box::pin(async move {
                Ok(known.then(|| crate::LinkInfo {
                    label: "Peer".into(),
                    access: "full-access".into(),
                    expired: false,
                }))
            })
        }

        fn call(&self, call: PeerCall) -> conn_engine::BoxFuture<'_, Result<Value, PeerFailure>> {
            let there = self.there.lock().unwrap().clone();
            Box::pin(async move {
                let there = there.unwrap();
                assert_eq!(call.environment_id, "env-peer");
                let caller = Caller::Client(ClientCaller {
                    session_id: "link-session".into(),
                    max_runtime_mode: Some("full-access"),
                    label: "Here".into(),
                    linked: true,
                    sender_thread: call.sender.clone(),
                    ..ClientCaller::default()
                });
                crate::tools::call(&there, &caller, &call.tool, call.arguments, None)
                    .await
                    .map_err(|error| PeerFailure {
                        code: "orchestration_error".into(),
                        message: error.to_string(),
                    })
            })
        }
    }

    /// A filing for a thread in a linked environment runs there, so it is filed under that
    /// environment's id, never the one the call came from. Its list and read there show it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_linked_thread_is_filed_under_its_own_environment() {
        let hub = FakeFilings::with_projects(&[(84, "nick")]);
        let peer = fixture("organize-hub-peer");
        let there = with(&peer, "env-peer", Some(hub.clone()), None);
        let link = Arc::new(Link {
            there: Mutex::new(Some(there.clone())),
        });
        let local = fixture("organize-hub-local");
        let here = with(&local, "env-test", Some(hub.clone()), Some(link));
        let thread = {
            let mut direct = Client::open(&there, client(true)).await;
            launch_as_swamp(&mut direct, "Remote", "hang", "full-access", "default").await
        };
        let mut swamp = Client::open(&here, client(true)).await;
        let filed = swamp
            .ok(
                "conn_thread_organize",
                json!({"environmentId": "env-peer", "threadId": thread,
                       "action": "file_project", "orbitProject": {"id": 84, "slug": "nick"}}),
            )
            .await;
        assert_eq!(filed["filing"]["orbitProject"]["slug"], "nick");
        assert_eq!(
            hub.calls(),
            [("PUT", "env-peer".to_owned(), Some(thread.clone()))]
        );
        let read = swamp
            .ok(
                "conn_thread_read",
                json!({"environmentId": "env-peer", "threadId": thread}),
            )
            .await;
        assert_eq!(
            read["thread"]["orbitProject"],
            json!({"id": 84, "slug": "nick"})
        );
        assert_eq!(
            hub.calls().last().unwrap(),
            &("GET", "env-peer".to_owned(), None)
        );
        assert!(hub.calls().iter().all(|(_, env, _)| env == "env-peer"));
    }
}
