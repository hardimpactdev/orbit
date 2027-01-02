//! The Orbit tasks a thread owns. The Hub is the source: its deliveries and the owner changes
//! made here write whole records to `orbit_tasks`, one per thread and task, and a removed task
//! keeps its record so an older retry never brings it back. The thread's `orbitTasks` shows the
//! most recent of them; every decision reads the records.
//!
//! `orbit_task_completions` keeps, per event that finished a task chain, what the event's
//! settlement waits for and how it ended, so a repeat never settles later work.
//! `orbit_task_pr_links` keeps which pull requests were linked for a task, so a link the user
//! removed stays removed, also after the command's receipt expired.
//! `orbit_task_wake_deliveries` keeps which events woke the thread, so a retry never wakes it
//! again, also after the message's receipt expired.
//!
//! A turn of a task's agent is an ordinary remote task of the owner thread ([`attach_agent`]).
//! Its row names the Orbit task in [`ROW_TASK`], and so does the row of a follow-up sent to the
//! agent's thread. Every removal of the task releases those rows.

use conn_contract::ThreadOrbitTask;
use conn_source_control_core::registry::thread_keys::ThreadPullRequestKey;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::commands::{
    CommandError, Effect, Outcome, decode, finish_run, is_live, live_thread, patch_thread, reject,
    settle, thread_pull_request_link,
};
use crate::store::{Draft, StoreResult, Tx, err};
use crate::{families, membership};

pub(crate) const FIELD: &str = "orbitTasks";
/// The internal command: never a contract command, so no client can dispatch it.
pub(crate) const COMMAND: &str = "thread.orbit-task.sync";
/// The internal command that links a task's pull request.
pub(crate) const LINK_COMMAND: &str = "thread.orbit-task.link-pull-request";
/// The field that makes a `thread.auto-settle` the settlement of a finished task chain. The
/// contract command has no such field, so no client can send it.
pub(crate) const COMPLETION: &str = "orbitCompletion";
/// The field that names the delivery a wake or a pull request link belongs to, an
/// [`OrbitTaskSync`]. No contract command has it, so no client can send it.
const DELIVERY: &str = "orbitDelivery";
/// The field that holds a wake's event key, next to [`DELIVERY`].
const WAKE_EVENT: &str = "orbitWakeEvent";
/// The field of a wake that holds its kind when it is lasting, see [`mark_wake`].
const WAKE_LASTING: &str = "orbitWakeLasting";
/// The field that holds the [`OrbitResult`] of an agent turn, next to [`AGENT_TURN`].
const AGENT_RESULT: &str = "orbitAgentResult";
/// The field that makes a remote task request the attachment of an [`OrbitAgentTurn`], next to
/// [`DELIVERY`].
pub(crate) const AGENT_TURN: &str = "orbitAgentTurn";
/// The field of a remote task's row that holds the id of the Orbit task whose agent it follows.
/// Each such row stands for exactly one run of the agent's thread.
pub(crate) const ROW_TASK: &str = "orbitTaskId";
/// Why [`admit`] refuses a write. Never recorded, and never shown to a caller.
pub(crate) const SUPERSEDED: &str = "\u{0}orbit delivery superseded";
pub(crate) const DELIVERED: &str = "\u{0}orbit wake delivered";
/// The most tasks `orbitTasks` shows: the ones that changed last. The records have no cap.
const MAX_SHOWN: usize = 100;

const WAKE: &str = "orbit-task-wake";
const AGENT: &str = "orbit-task-agent";
const SETTLE: &str = "orbit-task-settle";

const PENDING: &str = "pending";
const SETTLED: &str = "settled";
const IDLE_SETTLED: &str = "idle_settled";
const KEPT: &str = "kept";

pub(crate) const SCHEMA: &str = "
-- `sequence`, `updated_at` (UTC with nine fraction digits, so it sorts as text) and
-- `is_terminal` order the deliveries of a task. A removed task keeps its row without `task`.
CREATE TABLE IF NOT EXISTS orbit_tasks (
  thread_id   TEXT NOT NULL,
  task_id     INTEGER NOT NULL,
  sequence    INTEGER NOT NULL,
  updated_at  TEXT NOT NULL,
  is_terminal INTEGER NOT NULL,
  removed     INTEGER NOT NULL,
  task        TEXT,
  PRIMARY KEY (thread_id, task_id)
) WITHOUT ROWID;
-- `run_id`: the run whose end settles the thread, or for an idle thread its latest run then.
CREATE TABLE IF NOT EXISTS orbit_task_completions (
  thread_id  TEXT NOT NULL,
  task_id    INTEGER NOT NULL,
  event_key  TEXT NOT NULL,
  wake_id    TEXT,
  run_id     TEXT,
  idle       INTEGER NOT NULL,
  outcome    TEXT NOT NULL,
  created_ms INTEGER NOT NULL,
  PRIMARY KEY (thread_id, task_id, event_key)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS orbit_pending_targets ON orbit_task_completions(thread_id, run_id)
WHERE outcome = 'pending' AND idle = 0;
-- `pr_key`: the canonical `host/repository#number`.
CREATE TABLE IF NOT EXISTS orbit_task_pr_links (
  thread_id TEXT NOT NULL,
  pr_key    TEXT NOT NULL,
  PRIMARY KEY (thread_id, pr_key)
) WITHOUT ROWID;
-- `run_id` is the original run for settlement. The message id (`wake_id`) stays with
-- the wake through promotion and steer recovery. Older rows only recorded the origin.
-- `lasting`: the kind of a wake that other kinds do not replace, see `mark_wake`.
CREATE TABLE IF NOT EXISTS orbit_task_wake_deliveries (
  thread_id   TEXT NOT NULL,
  event_key   TEXT NOT NULL,
  run_id      TEXT NOT NULL,
  wake_id     TEXT,
  task_id     INTEGER,
  sequence    INTEGER,
  updated_at  TEXT,
  is_terminal INTEGER,
  revoked     INTEGER NOT NULL DEFAULT 0,
  lasting     TEXT,
  PRIMARY KEY (thread_id, event_key)
) WITHOUT ROWID;
";

/// One change to a thread's Orbit tasks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrbitTaskSync {
    pub task_id: i64,
    /// The Hub's delivery sequence, from 1. A change made here before the Hub's own delivery has 0.
    pub sequence: u64,
    /// The task's own version, as RFC 3339.
    pub updated_at: String,
    pub change: OrbitTaskChange,
    /// Set when the event finished the task's chain.
    #[serde(default)]
    pub completes: Option<OrbitChainEnd>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OrbitTaskChange {
    Upsert(Box<ThreadOrbitTask>),
    /// The thread no longer owns the task.
    Unbound,
    /// The task merged. What its agents said before is still the thread's.
    Ended,
    /// The task was cancelled.
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrbitChainEnd {
    pub event_key: String,
    /// Whether the event wakes the thread: its settlement then waits for that wake's run.
    pub wake: bool,
}

impl OrbitTaskSync {
    /// The owner change made here. Any delivery of the Hub replaces it.
    pub fn bound(task: ThreadOrbitTask) -> Self {
        Self {
            task_id: task.task_id,
            sequence: 0,
            updated_at: task.updated_at.clone(),
            change: OrbitTaskChange::Upsert(Box::new(task)),
            completes: None,
        }
    }

    pub(crate) fn command(&self, thread_id: &str) -> Value {
        let mut command = json!(self);
        command["type"] = json!(COMMAND);
        command["commandId"] = json!(format!("orbit-task-sync:{}", conn_support::uuid_v4()));
        command["threadId"] = json!(thread_id);
        command
    }

    fn is_removal(&self) -> bool {
        !matches!(self.change, OrbitTaskChange::Upsert(_))
    }

    fn version(&self) -> Option<Version> {
        Some(Version {
            sequence: i64::try_from(self.sequence).ok()?,
            updated_at: conn_support::time::utc_nanos_from_iso(&self.updated_at)?,
            is_terminal: matches!(
                self.change,
                OrbitTaskChange::Ended | OrbitTaskChange::Cancelled
            ),
        })
    }

    /// Whether a newer change is recorded and either of the two removed the task. An older state
    /// of a task the thread still owns is only out of date: it may wake the thread once.
    fn is_superseded(&self, conn: &Connection, thread_id: &str) -> StoreResult<bool> {
        let Some((stored, removed)) = record(conn, thread_id, self.task_id)? else {
            return Ok(false);
        };
        Ok(
            (removed || self.is_removal())
                && self.version().is_some_and(|version| version < stored),
        )
    }
}

/// What orders the changes of one task, most significant first.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Version {
    sequence: i64,
    updated_at: String,
    is_terminal: bool,
}

/// The agent turn of a task that runs now, in its task instance's environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrbitAgentTurn {
    pub environment_id: String,
    pub thread_id: String,
    pub run_id: String,
    pub role: String,
    pub title: String,
}

/// What an agent turn left that ended where this server cannot read it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrbitResult {
    /// `completed`, `failed` or `interrupted`.
    pub status: String,
    pub text: String,
    /// The thread gets the turn with its result when it does not have it.
    pub attach: bool,
}

/// Whether `row` follows one run of an Orbit task's agent.
pub fn is_orbit_run(row: &Value) -> bool {
    row[ROW_TASK].is_i64()
}

impl OrbitAgentTurn {
    /// Names the turn within its owner thread, so the thread has one task for it however often
    /// it is told.
    fn key(&self, task_id: i64) -> String {
        format!(
            "{AGENT}:{task_id}:{}:{}:{}",
            self.environment_id, self.thread_id, self.run_id
        )
    }

    fn runs_in(&self, row: &Value) -> bool {
        row["remoteChild"]["environmentId"] == self.environment_id.as_str()
            && row["remoteChild"]["threadId"] == self.thread_id.as_str()
    }

    /// The task among `rows` whose end wakes, or woke, the thread for this turn: its own, or one
    /// an agent attached to the same run. An open one without a run follows the newest.
    pub fn followed<'a>(&self, rows: &'a [Value]) -> Option<&'a Value> {
        rows.iter().find(|row| {
            let run = &row["remoteChild"]["runId"];
            row["origin"] == "app_owned"
                && self.runs_in(row)
                && row["detachedAt"].is_null()
                && (*run == self.run_id.as_str() || (run.is_null() && row["result"].is_null()))
        })
    }

    /// The command that attaches the turn as delivery `sync` tells it, or ends it with `result`.
    /// `label` names the environment.
    pub(crate) fn command(
        &self,
        thread_id: &str,
        sync: &OrbitTaskSync,
        label: &str,
        result: Option<&OrbitResult>,
    ) -> Value {
        json!({
            "type": "delegated_task.remote.request",
            "commandId": format!("{AGENT}-attach:{}", conn_support::uuid_v4()),
            "threadId": thread_id, "parentThreadId": thread_id,
            "task": format!("Orbit task agent turn ({}): {}", self.role, self.title),
            "title": self.title,
            // The driver runs there, and the Hub does not name its model.
            "driver": "remote", "modelSelection": {"instanceId": "remote", "model": "remote"},
            "remoteChild": {
                "environmentId": self.environment_id, "threadId": self.thread_id,
                "label": label, "title": self.title, "runId": self.run_id,
            },
            "completionWake": "always", ROW_TASK: sync.task_id,
            AGENT_TURN: self, DELIVERY: sync, AGENT_RESULT: result,
        })
    }
}

/// A thread after [`OrbitTaskSync`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OrbitTasksSynced {
    /// A newer change is recorded, and it or this one removed the task, so this one is about an
    /// ownership that is over: it links, wakes and settles nothing.
    pub superseded: bool,
    /// The event's settlement still waits: see [`OrbitCompletion`].
    pub settles: bool,
}

/// One event that finished a task chain, on the thread that owned the task.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct OrbitCompletion {
    pub thread_id: String,
    pub task_id: i64,
    pub event_key: String,
}

/// When a waiting [`OrbitCompletion`] settles its thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OrbitSettleTarget {
    /// The thread was idle at the event.
    Now,
    AfterRun(String),
}

impl OrbitCompletion {
    pub(crate) fn command(&self, latest_run_id: Option<&str>) -> Value {
        let mut command = json!({
            "type": "thread.auto-settle", "threadId": self.thread_id,
            "commandId": format!("{}:{}", self.scoped_id(SETTLE), conn_support::uuid_v4()),
            COMPLETION: {"taskId": self.task_id, "eventKey": self.event_key},
        });
        if let Some(run_id) = latest_run_id {
            command["expectedLatestRunId"] = json!(run_id);
        }
        command
    }

    pub fn wake_id(&self) -> String {
        self.scoped_id(WAKE)
    }

    fn scoped_id(&self, namespace: &str) -> String {
        let task_id = self.task_id.to_string();
        scoped_id(namespace, &[&self.thread_id, &task_id, &self.event_key])
    }
}

/// A command id in `namespace` for exactly these parts. Receipts share one key space over every
/// thread, so each part is hashed behind its length: no two lists of parts read the same.
pub fn scoped_id(namespace: &str, parts: &[&str]) -> String {
    let mut bytes = Vec::new();
    for part in parts {
        bytes.extend((part.len() as u64).to_be_bytes());
        bytes.extend(part.as_bytes());
    }
    let hash = conn_support::hex::hex(&conn_support::hmac::sha256(&bytes));
    format!("{namespace}:{hash}")
}

/// The command and message id of the wake one event sends its owner thread.
pub fn orbit_wake_id(thread_id: &str, task_id: i64, event_key: &str) -> String {
    scoped_id(WAKE, &[thread_id, &task_id.to_string(), event_key])
}

/// What became of one event's wake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrbitWakeOutcome {
    Posted,
    /// The event woke this thread before.
    AlreadyDelivered,
    /// See [`OrbitTasksSynced::superseded`].
    Superseded,
}

/// Makes the `message.dispatch` in `command` the wake of event `event_key` of delivery `sync`.
/// A wake replaces the task's earlier ones, which say where the task no longer stands. `lasting`
/// names the kind of one that tells an outcome instead, such as a passed check: that stays true
/// beside what came later, so only a newer wake of its kind or the end of the ownership does.
pub(crate) fn mark_wake(
    command: &mut Value,
    sync: &OrbitTaskSync,
    event_key: &str,
    lasting: Option<&str>,
) {
    command[DELIVERY] = json!(sync);
    command[WAKE_EVENT] = json!(event_key);
    command[WAKE_LASTING] = json!(lasting);
}

pub(crate) struct Wake {
    event_key: String,
    lasting: Option<String>,
    task_id: i64,
    version: Version,
}

pub(crate) fn wake_event(command: &Value) -> Result<Option<Wake>, CommandError> {
    let Some(event_key) = command[WAKE_EVENT].as_str() else {
        return Ok(None);
    };
    let sync: OrbitTaskSync = decode(command[DELIVERY].clone())?;
    let Some(version) = sync.version() else {
        return reject("Invalid Orbit task sequence or updatedAt.");
    };
    Ok(Some(Wake {
        event_key: event_key.to_owned(),
        lasting: command[WAKE_LASTING].as_str().map(str::to_owned),
        task_id: sync.task_id,
        version,
    }))
}

/// Checks a delivery's wake or pull request link in the write that would admit it: a removal
/// that landed since the delivery was synced refuses it, and so does a wake the event already
/// sent. The refusal records no receipt, so a task the Hub gives back can still link and wake.
pub(crate) fn admit(tx: &Tx<'_>, command: &Value) -> Result<(), CommandError> {
    if command[DELIVERY].is_null() {
        return Ok(());
    }
    let thread_id = command["threadId"].as_str().unwrap_or_default();
    let sync: OrbitTaskSync = decode(command[DELIVERY].clone())?;
    if sync.is_superseded(tx.sql(), thread_id)? {
        return reject(SUPERSEDED);
    }
    if let Some(event_key) = command[WAKE_EVENT].as_str() {
        if wake_delivered(tx.sql(), thread_id, event_key)? {
            return reject(DELIVERED);
        }
        // A newer state alone need not wake the owner. Only a newer wake replaces this one.
        if let Some(version) = sync.version()
            && newer_wake(
                tx.sql(),
                thread_id,
                sync.task_id,
                &version,
                command[WAKE_LASTING].as_str(),
            )?
        {
            return reject(SUPERSEDED);
        }
    }
    Ok(())
}

fn wake_delivered(conn: &Connection, thread_id: &str, event_key: &str) -> StoreResult<bool> {
    conn.prepare_cached(
        "SELECT 1 FROM orbit_task_wake_deliveries WHERE thread_id = ?1 AND event_key = ?2",
    )
    .and_then(|mut stmt| stmt.exists([thread_id, event_key]))
    .map_err(err)
}

/// Why nothing but the user may settle `thread` now, for every automatic settlement. Read in the
/// write that settles, so a pin or a task bound since the caller read the thread counts.
pub(crate) fn automatic_settle_refusal(
    conn: &Connection,
    thread: &Value,
) -> StoreResult<Option<String>> {
    let id = thread["id"].as_str().unwrap_or_default();
    let set = |field: &str| thread.get(field).is_some_and(|value| !value.is_null());
    Ok(if set("archivedAt") {
        Some(format!("Thread {id} is archived."))
    } else if set("pinnedAt") {
        Some(format!("Thread {id} is pinned."))
    } else if set("autoSettleDisabledAt") {
        Some(format!("Thread {id} opted out of automatic settlement."))
    } else if owns_tasks(conn, id)? {
        Some(format!("Thread {id} still owns an Orbit task."))
    } else {
        None
    })
}

pub(crate) fn owns_tasks(conn: &Connection, thread_id: &str) -> StoreResult<bool> {
    conn.prepare_cached("SELECT 1 FROM orbit_tasks WHERE thread_id = ?1 AND removed = 0")
        .and_then(|mut stmt| stmt.exists([thread_id]))
        .map_err(err)
}

pub(crate) fn sync(tx: &mut Tx<'_>, command: Value) -> Outcome {
    let thread_id = command["threadId"].as_str().unwrap_or_default().to_owned();
    let sync: OrbitTaskSync = decode(command)?;
    let Some(version) = sync.version() else {
        return reject("Invalid Orbit task sequence or updatedAt.");
    };
    let thread = live_thread(tx, &thread_id)?;
    write_record(tx.sql(), &thread_id, &sync, &version)?;
    if sync.is_removal() {
        // An unread steer can outlive the removal and even a later rebind. Keep the
        // removal on the delivery when the next upsert replaces the task record.
        tx.sql()
            .execute(
                "UPDATE orbit_task_wake_deliveries SET revoked = 1
                 WHERE thread_id = ?1 AND task_id = ?2 AND revoked = 0
                   AND (sequence, updated_at, is_terminal) < (?3, ?4, ?5)
                   AND NOT (is_terminal AND ?5)",
                params![
                    thread_id,
                    sync.task_id,
                    version.sequence,
                    version.updated_at,
                    version.is_terminal
                ],
            )
            .map_err(err)?;
        cancel_stale_wakes(tx, &thread_id, sync.task_id)?;
    }
    let effects = if sync.is_removal()
        && record(tx.sql(), &thread_id, sync.task_id)?.is_some_and(|(stored, _)| stored == version)
    {
        release_agents(tx, &thread_id, &sync)?
    } else {
        vec![]
    };
    let shown = shown(tx.sql(), &thread_id)?;
    if thread[FIELD].as_array().map_or(&[][..], Vec::as_slice) != shown {
        // `updatedAt` stays: a task that moves on is no activity in the thread.
        patch_thread(
            tx,
            &thread_id,
            "thread.metadata-updated",
            false,
            |thread, _| {
                if let Some(map) = thread.as_object_mut() {
                    if shown.is_empty() {
                        map.remove(FIELD);
                    } else {
                        map.insert(FIELD.into(), Value::Array(shown));
                    }
                }
            },
        )?;
    }
    if let Some(end) = &sync.completes {
        let completion = OrbitCompletion {
            thread_id,
            task_id: sync.task_id,
            event_key: end.event_key.clone(),
        };
        record_completion(tx, &thread, &completion, end.wake, &version)?;
    }
    Ok(effects)
}

/// Attaches an [`OrbitAgentTurn`] to its owner thread: a remote task, as `attach_subagent` records
/// one, under the thread's active run, else its latest, else none. The thread may be idle, as
/// Orbit starts turns on its own. A task of the thread that follows the run already becomes the
/// Orbit task's. It writes nothing when a newer delivery is recorded, or when the turn's end could
/// not wake the thread: it is archived or settled. [`OrbitAgentTurn::followed`] then says which.
/// With an [`OrbitResult`] the turn ends in the same write.
pub(crate) fn attach_agent(tx: &mut Tx<'_>, mut command: Value) -> Outcome {
    let thread_id = command["threadId"].as_str().unwrap_or_default().to_owned();
    let sync: OrbitTaskSync = decode(command[DELIVERY].clone())?;
    let turn: OrbitAgentTurn = decode(command[AGENT_TURN].clone())?;
    let thread = live_thread(tx, &thread_id)?;
    let current = record(tx.sql(), &thread_id, sync.task_id)?
        .is_some_and(|(stored, removed)| !removed && Some(stored) == sync.version());
    if !current {
        return Ok(vec![]);
    }
    let rows = tx.entities(&thread_id, "subagents")?;
    let result: Option<OrbitResult> = decode(command[AGENT_RESULT].clone())?;
    if let Some(row) = turn.followed(&rows) {
        let mut row = row.clone();
        if row[ROW_TASK] != sync.task_id {
            row[ROW_TASK] = json!(sync.task_id);
            let run = row["runId"].as_str().map(str::to_owned);
            tx.append(
                Draft::new(&thread_id, "subagent.updated", row.clone())
                    .run(run.as_deref())
                    .without_instance(),
            )?;
        }
        // The first result stands.
        return match result {
            Some(result) if row["result"].is_null() => end_turn(tx, &thread_id, row, &result),
            _ => Ok(vec![]),
        };
    }
    let key = turn.key(sync.task_id);
    let id = families::task_node_id(&key);
    // Let go before, when the thread lost the task during this turn.
    let released = rows.iter().any(|row| row["id"] == id.as_str());
    let takes = match &result {
        // It needs no wake to be worth keeping: the thread has it once it is taken up again.
        Some(result) => result.attach,
        None => thread["archivedAt"].is_null() && !crate::is_settled(&thread),
    };
    if released || !takes {
        return Ok(vec![]);
    }
    let run =
        families::follow_up_owner_run(tx, &thread_id)?.filter(|run| run["rootNodeId"].is_string());
    if let Some(run) = &run {
        command["parentNodeId"] = run["rootNodeId"].clone();
    }
    families::record_remote(tx, &command, &key, &thread, run.as_ref())?;
    match (result, tx.entity(&thread_id, "subagents", &id)?) {
        (Some(result), Some(row)) => end_turn(tx, &thread_id, row, &result),
        _ => Ok(vec![]),
    }
}

/// Ends `row` with the result the Hub brought, which wakes the thread as its follower's would.
/// Nothing is left to stop there.
fn end_turn(tx: &mut Tx<'_>, thread_id: &str, mut row: Value, result: &OrbitResult) -> Outcome {
    if !["completed", "failed", "interrupted"].contains(&result.status.as_str()) {
        return reject("An agent turn ends completed, failed or interrupted.");
    }
    row["remoteChild"]["stoppedThere"] = json!(true);
    Ok(families::finish_remote(
        tx,
        thread_id,
        row,
        &result.status,
        &result.text,
        "pending",
    )?)
}

/// The thread no longer owns the task: it stops following the task's agents, with the follow-ups
/// it sent them, and no wake of theirs reaches it. After a merge, what they said before still
/// does. Their work is not stopped and their environment is not called: another owner may follow
/// it, and the task instance may sleep.
fn release_agents(
    tx: &mut Tx<'_>,
    thread_id: &str,
    sync: &OrbitTaskSync,
) -> StoreResult<Vec<Effect>> {
    let agents: Vec<(Value, Value)> = tx
        .entities(thread_id, "subagents")?
        .iter()
        .filter(|row| row[ROW_TASK] == sync.task_id)
        .map(|row| {
            let remote = &row["remoteChild"];
            (remote["environmentId"].clone(), remote["threadId"].clone())
        })
        .collect();
    if agents.is_empty() {
        return Ok(vec![]);
    }
    let note = match sync.change {
        OrbitTaskChange::Ended | OrbitTaskChange::Cancelled => {
            "The Orbit task ended, so this thread no longer follows its agent."
        }
        OrbitTaskChange::Unbound | OrbitTaskChange::Upsert(_) => {
            "This thread no longer owns the Orbit task, so it no longer follows its agent."
        }
    };
    let merged = sync.change == OrbitTaskChange::Ended;
    membership::release(tx, thread_id, note, None, |row| {
        !(merged && row["result"].is_string())
            && agents.iter().any(|(environment, thread)| {
                row["remoteChild"]["environmentId"] == *environment
                    && row["remoteChild"]["threadId"] == *thread
            })
    })
}

pub(crate) fn link_command(
    thread_id: &str,
    key: &ThreadPullRequestKey,
    url: &str,
    sync: &OrbitTaskSync,
) -> Value {
    let pr_key = key.text();
    json!({
        "type": LINK_COMMAND, "commandId": scoped_id("orbit-task-pr", &[thread_id, &pr_key]),
        "threadId": thread_id, "prKey": pr_key, "host": key.host, "repository": key.repository,
        "number": key.number, "url": url, "source": "agent", DELIVERY: sync,
    })
}

/// Links a task's pull request to its thread, unless that was done before. The record and the
/// link are one write, which [`admit`] let through.
pub(crate) fn link_pull_request(tx: &mut Tx<'_>, mut command: Value) -> Outcome {
    let thread_id = command["threadId"].as_str().unwrap_or_default();
    live_thread(tx, thread_id)?;
    let recorded = tx
        .sql()
        .execute(
            "INSERT OR IGNORE INTO orbit_task_pr_links (thread_id, pr_key) VALUES (?1, ?2)",
            params![thread_id, command["prKey"].as_str().unwrap_or_default()],
        )
        .map_err(err)?;
    if recorded == 0 {
        return Ok(vec![]);
    }
    command["type"] = json!("thread.pull-request.link");
    thread_pull_request_link(tx, command)
}

/// Writes the change unless the record is as new or newer.
fn write_record(
    conn: &Connection,
    thread_id: &str,
    sync: &OrbitTaskSync,
    version: &Version,
) -> StoreResult<()> {
    let task = match &sync.change {
        OrbitTaskChange::Upsert(task) => Some(json!(task).to_string()),
        OrbitTaskChange::Unbound | OrbitTaskChange::Ended | OrbitTaskChange::Cancelled => None,
    };
    conn.execute(
        "INSERT INTO orbit_tasks
           (thread_id, task_id, sequence, updated_at, is_terminal, removed, task)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (thread_id, task_id) DO UPDATE SET
           sequence = excluded.sequence, updated_at = excluded.updated_at,
           is_terminal = excluded.is_terminal, removed = excluded.removed, task = excluded.task
         WHERE (excluded.sequence, excluded.updated_at, excluded.is_terminal)
             > (orbit_tasks.sequence, orbit_tasks.updated_at, orbit_tasks.is_terminal)",
        params![
            thread_id,
            sync.task_id,
            version.sequence,
            version.updated_at,
            version.is_terminal,
            sync.is_removal(),
            task
        ],
    )
    .map(drop)
    .map_err(err)
}

/// A task's version, and whether it is removed.
fn record(
    conn: &Connection,
    thread_id: &str,
    task_id: i64,
) -> StoreResult<Option<(Version, bool)>> {
    conn.query_row(
        "SELECT sequence, updated_at, is_terminal, removed FROM orbit_tasks
         WHERE thread_id = ?1 AND task_id = ?2",
        params![thread_id, task_id],
        |row| {
            let version = Version {
                sequence: row.get(0)?,
                updated_at: row.get(1)?,
                is_terminal: row.get(2)?,
            };
            Ok((version, row.get(3)?))
        },
    )
    .optional()
    .map_err(err)
}

/// What `orbitTasks` shows: the [`MAX_SHOWN`] tasks that changed last, by id.
fn shown(conn: &Connection, thread_id: &str) -> StoreResult<Vec<Value>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT task FROM (
               SELECT task_id, task FROM orbit_tasks WHERE thread_id = ?1 AND removed = 0
               ORDER BY updated_at DESC, task_id DESC LIMIT ?2)
             ORDER BY task_id",
        )
        .map_err(err)?;
    let rows = stmt
        .query_map(params![thread_id, MAX_SHOWN as i64], |row| {
            row.get::<_, String>(0)
        })
        .map_err(err)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(err)?;
    rows.iter()
        .map(|text| serde_json::from_str(text).map_err(|e| format!("store: bad json: {e}")))
        .collect()
}

struct CompletionRow {
    wake_id: Option<String>,
    run_id: Option<String>,
    idle: bool,
    outcome: String,
    created_ms: i64,
}

fn completion_row(
    conn: &Connection,
    completion: &OrbitCompletion,
) -> StoreResult<Option<CompletionRow>> {
    conn.query_row(
        "SELECT wake_id, run_id, idle, outcome, created_ms FROM orbit_task_completions
         WHERE thread_id = ?1 AND task_id = ?2 AND event_key = ?3",
        params![
            completion.thread_id,
            completion.task_id,
            completion.event_key
        ],
        |row| {
            Ok(CompletionRow {
                wake_id: row.get(0)?,
                run_id: row.get(1)?,
                idle: row.get(2)?,
                outcome: row.get(3)?,
                created_ms: row.get(4)?,
            })
        },
    )
    .optional()
    .map_err(err)
}

/// Decides once, in the event's own write, what its settlement waits for: its wake's run (known
/// when the wake is admitted, [`bind_wake`]), else the last run still to end, else nothing. An
/// event that is out of date, or whose thread may not settle, never settles it.
fn record_completion(
    tx: &mut Tx<'_>,
    thread: &Value,
    completion: &OrbitCompletion,
    wake: bool,
    version: &Version,
) -> StoreResult<()> {
    if completion_row(tx.sql(), completion)?.is_some() {
        return Ok(());
    }
    let current = record(tx.sql(), &completion.thread_id, completion.task_id)?
        .is_some_and(|(stored, _)| stored == *version);
    let may_settle = current && automatic_settle_refusal(tx.sql(), thread)?.is_none();
    let runs = tx.entities(&completion.thread_id, "runs")?;
    let live = newest(runs.iter().filter(|run| is_live(run)));
    let idle = !wake && live.is_none();
    let run_id = match (wake, live) {
        (true, _) => None,
        (false, Some(run_id)) => Some(run_id),
        (false, None) => newest(runs.iter()),
    };
    tx.sql()
        .execute(
            "INSERT INTO orbit_task_completions
               (thread_id, task_id, event_key, wake_id, run_id, idle, outcome, created_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                completion.thread_id,
                completion.task_id,
                completion.event_key,
                wake.then(|| completion.scoped_id(WAKE)),
                run_id,
                idle,
                if may_settle { PENDING } else { KEPT },
                tx.now_ms() as i64
            ],
        )
        .map(drop)
        .map_err(err)
}

fn newest<'a>(runs: impl Iterator<Item = &'a Value>) -> Option<String> {
    runs.max_by_key(|run| run["ordinal"].as_u64())
        .and_then(|run| run["id"].as_str())
        .map(str::to_owned)
}

/// Whether a wake newer than `version` replaces one that is `lasting`, or any when it is not.
fn newer_wake(
    conn: &Connection,
    thread_id: &str,
    task_id: i64,
    version: &Version,
    lasting: Option<&str>,
) -> StoreResult<bool> {
    conn.prepare_cached(
        "SELECT 1 FROM orbit_task_wake_deliveries WHERE thread_id = ?1 AND task_id = ?2
         AND (sequence, updated_at, is_terminal) > (?3, ?4, ?5)
         AND (?6 IS NULL OR lasting = ?6 OR is_terminal)",
    )
    .and_then(|mut stmt| {
        stmt.exists(params![
            thread_id,
            task_id,
            version.sequence,
            version.updated_at,
            version.is_terminal,
            lasting
        ])
    })
    .map_err(err)
}

/// A steer keeps its message id through promotion and recovery. The run it joins
/// may also carry wakes of other tasks, so only check the message being delivered.
pub(crate) fn stale_wake(tx: &Tx<'_>, thread_id: &str, message_id: &str) -> StoreResult<bool> {
    let conn = tx.sql();
    let wake = conn
        .prepare_cached(
            "SELECT task_id, sequence, updated_at, is_terminal, revoked, lasting
             FROM orbit_task_wake_deliveries WHERE thread_id = ?1 AND wake_id = ?2",
        )
        .and_then(|mut stmt| {
            stmt.query_row([thread_id, message_id], |row| {
                let version = Version {
                    sequence: row.get(1)?,
                    updated_at: row.get(2)?,
                    is_terminal: row.get(3)?,
                };
                let lasting = row.get::<_, Option<String>>(5)?;
                Ok((row.get(0)?, version, row.get::<_, bool>(4)?, lasting))
            })
        })
        .optional()
        .map_err(err)?;
    let Some((task_id, version, revoked, lasting)) = wake else {
        return Ok(false);
    };
    if revoked || newer_wake(conn, thread_id, task_id, &version, lasting.as_deref())? {
        return Ok(true);
    }
    let Some((stored, true)) = record(conn, thread_id, task_id)? else {
        return Ok(false);
    };
    Ok(version < stored && !(stored.is_terminal && version.is_terminal))
}

/// An edit turns the message into user work. Keep the event and version for retries
/// and ordering, but it no longer carries a wake or settles a task on completion.
pub(crate) fn detach_edited_wake(
    tx: &Tx<'_>,
    thread_id: &str,
    message_id: &str,
) -> StoreResult<bool> {
    let detached = tx
        .sql()
        .execute(
            "UPDATE orbit_task_wake_deliveries SET wake_id = NULL
             WHERE thread_id = ?1 AND wake_id = ?2",
            [thread_id, message_id],
        )
        .map_err(err)?;
    // Older receipts lack wake_id, but their completions already recorded it.
    let kept = tx
        .sql()
        .execute(
            "UPDATE orbit_task_completions SET outcome = 'kept'
             WHERE thread_id = ?1 AND wake_id = ?2 AND outcome = 'pending'",
            [thread_id, message_id],
        )
        .map_err(err)?;
    Ok(detached != 0 || kept != 0)
}

/// A skipped steer cannot settle its target. A follow-up already carrying the
/// same message has its own run and must make its own settlement decision.
pub(crate) fn skip_stale_steer(
    tx: &Tx<'_>,
    thread_id: &str,
    run_id: &str,
    message_id: &str,
) -> StoreResult<bool> {
    if !stale_wake(tx, thread_id, message_id)? {
        return Ok(false);
    }
    tx.sql()
        .execute(
            "UPDATE orbit_task_completions SET outcome = 'kept'
             WHERE thread_id = ?1 AND run_id = ?2 AND wake_id = ?3 AND outcome = 'pending'",
            [thread_id, run_id, message_id],
        )
        .map_err(err)?;
    Ok(true)
}

fn cancel_stale_wakes(tx: &mut Tx<'_>, thread_id: &str, task_id: i64) -> StoreResult<()> {
    // A provider can hold an earlier steer in its lane. Retire only unclaimed
    // effects here. The worker checks claimed effects just before delivery.
    let pending = tx
        .sql()
        .prepare_cached(
            "SELECT e.id, e.payload ->> '$.runId', w.wake_id
             FROM effect_outbox e JOIN orbit_task_wake_deliveries w
               ON w.thread_id = e.thread_id AND w.wake_id = e.payload ->> '$.messageId'
             WHERE e.thread_id = ?1 AND e.effect_type = 'provider-turn.steer'
               AND e.status = 'pending' AND w.task_id = ?2",
        )
        .map_err(err)?
        .query_map(params![thread_id, task_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(err)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(err)?;
    for (id, run, message) in pending {
        if skip_stale_steer(tx, thread_id, &run, &message)? {
            tx.sql()
                .execute(
                    "UPDATE effect_outbox SET status = 'cancelled', completed_at = ?2,
                       updated_at = ?2 WHERE id = ?1 AND status = 'pending'",
                    params![id, tx.now()],
                )
                .map_err(err)?;
        }
    }

    let mut stmt = tx
        .sql()
        .prepare_cached(
            "SELECT r.id, w.wake_id FROM entities r JOIN orbit_task_wake_deliveries w
               ON w.thread_id = r.thread_id AND w.wake_id = r.body ->> '$.userMessageId'
             WHERE r.thread_id = ?1 AND r.kind = 'runs' AND r.body ->> '$.status' = 'queued'
               AND w.task_id = ?2",
        )
        .map_err(err)?;
    let runs = stmt
        .query_map(params![thread_id, task_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(err)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(err)?;
    drop(stmt);
    for (id, message_id) in runs {
        if stale_wake(tx, thread_id, &message_id)? {
            finish_run(tx, thread_id, &id, "cancelled", None)?;
        }
    }
    Ok(())
}

/// Record delivery once, including for a steer. Reusing the message on another run
/// only moves its pending completion. The delivery keeps its original run for settlement.
pub(crate) fn bind_wake(
    tx: &mut Tx<'_>,
    thread_id: &str,
    wake: Option<&Wake>,
    wake_id: &str,
    run_id: &str,
) -> StoreResult<()> {
    let Some(wake) = wake else {
        return rebind_wake_run(tx.sql(), thread_id, wake_id, run_id);
    };
    let version = &wake.version;
    tx.sql()
        .execute(
            "INSERT INTO orbit_task_wake_deliveries
               (thread_id, event_key, run_id, wake_id, task_id, sequence, updated_at, is_terminal,
                lasting)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                thread_id,
                wake.event_key,
                run_id,
                wake_id,
                wake.task_id,
                version.sequence,
                version.updated_at,
                version.is_terminal,
                wake.lasting
            ],
        )
        .map_err(err)?;
    cancel_stale_wakes(tx, thread_id, wake.task_id)?;
    // The command and message ids can differ. Bind by the event on first delivery,
    // then follow the actual message id through the steer outbox and any rebind.
    tx.sql()
        .execute(
            "UPDATE orbit_task_completions SET wake_id = ?4, run_id = ?5
             WHERE thread_id = ?1 AND task_id = ?2 AND event_key = ?3 AND wake_id IS NOT NULL",
            params![thread_id, wake.task_id, wake.event_key, wake_id, run_id],
        )
        .map(drop)
        .map_err(err)
}

/// Moves a pending completion bound to `wake_id` onto the run that now carries its wake
/// (a declined steer's follow-up run, or the active run a queued wake was promoted into).
fn rebind_wake_run(
    conn: &Connection,
    thread_id: &str,
    wake_id: &str,
    run_id: &str,
) -> StoreResult<()> {
    conn.execute(
        "UPDATE orbit_task_completions SET run_id = ?3
         WHERE thread_id = ?1 AND wake_id = ?2 AND outcome = ?4",
        params![thread_id, wake_id, run_id, PENDING],
    )
    .map(drop)
    .map_err(err)
}

fn has_unsettled_steer(conn: &Connection, thread_id: &str, wake_id: &str) -> StoreResult<bool> {
    conn.prepare_cached(
        "SELECT 1 FROM effect_outbox
         WHERE thread_id = ?1
           AND effect_type = 'provider-turn.steer'
           AND status IN ('pending', 'running')
           AND json_extract(payload, '$.messageId') = ?2
         LIMIT 1",
    )
    .and_then(|mut stmt| stmt.exists(params![thread_id, wake_id]))
    .map_err(err)
}

/// A promotion cancels a queued run and moves its wake in the same write. Check the
/// final binding after all appends and steer effects, including during startup recovery.
pub(crate) fn reconcile_failed_targets(
    conn: &Connection,
    thread_id: Option<&str>,
) -> StoreResult<()> {
    conn.prepare_cached(
        "UPDATE orbit_task_completions AS c SET outcome = 'kept'
         WHERE c.outcome = 'pending' AND c.idle = 0 AND (?1 IS NULL OR c.thread_id = ?1)
           AND EXISTS (
             SELECT 1 FROM entities r WHERE r.thread_id = c.thread_id AND r.kind = 'runs'
               AND r.id = c.run_id AND r.body ->> '$.status' IN ('cancelled', 'failed', 'interrupted'))
           AND NOT EXISTS (
             SELECT 1 FROM effect_outbox e WHERE e.thread_id = c.thread_id
               AND e.effect_type = 'provider-turn.steer' AND e.status IN ('pending', 'running')
               AND e.payload ->> '$.messageId' = c.wake_id)",
    )
    .and_then(|mut stmt| stmt.execute([thread_id]))
    .map(drop)
    .map_err(err)
}

/// A watcher saw a permanent refusal. A new target or a steer still in flight
/// needs another look before the watcher can give up.
pub(crate) fn keep_completion(
    tx: &Tx<'_>,
    completion: &OrbitCompletion,
    run_id: &str,
) -> StoreResult<bool> {
    let (target, steering) = settle_state(tx.sql(), completion)?;
    let Some(OrbitSettleTarget::AfterRun(target)) = target else {
        return Ok(true);
    };
    if steering || target != run_id {
        return Ok(false);
    }
    let run = tx.entity(&completion.thread_id, "runs", run_id)?;
    if !run.is_some_and(|run| {
        matches!(
            run["status"].as_str(),
            Some("completed" | "cancelled" | "failed" | "interrupted")
        )
    }) {
        return Ok(false);
    }
    end_completion(tx.sql(), completion, KEPT)?;
    Ok(true)
}

/// `thread.auto-settle` for a finished task chain ([`COMPLETION`]). It settles at most once, and
/// only while the thread may still settle by itself and the user did not take it up again.
pub(crate) fn settle_completion(tx: &mut Tx<'_>, command: Value) -> Outcome {
    let thread_id = command["threadId"].as_str().unwrap_or_default();
    let completion = OrbitCompletion {
        thread_id: thread_id.to_owned(),
        task_id: command[COMPLETION]["taskId"].as_i64().unwrap_or_default(),
        event_key: command[COMPLETION]["eventKey"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
    };
    let Some(row) = completion_row(tx.sql(), &completion)?.filter(|row| row.outcome == PENDING)
    else {
        return Ok(vec![]);
    };
    if let Some(wake_id) = row.wake_id.as_deref()
        && has_unsettled_steer(tx.sql(), &completion.thread_id, wake_id)?
    {
        return reject(format!(
            "Orbit wake steer for thread {} is still in flight.",
            completion.thread_id
        ));
    }
    let thread = live_thread(tx, &completion.thread_id)?;
    let taken_up = thread["unsettledAt"]
        .as_str()
        .and_then(crate::time::millis_from_iso)
        .is_some_and(|at| at >= row.created_ms);
    let moved_on =
        row.idle && newest(tx.entities(&completion.thread_id, "runs")?.iter()) != row.run_id;
    if taken_up || moved_on || automatic_settle_refusal(tx.sql(), &thread)?.is_some() {
        end_completion(tx.sql(), &completion, KEPT)?;
        return Ok(vec![]);
    }
    if row.idle && crate::is_settled(&thread) {
        end_completion(tx.sql(), &completion, IDLE_SETTLED)?;
        return Ok(vec![]);
    }
    let effects = settle(tx, command)?;
    let outcome = if row.idle { IDLE_SETTLED } else { SETTLED };
    end_completion(tx.sql(), &completion, outcome)?;
    Ok(effects)
}

fn end_completion(
    conn: &Connection,
    completion: &OrbitCompletion,
    outcome: &str,
) -> StoreResult<()> {
    conn.execute(
        "UPDATE orbit_task_completions SET outcome = ?4
         WHERE thread_id = ?1 AND task_id = ?2 AND event_key = ?3",
        params![
            completion.thread_id,
            completion.task_id,
            completion.event_key,
            outcome
        ],
    )
    .map(drop)
    .map_err(err)
}

/// How a live thread stands to `sync` after it was applied.
pub(crate) fn synced(
    conn: &Connection,
    thread_id: &str,
    sync: &OrbitTaskSync,
) -> StoreResult<OrbitTasksSynced> {
    let superseded = sync.is_superseded(conn, thread_id)?;
    let settles = match &sync.completes {
        Some(end) => {
            let completion = OrbitCompletion {
                thread_id: thread_id.to_owned(),
                task_id: sync.task_id,
                event_key: end.event_key.clone(),
            };
            completion_row(conn, &completion)?.is_some_and(|row| row.outcome == PENDING)
        }
        None => false,
    };
    Ok(OrbitTasksSynced {
        superseded,
        settles,
    })
}

/// What a completion waits for, or `None` when it is over or its wake was not admitted yet.
pub(crate) fn settle_target(
    conn: &Connection,
    completion: &OrbitCompletion,
) -> StoreResult<Option<OrbitSettleTarget>> {
    Ok(settle_state(conn, completion)?.0)
}

/// The run the wake of `completion` first started or steered into, before any rebind.
pub(crate) fn wake_origin_run(
    conn: &Connection,
    completion: &OrbitCompletion,
) -> StoreResult<Option<String>> {
    conn.query_row(
        "SELECT run_id FROM orbit_task_wake_deliveries
         WHERE thread_id = ?1 AND event_key = ?2",
        params![completion.thread_id, completion.event_key],
        |row| row.get(0),
    )
    .optional()
    .map_err(err)
}

/// Current settle target and whether its wake still has an unsettled steer outbox row.
pub(crate) fn settle_state(
    conn: &Connection,
    completion: &OrbitCompletion,
) -> StoreResult<(Option<OrbitSettleTarget>, bool)> {
    let Some(row) = completion_row(conn, completion)?.filter(|row| row.outcome == PENDING) else {
        return Ok((None, false));
    };
    let steer_pending = match row.wake_id.as_deref() {
        Some(wake_id) => has_unsettled_steer(conn, &completion.thread_id, wake_id)?,
        None => false,
    };
    let target = if row.idle {
        Some(OrbitSettleTarget::Now)
    } else {
        row.run_id.map(OrbitSettleTarget::AfterRun)
    };
    Ok((target, steer_pending))
}
