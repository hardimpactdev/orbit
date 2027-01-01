//! Command handlers. Each one reads what it needs, appends its events, and returns the side
//! effects to run after the commit. To support a new command, add one function to its family's
//! module and one line in [`handler`].

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::shell::{ACTIVE_RUN_STATUSES, LIVE_RUN_STATUSES};
use crate::store::{Draft, StoreResult, Tx};

mod acp_admission;
mod message;
mod organize;
mod preparation;
mod pull_requests;
mod queue;
mod request;
mod run;
mod settings;
mod stop;
mod thread;

pub(crate) use message::{
    admit_launch, is_native_maintenance, message_dispatch, queue_recovered_steer,
};
pub(crate) use organize::is_delegated_completion;
pub(crate) use organize::settle;
pub(crate) use pull_requests::{
    pull_request_watch_checks_reopen, pull_request_watch_sync, thread_pull_request_link,
};
pub(crate) use queue::{
    Held, cancel_buffered_notifications, hold_queue, hold_queued, is_voice_request,
    referenced_attachment_ids, release_unattended_holds, voice_turn, voice_turn_waits,
};
pub(crate) use request::{can_steer_active_wake, request_pending};
pub(crate) use run::{
    IdleWrite, RunEnd, failure, failure_holds_queue, finish_run, finish_run_as,
    latest_executed_run, next_runs_on_failed_provider, settle_provider_thread, start_next_queued,
};
pub(crate) use stop::{
    FORCE_STOP_REASON, interrupt_request, mark_stop_unresponsive, stop_thread_work,
    write_interrupt_result, write_provider_stop_reason,
};
pub use stop::{completed_without_result, provider_stop_reason_id};

use organize::{
    thread_active_reorder, thread_auto_settle_set, thread_mark_unread, thread_pin,
    thread_pin_reorder, thread_settle, thread_snooze, thread_tag_set, thread_unpin,
    thread_unsettle, thread_unsnooze,
};
use preparation::{prepared_run_fail, prepared_run_release};
use pull_requests::{
    thread_issue_link, thread_pull_request_link_sync, thread_pull_request_sync,
    thread_pull_request_unlink, thread_pull_request_watch,
};
use queue::{
    queue_resume, queued_message_promote_to_steer, queued_run_cancel, queued_run_edit,
    queued_run_reorder, queued_run_start,
};
use request::{runtime_request_respond, thread_user_input_dismiss};
use settings::{
    provider_session_detach, provider_switch, thread_interaction_mode_set,
    thread_model_selection_set, thread_runtime_mode_set,
};
use stop::{run_interrupt, stop_subagent, thread_stop};
use thread::{
    thread_archive, thread_create, thread_created_record, thread_delete, thread_metadata_update,
    thread_title_regeneration_complete, thread_unarchive, thread_visit,
};

/// Work that touches a provider. Runs after the command's events are committed. Stored as an
/// outbox row (`outbox.rs`); the tag is the row's `effect_type`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub(crate) enum Effect {
    /// Rolls a thread back to a checkpoint (`provider-thread.rollback`).
    #[serde(rename = "provider-thread.rollback")]
    Rollback(crate::rollback::RollbackRequest),
    /// Captures a run's checkpoint and finishes it (`checkpoint.capture`).
    #[serde(rename = "checkpoint.capture")]
    CaptureCheckpoint { thread_id: String, run_id: String },
    #[serde(rename = "provider-turn.start")]
    StartTurn { thread_id: String, run_id: String },
    /// Adds a message to a running turn. Falls back to the queue when the provider declines.
    #[serde(rename = "provider-turn.steer")]
    Steer {
        thread_id: String,
        run_id: String,
        message_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_selection: Option<Value>,
    },
    #[serde(rename = "provider-thread.rename")]
    RenameThread { thread_id: String, title: String },
    #[serde(rename = "provider-subagent.stop")]
    StopSubagent {
        thread_id: String,
        provider_session_id: String,
        provider_thread: Value,
        task_id: String,
    },
    #[serde(rename = "provider-turn.interrupt")]
    Interrupt { thread_id: String, run_id: String },
    /// Stop ended the run before the provider accepted its turn: the start still in flight is
    /// abandoned (upstream cancels `provider-turn.start`). Runs at once, outside the lane.
    #[serde(rename = "provider-turn.abandon-start")]
    AbandonStart { thread_id: String, run_id: String },
    /// Stop on a thread whose latest run settled while its background work still runs: the
    /// provider gets `interruptTurn` with `requestRuntimeRestart` for that settled turn.
    #[serde(rename = "provider-turn.stop-background-work")]
    StopBackgroundWork { thread_id: String, run_id: String },
    #[serde(rename = "runtime-request.respond")]
    Respond { thread_id: String, request: Value },
    /// Ends the provider session; a workspace move does this too. Its MCP credential is
    /// revoked when the process ends, and kept for the thread's next session while a shared
    /// process (Codex's `app-server`) still runs, as upstream does.
    #[serde(rename = "provider-session.detach")]
    CloseSession { thread_id: String },
    /// Ends every provider session of a deleted or settled thread, the ones a fresh run moved
    /// aside too.
    #[serde(rename = "provider-session.detach-thread")]
    CloseThreadSessions { thread_id: String },
    /// Sends a model selection to the thread's running provider turn
    /// (`provider-session.apply-model-selection`). The provider applies what it can live; the
    /// rest waits for the next turn.
    #[serde(rename = "provider-session.apply-model-selection")]
    ApplyModelSelection { thread_id: String, selection: Value },
    /// Its outbox row outlives a server update, so each field a later build adds takes
    /// `#[serde(default)]`: a row stored before the field existed still decodes.
    /// `ids`: HTML renders as (owner thread, id). `attachment_ids`: files a queued edit
    /// dropped, removed unless the thread still names them (upstream's `skipReferenced`).
    #[serde(rename = "attachment.cleanup")]
    CleanupAttachments {
        thread_id: String,
        #[serde(default)]
        ids: Vec<(String, String)>,
        #[serde(default)]
        attachment_ids: Vec<String>,
    },
    /// Tells the host a remote task of `thread_id` now owes its thread there a stop, so its
    /// follower runs again (upstream's `RemoteDelegation.start` stream of `subagent.updated`).
    #[serde(rename = "delegated-task.remote-changed")]
    RemoteTaskChanged { thread_id: String, task_id: String },
    /// Has the host disable the scheduled tasks bound to a settled thread. It runs beside the
    /// thread's other effects: a later enable waits for it ([`crate::Engine::schedules_disabled`]),
    /// and a session can take long to close.
    #[serde(rename = "thread.disable-schedules")]
    DisableSchedules { thread_id: String },
    /// Tells the host a thread was archived, deleted or settled (its terminals close).
    #[serde(rename = "thread.closed")]
    ThreadClosed {
        thread_id: String,
        #[serde(deserialize_with = "close_reason")]
        reason: crate::ThreadClose,
    },
    /// Asks the title generator; answers with `thread.title.regeneration.complete`.
    #[serde(rename = "thread-title.generate")]
    GenerateTitle {
        thread_id: String,
        request_id: String,
        regenerate: bool,
    },
}

/// A close's reason as an outbox row stores it. A row from before closes named their
/// settlement holds the bare `"settled"`.
fn close_reason<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<crate::ThreadClose, D::Error> {
    let reason = Value::deserialize(deserializer)?;
    if reason == "settled" {
        return Ok(crate::ThreadClose::SettledUnnamed);
    }
    serde_json::from_value(reason).map_err(serde::de::Error::custom)
}

pub(crate) enum CommandError {
    /// The client asked for something this state does not allow. A typed `Fail`.
    Rejected(String),
    /// A send to an archived thread: upstream `ThreadManagementThreadArchivedError`, with its message.
    ThreadArchived(String),
    /// The provider admission hook refused a selection ([`admit_selection`]). Never recorded.
    SelectionRefused(SelectionRefusal),
    /// The thread is in a voice call ([`admit_beside_call`]). Never recorded.
    InVoiceCall(String),
    /// The store failed. A defect.
    Store(String),
}

impl From<String> for CommandError {
    fn from(message: String) -> Self {
        Self::Store(message)
    }
}

pub(crate) fn reject<T>(message: impl Into<String>) -> Result<T, CommandError> {
    Err(CommandError::Rejected(message.into()))
}

/// Refuses what a person starts, or takes back, on a thread in a voice call: a new message, a
/// queued one sent now, an answer that goes out as a message, a rollback, another runtime or
/// interaction mode. The queue and every other
/// setting stay as they are. After the call, while the provider still completes what was said in it, a
/// message or an answer queues, and only what cannot wait in the queue is refused.
pub(crate) fn admit_beside_call(tx: &Tx<'_>, command: &Value) -> Result<(), CommandError> {
    let thread_id = command["threadId"].as_str().unwrap_or_default();
    // A turn the call started may outlive it. Until its run shows it, the queue waits as it is.
    if matches!(
        command["type"].as_str(),
        Some("queued-run.start" | "queue.resume")
    ) && !tx.voice_call_withholds(thread_id)
        && queue::voice_turn_waits(tx, thread_id)?
    {
        return Err(CommandError::InVoiceCall(
            "A spoken request is about to run on this thread. Try again after it ends.".into(),
        ));
    }
    let refused = match command["type"].as_str() {
        Some("queued-run.start" | "queue.resume" | "checkpoint.rollback") => {
            tx.voice_call_withholds(thread_id)
        }
        // The provider starts the call's turns itself, with the mode that the call began with.
        Some("thread.runtime-mode.set" | "thread.interaction-mode.set") => {
            tx.voice_call_may_start_turns(thread_id)
        }
        Some("message.dispatch") => tx.in_voice_call(thread_id) && !message::is_non_human(command),
        Some("runtime-request.respond") => {
            tx.in_voice_call(thread_id) && request::sends_message(tx, command)?
        }
        _ => false,
    };
    if refused {
        return Err(CommandError::InVoiceCall(
            "This thread is in a voice call. Try again after the call ends.".into(),
        ));
    }
    Ok(())
}

pub(crate) type Outcome = Result<Vec<Effect>, CommandError>;
pub(crate) type Handler = fn(&mut Tx<'_>, Value) -> Outcome;

pub(crate) fn handler(command_type: &str) -> Option<Handler> {
    Some(match command_type {
        "subagent.stop" => stop_subagent,
        "thread.create" => thread_create,
        "thread.created.record" => thread_created_record,
        "message.dispatch" => message_dispatch,
        "run.interrupt" => run_interrupt,
        "thread.stop" => thread_stop,
        "runtime-request.respond" => runtime_request_respond,
        "thread.archive" => thread_archive,
        "thread.unarchive" => thread_unarchive,
        "thread.delete" => thread_delete,
        "thread.visit" => thread_visit,
        "thread.metadata.update" => thread_metadata_update,
        "thread.runtime-mode.set" => thread_runtime_mode_set,
        "thread.interaction-mode.set" => thread_interaction_mode_set,
        "thread.model-selection.set" => thread_model_selection_set,
        "queued-run.start" => queued_run_start,
        "queued-run.cancel" => queued_run_cancel,
        "queued-run.reorder" => queued_run_reorder,
        "queued-run.edit" => queued_run_edit,
        "queue.resume" => queue_resume,
        "queued-message.promote-to-steer" => queued_message_promote_to_steer,
        "thread.settle" | "thread.auto-settle" => thread_settle,
        "thread.unsettle" => thread_unsettle,
        "thread.snooze" => thread_snooze,
        "thread.unsnooze" => thread_unsnooze,
        "thread.auto-settle.set" => thread_auto_settle_set,
        "thread.pin" => thread_pin,
        "thread.unpin" => thread_unpin,
        "thread.pin.reorder" => thread_pin_reorder,
        "thread.active.reorder" => thread_active_reorder,
        "thread.tag.set" => thread_tag_set,
        "thread.mark-unread" => thread_mark_unread,
        "thread.pull-request.link" => thread_pull_request_link,
        "thread.issue.link" | "thread.issue.unlink" => thread_issue_link,
        "thread.pull-request.unlink" => thread_pull_request_unlink,
        "thread.pull-request.watch" => thread_pull_request_watch,
        "thread.pull-request-link.sync" => thread_pull_request_link_sync,
        "thread.pull-request.sync" => thread_pull_request_sync,
        "thread.user-input.dismiss" => thread_user_input_dismiss,
        "provider-session.detach" => provider_session_detach,
        "provider.switch" => provider_switch,
        "thread.title.regeneration.complete" => thread_title_regeneration_complete,
        "delegated_task.request" => crate::families::delegated_task_request,
        "prepared-run.release" => prepared_run_release,
        "prepared-run.fail" => prepared_run_fail,
        "checkpoint.rollback" => crate::rollback::checkpoint_rollback,
        "thread.fork" => crate::fork::thread_fork,
        "thread.merge_back" => crate::merge_back::thread_merge_back,
        "delegated_task.wake-policy" => crate::families::wake_policy,
        "delegated_task.completion-delivery.acknowledge"
        | "delegated_task.completion-delivery.dispose" => crate::families::completion_delivery,
        _ => return None,
    })
}

/// Why a contract command this engine does not handle is refused. The client shows the text.
pub(crate) fn refusal(command_type: &str) -> &'static str {
    match command_type {
        "prepared-run.progress" | "prepared-run.retry" => {
            "Conn Server does not report or retry workspace preparation yet."
        }
        "thread.guest-share.close" | "thread.guest-message.dismiss" => {
            "Conn Server does not share threads with guests."
        }
        "notification.delivery.accept" => {
            "Conn Server does not deliver background notifications yet."
        }

        _ => "Conn Server does not support this command.",
    }
}

pub(super) fn decode<T: for<'de> Deserialize<'de>>(command: Value) -> Result<T, CommandError> {
    serde_json::from_value(command).or_else(|e| reject(format!("invalid command: {e}")))
}

/// Upstream's `ModelSelection` decodes legacy provider names and MCP's option map before storage.
pub(crate) fn normalize_model_selection(selection: &Value) -> Value {
    let mut out = selection.clone();
    if out["instanceId"].is_null() && out["provider"].is_string() {
        out["instanceId"] = out["provider"].clone();
    }
    if let Some(map) = out.as_object_mut() {
        map.remove("provider");
        if let Some(Value::Object(options)) = map.get("options") {
            let mut entries = Vec::new();
            for (id, value) in options {
                let id = id.trim();
                if id.is_empty() {
                    continue;
                }
                match value {
                    Value::String(s) if !s.trim().is_empty() => {
                        entries.push(json!({"id": id, "value": s.trim()}));
                    }
                    Value::Bool(_) => entries.push(json!({"id": id, "value": value})),
                    _ => {}
                }
            }
            map.insert("options".into(), Value::Array(entries));
        }
    }
    out
}

/// `selection` with the mark of a thread that runs the session's own model
/// ([`conn_provider::SESSION_MODEL_OPTION`]), when `saved`, the thread's selection, has it and
/// both name the same model. No client knows the option, so a client's selection lacks it.
pub(crate) fn keep_session_model(saved: &Value, mut selection: Value) -> Value {
    if conn_provider::runs_session_model(saved)
        && !conn_provider::runs_session_model(&selection)
        && saved["instanceId"] == selection["instanceId"]
        && saved["model"] == selection["model"]
    {
        let mark = json!({"id": conn_provider::SESSION_MODEL_OPTION, "value": saved["model"]});
        match selection["options"].as_array_mut() {
            Some(options) => options.push(mark),
            None => selection["options"] = json!([mark]),
        }
    }
    selection
}

/// Whether `selection` leaves the model to the provider's session.
pub(crate) fn names_no_model(selection: &Value) -> bool {
    selection["model"] == SESSION_MODEL || conn_provider::runs_session_model(selection)
}

pub(crate) fn live_thread(tx: &Tx<'_>, thread_id: &str) -> Result<Value, CommandError> {
    match tx.thread(thread_id)? {
        Some(thread) => Ok(thread),
        None => reject(format!("Thread {thread_id} does not exist.")),
    }
}

/// Live: active or queued. Only live runs can still end.
pub(crate) fn is_live(run: &Value) -> bool {
    LIVE_RUN_STATUSES.contains(&run["status"].as_str().unwrap_or(""))
}

/// Active: the run that owns the provider now (`isActiveRun` in `CommandPolicy.ts`).
pub(crate) fn is_active(run: &Value) -> bool {
    ACTIVE_RUN_STATUSES.contains(&run["status"].as_str().unwrap_or(""))
}

pub(crate) fn active_run(tx: &Tx<'_>, thread_id: &str) -> StoreResult<Option<Value>> {
    tx.active_run(thread_id)
}

/// A thread Stop or settlement can outlive the native run and its interrupt request.
/// Its committed receipt still holds a late steer or quota continuation for that attempt.
pub(super) fn thread_stopped_after_run_start(
    tx: &Tx<'_>,
    thread: &str,
    run: &str,
) -> StoreResult<bool> {
    tx.sql().query_row(
        "SELECT EXISTS(SELECT 1 FROM receipts WHERE owner_kind='thread' AND owner_id=?1 AND error IS NULL
           AND command_type IN ('thread.stop', 'thread.settle', 'thread.auto-settle')
           AND sequence >= (SELECT COALESCE(a.first_seq,r.first_seq) FROM entities r LEFT JOIN entities a
              ON a.thread_id=r.thread_id AND a.kind='attempts' AND a.id=json_extract(r.body,'$.activeAttemptId')
              WHERE r.thread_id=?1 AND r.kind='runs' AND r.id=?2))",
        rusqlite::params![thread, run],
        |row| row.get(0),
    )
    .map_err(crate::store::err)
}

/// Queued runs in queue order: `queuePosition`, then ordinal. Position bookkeeping uses it.
pub(crate) fn queued_runs(tx: &Tx<'_>, thread_id: &str) -> StoreResult<Vec<Value>> {
    let mut runs: Vec<Value> = tx
        .entities_where(thread_id, "runs", "status", "queued")?
        .into_iter()
        .collect();
    runs.sort_by_key(|run| {
        let ordinal = run["ordinal"].as_u64().unwrap_or(0);
        (run["queuePosition"].as_u64().unwrap_or(ordinal), ordinal)
    });
    Ok(runs)
}

/// Queued runs in the order they start (`crate::queued_in_delivery_order`), as `conn_queue`
/// lists them.
pub(crate) fn queued_runs_in_delivery_order(
    tx: &Tx<'_>,
    thread_id: &str,
) -> StoreResult<Vec<Value>> {
    let runs = queued_runs(tx, thread_id)?;
    let mut completions = std::collections::HashSet::new();
    for run in &runs {
        if let Some(id) = run["userMessageId"].as_str()
            && tx
                .entity(thread_id, "messages", id)?
                .is_some_and(|m| !is_null(&m, "delegatedCompletion"))
        {
            completions.insert(id.to_owned());
        }
    }
    let ordered = crate::queued_in_delivery_order(runs.iter().collect(), |run| {
        run["userMessageId"]
            .as_str()
            .is_some_and(|id| completions.contains(id))
    });
    Ok(ordered.into_iter().cloned().collect())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ThreadOnly {
    thread_id: String,
}

/// Replaces fields of the thread record and records it as `event_type`.
pub(super) fn patch_thread(
    tx: &mut Tx<'_>,
    thread_id: &str,
    event_type: &'static str,
    bump_updated_at: bool,
    patch: impl FnOnce(&mut Value, &str),
) -> Result<(), CommandError> {
    patch_thread_for(tx, thread_id, event_type, bump_updated_at, None, patch)
}

/// [`patch_thread`] with the event filed under the command that wrote it.
pub(super) fn patch_thread_for(
    tx: &mut Tx<'_>,
    thread_id: &str,
    event_type: &'static str,
    bump_updated_at: bool,
    command_id: Option<&str>,
    patch: impl FnOnce(&mut Value, &str),
) -> Result<(), CommandError> {
    let mut thread = live_thread(tx, thread_id)?;
    let now = tx.now().to_owned();
    patch(&mut thread, &now);
    if bump_updated_at {
        thread["updatedAt"] = json!(now);
    }
    tx.append(
        Draft::new(thread_id, event_type, thread)
            .payload_instance()
            .command(command_id),
    )?;
    Ok(())
}

/// The thread record and the time of this write, for the field setters below.
pub(super) fn thread_patch(
    tx: &mut Tx<'_>,
    command: &Value,
    event_type: &'static str,
    patch: impl FnOnce(&mut Value, &str) -> Result<(), CommandError>,
) -> Outcome {
    let thread_id = command["threadId"].as_str().unwrap_or_default().to_owned();
    let mut thread = live_thread(tx, &thread_id)?;
    let now = tx.now().to_owned();
    patch(&mut thread, &now)?;
    // Upstream's `dispatchThreadMutation` records the event even when nothing changed (a re-pin keeps
    // `updatedAt`); a retry of the same command id is answered by its receipt instead.
    let cid = command["commandId"].as_str().map(str::to_owned);
    tx.append(
        Draft::new(&thread_id, event_type, thread)
            .command(cid.as_deref())
            .payload_instance(),
    )?;
    Ok(vec![])
}

/// Upstream's `dispatchThreadMutation` refuses settle, unsettle, snooze, unsnooze, auto-settle,
/// pin, unpin and both reorders on an archived thread before any other check of its own.
pub(super) fn refuse_archived(tx: &Tx<'_>, command: &Value) -> Result<(), CommandError> {
    let thread_id = command["threadId"].as_str().unwrap_or_default();
    if is_null(&live_thread(tx, thread_id)?, "archivedAt") {
        Ok(())
    } else {
        reject(format!("Thread {thread_id} is archived."))
    }
}

pub(super) fn is_null(thread: &Value, field: &str) -> bool {
    thread.get(field).is_none_or(Value::is_null)
}

/// Codex's reasoning effort option, as its model descriptors name it
/// (`mapCodexModelCapabilities`).
const CODEX_EFFORT: &str = "reasoningEffort";

/// Codex's Cyber Access option, as its model descriptors name it.
const CODEX_CYBER_ACCESS: &str = "cyberAccessProgram";

/// The longest provider refusal reason, in UTF-8 bytes: the public refusal contract's bound.
pub(crate) const MAX_SELECTION_REFUSAL_BYTES: usize = 512;

/// The longest model or instance name a selection refusal repeats, in characters.
const MAX_REFUSAL_NAME_CHARS: usize = 96;

/// Which part of a selection the provider admission hook refused. The public dispatch and
/// launch name it in their error's `cause` ([`crate::SELECTION_REFUSED_ERROR`]), so `/mcp` can
/// mark a task's refusal without checking the selection itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionRefusalKind {
    /// The instance does not list the model, or its family is unavailable there.
    Model,
    /// The model does not offer the requested reasoning effort.
    Effort,
    /// The model does not offer another option or its value.
    Option,
}

impl SelectionRefusalKind {
    /// The kind's name in an error's `cause.refusal`.
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Effort => "effort",
            Self::Option => "option",
        }
    }

    /// The kind a `cause.refusal` names, if any.
    pub fn from_tag(tag: &str) -> Option<Self> {
        [Self::Model, Self::Effort, Self::Option]
            .into_iter()
            .find(|kind| kind.tag() == tag)
    }
}

/// One refusal of the provider admission hook: its kind and its bounded, one-line text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SelectionRefusal {
    pub(crate) kind: SelectionRefusalKind,
    pub(crate) message: String,
}

impl SelectionRefusal {
    pub(crate) fn new(kind: SelectionRefusalKind, text: &str) -> Self {
        Self {
            kind,
            message: selection_refusal(text),
        }
    }
}

/// Whether `command` can carry a model selection that [`admit_selection`] checks. The engine
/// reads the provider listing only for these.
pub(crate) fn names_selection(command: &Value) -> bool {
    matches!(
        command["type"].as_str(),
        Some(
            "thread.create"
                | "provider.switch"
                | "thread.model-selection.set"
                | "message.dispatch"
                | "delegated_task.request"
        )
    )
}

/// The provider admission hook (Phase 2E-4): every selection a command would start work with,
/// or save as the thread's next one, is checked against `listing` (`ServerConfig.providers`,
/// what `orchestrator_capabilities` reads) before its handler writes anything. It runs after
/// the receipt check, so an accepted command replays its recorded result whatever the
/// listing says now.
///
/// The selections it checks: a `thread.create`'s own and its first message's; the target of
/// `provider.switch` and `thread.model-selection.set` (with a session or without); a delegated
/// task's, its child being a fresh thread although it may take its parent's selection; a
/// message's own selection; and, for a message that names none, the saved selection of a
/// thread that has no run yet (its first run).
///
/// A thread that has run keeps its model although the listing lost it: a selection that names
/// the thread's own instance and model passes while that model is not listed. A Claude mode or
/// a Codex Cyber Access program that the listing does not offer passes only where the thread
/// already has it.
///
/// A refusal is not recorded, so the same command ID may be retried once the selection or the
/// listing changes. It names the instance, the model, the refused value and the allowed
/// choices, never the message text.
pub(crate) fn admit_selection(
    tx: &Tx<'_>,
    command: &Value,
    listing: &[Value],
) -> Result<(), CommandError> {
    for selection in selections_to_admit(tx, command)? {
        let own = ran_selection(tx, command)?.filter(|own| {
            own["instanceId"] == selection["instanceId"] && own["model"] == selection["model"]
        });
        check_choice(listing, &selection, own.as_ref()).map_err(CommandError::SelectionRefused)?;
    }
    Ok(())
}

/// The saved selection of `command`'s thread, when that thread has run.
fn ran_selection(tx: &Tx<'_>, command: &Value) -> StoreResult<Option<Value>> {
    let Some(thread_id) = command["threadId"].as_str() else {
        return Ok(None);
    };
    let Some(thread) = tx.thread(thread_id)? else {
        return Ok(None);
    };
    Ok(has_run(tx, thread_id)?.then(|| normalize_model_selection(&thread["modelSelection"])))
}

/// Whether the thread ever had a run. The retention sweep deletes a quiet thread's runs and
/// keeps the highest ordinal, so a missing row does not mean a first run.
fn has_run(tx: &Tx<'_>, thread_id: &str) -> StoreResult<bool> {
    Ok(tx.next_run_ordinal(thread_id)? > 1)
}

/// The one selection that names no model: Antigravity runs the session's own.
pub(crate) const SESSION_MODEL: &str = acp_admission::ANTIGRAVITY_DEFAULT_MODEL;

/// The normalized selections [`admit_selection`] checks for `command`.
fn selections_to_admit(tx: &Tx<'_>, command: &Value) -> StoreResult<Vec<Value>> {
    let given = |value: &Value| value.is_object().then(|| normalize_model_selection(value));
    Ok(match command["type"].as_str().unwrap_or_default() {
        "thread.create" => [
            given(&command["modelSelection"]),
            given(&command["initialMessage"]["modelSelection"]),
        ]
        .into_iter()
        .flatten()
        .collect(),
        "provider.switch" | "thread.model-selection.set" | "delegated_task.request" => {
            given(&command["modelSelection"]).into_iter().collect()
        }
        "message.dispatch" => {
            let Some(thread_id) = command["threadId"].as_str() else {
                return Ok(vec![]);
            };
            let Some(thread) = tx.thread(thread_id)? else {
                // The handler refuses a message to a thread that does not exist.
                return Ok(vec![]);
            };
            match given(&command["modelSelection"]) {
                Some(mut selection) => {
                    // A message's selection without an instance runs on the thread's.
                    if !selection["instanceId"].is_string() {
                        selection["instanceId"] = thread["modelSelection"]["instanceId"].clone();
                    }
                    vec![selection]
                }
                None if !has_run(tx, thread_id)? => {
                    given(&thread["modelSelection"]).into_iter().collect()
                }
                None => vec![],
            }
        }
        _ => vec![],
    })
}

/// Checks one normalized selection against the listing, by its instance's driver: the instance
/// must list the model ([`check_listed_model`]). Codex: an explicit `reasoningEffort` must be one
/// the selected model lists now. An omitted or blank effort leaves the model's default. An
/// instance that is not listed or not enabled there, or a model with no effort choices, is left
/// to the dispatch admission (`provider_instance_enabled`) and the provider, as before.
pub(crate) fn check_selection(
    listing: &[Value],
    selection: &Value,
) -> Result<(), SelectionRefusal> {
    check_choice(listing, selection, None)
}

/// [`check_selection`]; `own` is the saved selection of a thread that ran the same model.
fn check_choice(
    listing: &[Value],
    selection: &Value,
    own: Option<&Value>,
) -> Result<(), SelectionRefusal> {
    let (Some(instance), Some(model)) = (
        selection["instanceId"].as_str(),
        selection["model"].as_str(),
    ) else {
        return Ok(());
    };
    let Some(entry) = listing
        .iter()
        .find(|p| p["instanceId"] == instance && p["enabled"] != false)
    else {
        return Ok(());
    };
    // The thread's own model, which left the list.
    let gone = own.is_some() && !models(entry).iter().any(|m| m["slug"] == model);
    match entry["driver"].as_str() {
        Some("codex") => {
            if !gone {
                check_listed_model(entry, "Codex", instance, model)?;
                check_codex_selection(entry, instance, model, selection)?;
            }
            check_cyber_access(entry, instance, model, selection, own)
        }
        Some("claudeAgent") => {
            if !gone {
                check_listed_model(entry, "Claude", instance, model)?;
            }
            crate::claude_admission::check(entry, instance, model, selection, own)
        }
        Some(acp_admission::GROK | acp_admission::ANTIGRAVITY) if gone => Ok(()),
        Some(acp_admission::GROK | acp_admission::ANTIGRAVITY) => {
            acp_admission::check_acp_selection(entry, instance, model, selection)
        }
        _ => Ok(()),
    }
}

/// The entry's models: the CLI's report, the Hub's and the settings' own.
fn models(entry: &Value) -> &[Value] {
    entry["models"].as_array().map_or(&[], Vec::as_slice)
}

/// Follows a refusal of something only the CLI's report could name.
pub(crate) const NOT_DISCOVERED: &str =
    " Conn has not read this instance's models from its CLI. Try again once the provider is ready.";

/// Whether the entry holds the CLI's own report. A pending or failed probe leaves only what
/// the Hub and the settings name.
pub(crate) fn is_discovered(entry: &Value) -> bool {
    entry.get("status").is_none_or(|status| status == "ready") && !models(entry).is_empty()
}

/// The listed model `model` names: its exact slug first, else a model that advertises it in
/// `aliases` (any case), as MCP's `create_threads::advertised_model` resolves it.
pub(crate) fn listed_model<'a>(models: &'a [Value], model: &str) -> Option<&'a Value> {
    models.iter().find(|m| m["slug"] == model).or_else(|| {
        models.iter().find(|m| {
            m["aliases"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|alias| alias.eq_ignore_ascii_case(model))
        })
    })
}

/// Refuses a model the instance does not list: the CLI does not report it, the Hub does not
/// name it, and the settings do not add it. Before the CLI has reported, the refusal says so:
/// the model may be one only the CLI knows.
fn check_listed_model(
    entry: &Value,
    provider: &str,
    instance: &str,
    model: &str,
) -> Result<(), SelectionRefusal> {
    let models = models(entry);
    if model.trim().is_empty() || listed_model(models, model).is_some() {
        return Ok(());
    }
    let mut text = format!(
        "Model {} is not listed on {provider} instance {}.",
        refusal_name(model),
        refusal_name(instance),
    );
    if !is_discovered(entry) {
        text.push_str(NOT_DISCOVERED);
    }
    let slugs: Vec<String> = models
        .iter()
        .filter_map(|m| m["slug"].as_str())
        .map(refusal_name)
        .collect();
    if !slugs.is_empty() {
        text.push_str(&format!(" Choose one of: {}.", slugs.join(", ")));
    }
    Err(SelectionRefusal::new(SelectionRefusalKind::Model, &text))
}

/// Refuses a `cyberAccessProgram` the model does not offer, unless the thread's `own` selection
/// has it.
fn check_cyber_access(
    entry: &Value,
    instance: &str,
    model: &str,
    selection: &Value,
    own: Option<&Value>,
) -> Result<(), SelectionRefusal> {
    let program = |selection: &Value| {
        let options = selection["options"].as_array()?;
        let option = options.iter().find(|o| o["id"] == CODEX_CYBER_ACCESS)?;
        let program = option["value"].as_str()?.trim();
        (!program.is_empty()).then(|| program.to_owned())
    };
    let Some(requested) = program(selection) else {
        return Ok(());
    };
    let offers = |model: &Value| {
        let descriptors = model["capabilities"]["optionDescriptors"].as_array();
        let mut selects = descriptors
            .into_iter()
            .flatten()
            .filter(|d| d["id"] == CODEX_CYBER_ACCESS && d["type"] == "select");
        selects.any(|d| {
            let mut choices = d["options"].as_array().into_iter().flatten();
            choices.any(|c| c["id"] == requested.as_str())
        })
    };
    if listed_model(models(entry), model).is_some_and(offers)
        || own.and_then(program).as_ref() == Some(&requested)
    {
        return Ok(());
    }
    let mut text = format!(
        "Model {} on Codex instance {} does not support {CODEX_CYBER_ACCESS} \"{}\".",
        refusal_name(model),
        refusal_name(instance),
        refusal_name(&requested),
    );
    if !is_discovered(entry) {
        text.push_str(NOT_DISCOVERED);
    }
    Err(SelectionRefusal::new(SelectionRefusalKind::Option, &text))
}

fn check_codex_selection(
    entry: &Value,
    instance: &str,
    model: &str,
    selection: &Value,
) -> Result<(), SelectionRefusal> {
    let requested: Vec<&str> = selection["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|o| o["id"] == CODEX_EFFORT)
        .filter_map(|o| o["value"].as_str())
        .filter(|v| !v.trim().is_empty())
        .collect();
    if requested.is_empty() {
        return Ok(());
    }
    let choices = entry["models"]
        .as_array()
        .and_then(|models| listed_model(models, model))
        .and_then(|m| m["capabilities"]["optionDescriptors"].as_array())
        .and_then(|d| {
            d.iter()
                .find(|d| d["id"] == CODEX_EFFORT && d["type"] == "select")
        })
        .and_then(|d| d["options"].as_array())
        .filter(|choices| !choices.is_empty());
    let Some(choices) = choices else {
        return Ok(());
    };
    let allowed: Vec<&str> = choices.iter().filter_map(|c| c["id"].as_str()).collect();
    match requested.into_iter().find(|v| !allowed.contains(v)) {
        Some(rejected) => Err(SelectionRefusal::new(
            SelectionRefusalKind::Effort,
            &format!(
                "Model {} on Codex instance {} does not support {CODEX_EFFORT} \"{}\". Choose one of: {}.",
                refusal_name(model),
                refusal_name(instance),
                refusal_name(rejected),
                allowed
                    .iter()
                    .map(|choice| refusal_name(choice))
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
        )),
        None => Ok(()),
    }
}

/// A caller's or a listing's name as a refusal repeats it: one line, at most
/// [`MAX_REFUSAL_NAME_CHARS`] characters.
fn refusal_name(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                c
            }
        })
        .take(MAX_REFUSAL_NAME_CHARS)
        .collect();
    if name.chars().count() > MAX_REFUSAL_NAME_CHARS {
        out.push('…');
    }
    out
}

/// Bounds a refusal to [`MAX_SELECTION_REFUSAL_BYTES`], cut at a character boundary.
fn selection_refusal(text: &str) -> String {
    if text.len() <= MAX_SELECTION_REFUSAL_BYTES {
        return text.to_owned();
    }
    let mut end = MAX_SELECTION_REFUSAL_BYTES - '…'.len_utf8();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = text.get(..end).unwrap_or_default().to_owned();
    out.push('…');
    out
}
