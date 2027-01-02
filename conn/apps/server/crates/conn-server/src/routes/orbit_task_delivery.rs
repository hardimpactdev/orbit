//! `POST /api/orbit/tasks/deliver`: one event of an Orbit task for the thread that owns it. It
//! keeps the thread's `orbitTasks` and pull request links current, wakes the thread when the
//! event asks for it, attaches the agent turn that runs now as a subagent, and settles the thread
//! when its last task chain has merged.

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use conn_contract::{ThreadOrbitTask, from_json};
use conn_engine::{
    Engine, EngineError, OrbitAgentTurn, OrbitChainEnd, OrbitCompletion, OrbitResult,
    OrbitSettleTarget, OrbitTaskChange, OrbitTaskSync, OrbitWakeOutcome, orbit_wake_id,
};
use conn_source_control::registry::{
    parse_change_request_url,
    thread_keys::{KeySource, normalize_thread_pull_request_key},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;

/// The longest event key and kind, in bytes.
const MAX_EVENT_BYTES: usize = 200;
/// The longest field of an agent turn, in bytes: above an id or a role, and a task's title.
const MAX_AGENT_BYTES: usize = 2_000;
/// The most characters of the Hub's summary one wake carries.
const MAX_SUMMARY_CHARS: usize = 4_000;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Delivery {
    environment_id: String,
    thread_id: String,
    /// Names the event. A retry sends it again.
    event_key: String,
    /// The Hub's monotonic outbox sequence, from 1. A retry sends it again.
    sequence: u64,
    event_kind: String,
    wake: bool,
    task: Task,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Task {
    task_id: i64,
    task_key: String,
    project_slug: String,
    title: String,
    mode: String,
    status: String,
    stage: String,
    gate: Option<String>,
    queue_position: Option<u32>,
    chain_index: Option<u32>,
    chain_total: Option<u32>,
    chain_complete: bool,
    needs_attention: bool,
    attention_reason: Option<String>,
    task_instance_environment_id: Option<String>,
    task_instance_project_id: Option<String>,
    commit: Option<String>,
    pull_request: Option<PullRequest>,
    next_task_key: Option<String>,
    summary: Option<String>,
    /// The agent turn that runs now. A Hub from before subagent attachment sends none.
    active_agent: Option<OrbitAgentTurn>,
    /// The turn that this event brings the result of, from a task instance that sleeps.
    finished_agent: Option<FinishedTurn>,
    updated_at: String,
}

#[derive(Deserialize)]
struct FinishedTurn {
    #[serde(flatten)]
    turn: OrbitAgentTurn,
    status: String,
    summary: String,
    /// The thread gets the turn with its result when it does not have it.
    #[serde(default)]
    attach: bool,
}

#[derive(Deserialize)]
struct PullRequest {
    number: u64,
    url: String,
    head: Option<String>,
}

fn refused(status: StatusCode, reason: &str) -> Response {
    (status, Json(json!({"reason": reason}))).into_response()
}

fn failed(error: &str) -> Response {
    eprintln!("conn-server: orbit task delivery: {error}");
    crate::http::internal_reason("task_delivery_failed")
}

fn no_thread() -> Response {
    refused(StatusCode::NOT_FOUND, "thread_not_found")
}

/// A newer change ended the ownership this event is about.
fn dropped() -> Json<Value> {
    Json(json!({"posted": false, "synced": false}))
}

pub(super) async fn deliver(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<Delivery>,
) -> Result<Json<Value>, Response> {
    super::delivery::authorize_agent(&state, &headers, &request.environment_id).await?;
    if !request.is_valid() {
        return Err(refused(StatusCode::BAD_REQUEST, "invalid_event"));
    }
    let engine = super::engine(&state)?;
    let engine = engine.as_ref();
    let sync = request.sync();
    let synced = engine
        .sync_orbit_task(&request.thread_id, sync.clone())
        .await
        .map_err(|error| failed(&error))?
        .ok_or_else(no_thread)?;
    // The link and the wake check it again, each in its own write: a removal can land between.
    if synced.superseded || !request.link_pull_request(engine, &sync).await {
        return Ok(dropped());
    }
    let posted = if request.wake {
        match request.post(engine, &sync, synced.settles).await? {
            OrbitWakeOutcome::Posted => true,
            OrbitWakeOutcome::AlreadyDelivered => false,
            OrbitWakeOutcome::Superseded => return Ok(dropped()),
        }
    } else {
        false
    };
    // After the wake, so a thread without a run has the wake's to hold the subagent.
    let attached = request.attach(&state, &sync).await?;
    request.finish(&state, &sync).await?;
    if synced.settles {
        // Also on a repeat: the first attempt may have stopped after its message.
        request.settle(&state, engine).await;
    }
    let mut answer = json!({"posted": posted, "synced": true});
    if let Some(attached) = attached {
        answer["attached"] = json!(attached);
    }
    Ok(Json(answer))
}

fn is_valid_turn(turn: &OrbitAgentTurn) -> bool {
    [
        &turn.environment_id,
        &turn.thread_id,
        &turn.run_id,
        &turn.role,
        &turn.title,
    ]
    .iter()
    .all(|text| !text.is_empty() && text.len() <= MAX_AGENT_BYTES)
}

impl Delivery {
    fn is_valid(&self) -> bool {
        [&self.event_key, &self.event_kind]
            .iter()
            .all(|text| !text.is_empty() && text.len() <= MAX_EVENT_BYTES)
            && i64::try_from(self.sequence).is_ok_and(|sequence| sequence > 0)
            && conn_support::time::utc_nanos_from_iso(&self.task.updated_at).is_some()
            && self.task.active_agent.as_ref().is_none_or(is_valid_turn)
            && self.task.finished_agent.as_ref().is_none_or(|ended| {
                is_valid_turn(&ended.turn)
                    && ["completed", "failed", "interrupted"].contains(&ended.status.as_str())
            })
    }

    /// Makes the agent turn that runs now a subagent of the thread. Answers whether its end wakes
    /// the thread from here, which the Hub then leaves to Conn; `None` when the event names no
    /// turn, or the task is no longer the thread's. A repeat changes nothing.
    async fn attach(
        &self,
        state: &AppState,
        sync: &OrbitTaskSync,
    ) -> Result<Option<bool>, Response> {
        let Some(turn) = &self.task.active_agent else {
            return Ok(None);
        };
        let (OrbitTaskChange::Upsert(_), Some(mcp)) = (&sync.change, &state.deps.mcp) else {
            return Ok(Some(false));
        };
        let attached = mcp
            .attach_orbit_agent(&self.thread_id, sync, turn)
            .await
            .map_err(|error| failed(&error))?;
        if !attached {
            eprintln!(
                "conn-server: orbit task {}: its {} turn is no subagent of its owner thread",
                self.task.task_id, turn.role
            );
        }
        Ok(Some(attached))
    }

    /// Ends the subagent of the turn whose result the event brings, which wakes the thread. A
    /// repeat changes nothing, as the first result stands.
    async fn finish(&self, state: &AppState, sync: &OrbitTaskSync) -> Result<(), Response> {
        let (Some(ended), OrbitTaskChange::Upsert(_), Some(mcp)) =
            (&self.task.finished_agent, &sync.change, &state.deps.mcp)
        else {
            return Ok(());
        };
        let result = OrbitResult {
            status: ended.status.clone(),
            text: ended.summary.clone(),
            attach: ended.attach,
        };
        mcp.finish_orbit_agent(&self.thread_id, sync, &ended.turn, &result)
            .await
            .map_err(|error| failed(&error))
    }

    fn wake_id(&self) -> String {
        orbit_wake_id(&self.thread_id, self.task.task_id, &self.event_key)
    }

    fn completion(&self) -> OrbitCompletion {
        OrbitCompletion {
            thread_id: self.thread_id.clone(),
            task_id: self.task.task_id,
            event_key: self.event_key.clone(),
        }
    }

    fn sync(&self) -> OrbitTaskSync {
        let completes =
            (self.event_kind == "merged" && self.task.chain_complete).then(|| OrbitChainEnd {
                event_key: self.event_key.clone(),
                wake: self.wake,
            });
        OrbitTaskSync {
            task_id: self.task.task_id,
            sequence: self.sequence,
            updated_at: self.task.updated_at.clone(),
            change: match self.event_kind.as_str() {
                "owner_unbound" => OrbitTaskChange::Unbound,
                "merged" => OrbitTaskChange::Ended,
                "cancelled" => OrbitTaskChange::Cancelled,
                _ => OrbitTaskChange::Upsert(Box::new(self.owned_task())),
            },
            completes,
        }
    }

    fn owned_task(&self) -> ThreadOrbitTask {
        let task = &self.task;
        let pull_request = task.pull_request.as_ref();
        ThreadOrbitTask {
            task_id: task.task_id,
            task_key: task.task_key.clone(),
            project_slug: task.project_slug.clone(),
            title: task.title.clone(),
            stage: task.stage.clone(),
            gate: task.gate.clone(),
            queue_position: task.queue_position.map(i64::from),
            chain_index: task.chain_index.map(i64::from),
            chain_total: task.chain_total.map(i64::from),
            needs_attention: task.needs_attention,
            attention_reason: task.attention_reason.clone(),
            pull_request_number: pull_request.and_then(|pr| i64::try_from(pr.number).ok()),
            pull_request_url: pull_request.map(|pr| pr.url.clone()),
            updated_at: task.updated_at.clone(),
        }
    }

    /// Links the task's pull request once per thread: the engine keeps a record of it, so
    /// a link the user removed stays removed. A failure never fails the delivery. `false`: the
    /// delivery is superseded.
    async fn link_pull_request(&self, engine: &dyn Engine, sync: &OrbitTaskSync) -> bool {
        let Some(pull_request) = &self.task.pull_request else {
            return true;
        };
        let Some((_, parsed)) = parse_change_request_url(&pull_request.url) else {
            eprintln!(
                "conn-server: orbit task {}: its pull request URL is not one Conn can link",
                self.task.task_id
            );
            return true;
        };
        let link = &parsed.link;
        let key = normalize_thread_pull_request_key(KeySource {
            host: &link.host,
            repository: &link.repository,
            number: link.number,
            authority: link.authority.as_deref(),
            url: None,
        });
        let linked = engine
            .link_orbit_pull_request(&self.thread_id, &key, &pull_request.url, sync)
            .await;
        linked.unwrap_or_else(|error| {
            eprintln!(
                "conn-server: orbit task {}: pull request link: {error}",
                self.task.task_id
            );
            true
        })
    }

    async fn post(
        &self,
        engine: &dyn Engine,
        sync: &OrbitTaskSync,
        settles: bool,
    ) -> Result<OrbitWakeOutcome, Response> {
        let command_id = self.wake_id();
        let command = from_json(json!({
            "type": "message.dispatch", "commandId": command_id, "threadId": self.thread_id,
            // Its own id again, so a repeat finds the run this message started.
            "messageId": command_id, "text": self.message(settles), "attachments": [],
            "dispatchMode": {"type": "queue_after_active"}, "createdBy": "user", "creationSource": "server",
        }))
        .map_err(|error| failed(&error.to_string()))?;
        match engine
            .post_orbit_wake(command, sync, &self.event_key, self.lasting())
            .await
        {
            Ok(outcome) => Ok(outcome),
            // The state is synced; the message waits until someone unarchives the thread.
            Err(EngineError::Rejected(error))
                if conn_contract::to_json(&error)["cause"]["_tag"]
                    == conn_engine::THREAD_ARCHIVED_ERROR =>
            {
                Err(refused(StatusCode::CONFLICT, "thread_archived"))
            }
            Err(error) => {
                // A thread deleted since the sync answers as a missing one.
                engine
                    .message_accepted(&self.thread_id, &self.wake_id())
                    .await
                    .map_err(|error| failed(&error))?
                    .ok_or_else(no_thread)?;
                Err(failed(&format!("{error:?}")))
            }
        }
    }

    /// The event's kind when it tells an outcome that stays true whatever follows: the task
    /// instance is ready, a check passed or a head was published. The Hub sends each only while
    /// it holds. Every other wake, a gate's too, says where the task stands, which a later one
    /// replaces.
    fn lasting(&self) -> Option<&str> {
        let outcome = ["instance_ready", "implement_finished", "pr_published"];
        (self.task.gate.is_none() && outcome.contains(&self.event_kind.as_str()))
            .then_some(self.event_kind.as_str())
    }

    /// The wake. It names the task by its key only: the numeric id reads like the key's number.
    /// The payload's `branch` stays out too, as the Hub builds branch names from that id.
    fn message(&self, settles: bool) -> String {
        let task = &self.task;
        let mut lines = vec![
            format!("Orbit task {} · {}", task.task_key, self.event_kind),
            format!(
                "{} ({}, {} mode, {})",
                task.title, task.project_slug, task.mode, task.status
            ),
        ];
        let mut line = |label: &str, value: Option<&str>| {
            if let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) {
                lines.push(format!("{label}: {value}"));
            }
        };
        let summary = task
            .summary
            .as_ref()
            .map(|text| text.chars().take(MAX_SUMMARY_CHARS).collect::<String>());
        line("Summary", summary.as_deref());
        line("Gate", task.gate.as_deref());
        if task.needs_attention {
            line(
                "Needs attention",
                Some(task.attention_reason.as_deref().unwrap_or("yes")),
            );
        }
        let head = task.pull_request.as_ref().and_then(|pr| pr.head.as_deref());
        line("Commit", task.commit.as_deref().or(head));
        line(
            "Pull request",
            task.pull_request.as_ref().map(|pr| pr.url.as_str()),
        );
        line(
            "Task instance environmentId",
            task.task_instance_environment_id.as_deref(),
        );
        line(
            "Task instance projectId",
            task.task_instance_project_id.as_deref(),
        );
        line("Next task", task.next_task_key.as_deref());
        lines.extend(self.hint(settles).map(str::to_owned));
        lines.join("\n")
    }

    /// What the owner can do about the event, if anything.
    fn hint(&self, settles: bool) -> Option<&'static str> {
        if self.event_kind == "turn_stalled" {
            Some(
                "Read the task's thread in its environment with conn_thread_read, then steer it with conn_thread_send.",
            )
        } else if settles {
            Some(
                "The task chain is complete. Report the result; this thread settles when this turn ends.",
            )
        } else if self.task.gate.is_some() {
            Some("Review the result, then continue with task:step or free its slot with task:park.")
        } else if self.task.needs_attention {
            Some("Read the task with task:show and resolve what it waits for.")
        } else {
            None
        }
    }

    /// Settles the thread after the run the event's first delivery named, so that run is not
    /// cancelled; at once when the thread was idle then. Best effort: the automatic sweep also
    /// settles a thread whose pull requests merged.
    async fn settle(&self, state: &AppState, engine: &dyn Engine) {
        let completion = self.completion();
        let settled = match engine.orbit_settle_target(&completion).await {
            Ok(None) => Ok(()),
            Ok(Some(OrbitSettleTarget::Now)) => {
                engine.settle_orbit_completion(&completion, None).await
            }
            Ok(Some(OrbitSettleTarget::AfterRun(run_id))) => match &state.deps.mcp {
                Some(mcp) => {
                    mcp.settle_completion_after_run(completion, run_id);
                    Ok(())
                }
                None => Err("no MCP service".into()),
            },
            Err(error) => Err(error),
        };
        if let Err(error) = settled {
            eprintln!("conn-server: orbit task settle: {error}");
        }
    }
}
