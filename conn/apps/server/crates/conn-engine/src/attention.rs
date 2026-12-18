//! What a thread's shell row asks of the user (approval, input, a failed or finished turn),
//! and the eligibility rule shared with `thread_push.rs`. The Station event stream
//! (`conn-server`'s `orbit_events`) reads [`shell_need`]; thread title pushes read
//! [`eligible`]; outbox and attempt ids use [`ulid`].
//!
//! Attention push (the `attention_outbox` writer and its drain to the Gateway) was removed in
//! plan 227, phase 2D-3. [`SCHEMA`] stays as it was, so the migration of every store is
//! unchanged and the rows an older release left in `attention_outbox` and `attention_sent`
//! stay byte for byte. Nothing reads, sends, or deletes them.
//!
//! The rules follow the desktop's notifications (`ThreadNotificationCoordinator.logic.ts`):
//!
//! - `approval`: a pending request that is not `user_input` or `auth_refresh`.
//! - `input`: a pending `user_input` request, or a pending secret (the shell shows it as a
//!   blocking `user_input`).
//! - `turn_failed`: the latest run failed.
//! - `turn_finished`: the latest run completed and nothing is pending, unless a Monitor holds
//!   a background wake's completion (`monitorHoldsWakeCompletion`).
//! - Only listed top-level threads are eligible: not a subagent, a delegated task or a side
//!   chat; not archived or deleted.

use conn_contract::attention::ConnAttentionKind;
use serde_json::Value;

/// The tables of the removed attention push. Kept unchanged: an existing store keeps its
/// rows, and a new store gets the same schema as before.
pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS attention_outbox (
  id              INTEGER PRIMARY KEY,
  event_id        TEXT NOT NULL UNIQUE,
  type            TEXT NOT NULL,
  kind            TEXT,
  thread_id       TEXT NOT NULL,
  request_id      TEXT,
  occurred_at     TEXT NOT NULL,
  thread_title    TEXT,
  created_ms      INTEGER NOT NULL,
  next_attempt_ms INTEGER NOT NULL,
  attempts        INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS attention_outbox_due ON attention_outbox(next_attempt_ms);
CREATE TABLE IF NOT EXISTS attention_sent (
  thread_id  TEXT NOT NULL,
  key        TEXT NOT NULL,
  request_id TEXT,
  sent_ms    INTEGER NOT NULL,
  cleared    INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (thread_id, key)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS attention_sent_age ON attention_sent(sent_ms);
";

/// What a shell row asks of the user now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Need {
    pub kind: ConnAttentionKind,
    pub request_id: Option<String>,
    /// The request or run this is about.
    pub subject: String,
}

fn text<'a>(row: &'a Value, field: &str) -> Option<&'a str> {
    row.get(field).and_then(Value::as_str)
}

/// What the shell row asks of the user, if anything.
pub(crate) fn need(shell: &Value) -> Option<Need> {
    let request = shell.get("pendingRuntimeRequest").filter(|r| r.is_object());
    if let Some(request) = request {
        let kind = match text(request, "kind") {
            Some("user_input") => ConnAttentionKind::Input,
            Some("auth_refresh") | None => return None,
            Some(_) => ConnAttentionKind::Approval,
        };
        let id = text(request, "id")?.to_owned();
        return Some(Need {
            kind,
            request_id: Some(id.clone()),
            subject: id,
        });
    }
    let run_id = text(shell, "latestRunId")?.to_owned();
    let kind = match text(shell, "status") {
        Some("failed") => ConnAttentionKind::TurnFailed,
        Some("completed") if !monitor_holds_wake_completion(shell) => {
            ConnAttentionKind::TurnFinished
        }
        _ => return None,
    };
    Some(Need {
        kind,
        request_id: None,
        subject: run_id,
    })
}

/// What a thread's shell row asks of the user now, for readers outside the engine (the
/// sidecar event stream, `conn-server`'s `orbit_events`): the kind, the pending request, and
/// the request or run it is about.
pub fn shell_need(shell: &Value) -> Option<(ConnAttentionKind, Option<String>, String)> {
    need(shell).map(|n| (n.kind, n.request_id, n.subject))
}

/// `monitorHoldsWakeCompletion`: a background wake's run, while a Monitor (not a pull request
/// watch) still runs.
fn monitor_holds_wake_completion(shell: &Value) -> bool {
    shell["latestRunBackgroundWake"] == true
        && shell["pendingBackgroundTasks"]
            .as_array()
            .is_some_and(|tasks| {
                tasks.iter().any(|task| {
                    task["kind"] == "monitor"
                        && !text(task, "taskId").is_some_and(|id| {
                            id.starts_with(crate::background::PULL_REQUEST_WATCH_TASK_ID)
                        })
                })
            })
}

/// A listed top-level thread the user owns (`isDelegatedAppThread`, `isListedThreadLineage`),
/// not archived or deleted.
pub(crate) fn eligible(shell: &Value) -> bool {
    let lineage = &shell["lineage"];
    lineage["relationshipToParent"] != "subagent"
        && lineage["sideChat"] != true
        && !shell.get("delegatedFrom").is_some_and(|d| !d.is_null())
        && shell["archivedAt"].is_null()
        && shell["deletedAt"].is_null()
}

/// A ULID for `ms` milliseconds since the epoch: 48 bits of time, then 80 random bits from the
/// OS random source, in Crockford base32 (26 characters). Ids made later sort later.
pub(crate) fn ulid(ms: u64) -> String {
    let mut random = [0u8; 10];
    getrandom::fill(&mut random).expect("the OS random source is available");
    ulid_from(ms, random)
}

fn ulid_from(ms: u64, random: [u8; 10]) -> String {
    let mut bytes = [0u8; 16];
    bytes[6..].copy_from_slice(&random);
    ulid::Ulid::from_parts(ms, u128::from_be_bytes(bytes)).to_string()
}

#[cfg(test)]
#[path = "attention_tests.rs"]
mod tests;
