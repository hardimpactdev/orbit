//! The open thread's shared state for the iPhone app: `conn-state`'s
//! [`OpenThreadState`] (goal, activity, pending request, unread) with the timeline cards that no
//! longer count as pending. Every rule lives in `conn-state`; this module only lowers its answer,
//! so the iPhone app and desktop read one projection.

use conn_state::sidebar_rows::{
    GoalFacts, OpenActivity, OpenGoalStatus, OpenRequestKind, OpenThreadState, OpenTimelineFacts,
    PendingRequestFacts, stale_timeline_requests,
};
use conn_state::thread_details::ThreadRecord;
#[cfg(test)]
use conn_state::{PendingSubagentRequest, ThreadShell};
use conn_state::{ShellState, ThreadState};

use crate::types::FfiConnectionStatus;

/// What the open thread shows, one fact each ([`OpenThreadState`]). A seen met goal keeps its
/// objective and [`FfiOpenGoalStatus::Complete`] while `unread` clears; a lost connection changes
/// only `activity`.
#[derive(
    Clone, Debug, Default, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize,
)]
pub struct FfiOpenThreadState {
    /// The thread's `/goal`, when it has one with an objective.
    pub goal: Option<FfiOpenGoal>,
    /// What the thread's run does.
    pub activity: FfiOpenActivity,
    /// What the thread, or a child of it, asks of the user.
    pub pending_request: Option<FfiOpenRequest>,
    /// The latest completion came after the last visit.
    pub unread: bool,
    /// Timeline request cards that no longer count as pending (a cached or recovering timeline
    /// the shell does not confirm). The app keeps what the user typed into them but does not
    /// offer them until the timeline catches up.
    pub stale_request_entry_ids: Vec<String>,
}

/// A `/goal` as the open thread shows it ([`GoalFacts`]).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct FfiOpenGoal {
    /// Trimmed, never empty.
    pub objective: String,
    pub status: FfiOpenGoalStatus,
    /// Claude's evaluated turns.
    pub checks: Option<i64>,
    /// Codex's counters.
    pub tokens_used: Option<i64>,
    pub token_budget: Option<i64>,
    pub time_used_seconds: Option<i64>,
}

/// A goal's state on the open thread ([`OpenGoalStatus`]).
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum, serde::Serialize, serde::Deserialize,
)]
pub enum FfiOpenGoalStatus {
    /// A run works toward the goal.
    Checking,
    /// Set, with no run working on it.
    Active,
    Paused,
    Blocked,
    UsageLimited,
    BudgetLimited,
    /// The goal's run failed.
    RunFailed,
    /// Met; it stays so once seen.
    Complete,
}

/// What the open thread's run does ([`OpenActivity`]).
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    uniffi::Enum,
    serde::Serialize,
    serde::Deserialize,
)]
pub enum FfiOpenActivity {
    /// The thread's environment is lost: every other fact is the last one seen.
    Disconnected,
    #[default]
    Idle,
    Working,
    /// Held by work the agent waits on, another thread, or the provider.
    Waiting,
    Failed,
}

/// What a request asks for.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum, serde::Serialize, serde::Deserialize,
)]
pub enum FfiOpenRequestKind {
    Approval,
    Question,
}

/// What the open thread asks of the user ([`PendingRequestFacts`]).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct FfiOpenRequest {
    pub kind: FfiOpenRequestKind,
    /// A subagent, side chat or delegated task asks; its own stream holds what.
    pub child: bool,
    /// The server's runtime request id, when known.
    pub request_id: Option<String>,
    /// The timeline entry with what the request asks, `None` until the timeline has it.
    pub entry_id: Option<String>,
    /// The open thread can show and answer it now.
    pub actionable: bool,
}

impl From<OpenGoalStatus> for FfiOpenGoalStatus {
    fn from(status: OpenGoalStatus) -> Self {
        match status {
            OpenGoalStatus::Checking => Self::Checking,
            OpenGoalStatus::Active => Self::Active,
            OpenGoalStatus::Paused => Self::Paused,
            OpenGoalStatus::Blocked => Self::Blocked,
            OpenGoalStatus::UsageLimited => Self::UsageLimited,
            OpenGoalStatus::BudgetLimited => Self::BudgetLimited,
            OpenGoalStatus::RunFailed => Self::RunFailed,
            OpenGoalStatus::Complete => Self::Complete,
        }
    }
}

impl From<OpenActivity> for FfiOpenActivity {
    fn from(activity: OpenActivity) -> Self {
        match activity {
            OpenActivity::Disconnected => Self::Disconnected,
            OpenActivity::Idle => Self::Idle,
            OpenActivity::Working => Self::Working,
            OpenActivity::Waiting => Self::Waiting,
            OpenActivity::Failed => Self::Failed,
        }
    }
}

impl From<&GoalFacts> for FfiOpenGoal {
    fn from(goal: &GoalFacts) -> Self {
        Self {
            objective: goal.objective.clone(),
            status: goal.status.into(),
            checks: goal.checks,
            tokens_used: goal.tokens_used,
            token_budget: goal.token_budget,
            time_used_seconds: goal.time_used_seconds,
        }
    }
}

impl From<&PendingRequestFacts> for FfiOpenRequest {
    fn from(request: &PendingRequestFacts) -> Self {
        Self {
            kind: match request.kind {
                OpenRequestKind::Approval => FfiOpenRequestKind::Approval,
                OpenRequestKind::Question => FfiOpenRequestKind::Question,
            },
            child: request.child,
            request_id: request.request_id.clone(),
            entry_id: request.entry_id.clone(),
            actionable: request.actionable(),
        }
    }
}

impl FfiOpenThreadState {
    fn new(state: &OpenThreadState, stale: Vec<String>) -> Self {
        Self {
            goal: state.goal.as_ref().map(FfiOpenGoal::from),
            activity: state.activity.into(),
            pending_request: state.pending_request.as_ref().map(FfiOpenRequest::from),
            unread: state.unread,
            stale_request_entry_ids: stale,
        }
    }

    /// The open thread `thread_id`'s state from its [`ThreadRecord`]: its row in `shell` when
    /// listed, else the record of its own `timeline`, whose retained goal (or explicit clear) a
    /// cached reopen keeps before the shell arrives. `connected` is the inbox's Disconnected rule
    /// ([`connection_lost`]).
    #[must_use]
    pub(crate) fn resolve(
        shell: &ShellState,
        timeline: Option<&ThreadState>,
        thread_id: &str,
        connected: bool,
    ) -> Self {
        let timeline = timeline.filter(|t| t.thread_id == thread_id && !t.deleted);
        let record = ThreadRecord::resolve(shell, timeline, thread_id);
        let child = shell.subagent_request(thread_id);
        let state = OpenThreadState::of_record(record, timeline, child, connected);
        let facts = timeline.map(OpenTimelineFacts::of);
        let stale = stale_timeline_requests(record.and_then(ThreadRecord::listed), facts.as_ref());
        Self::new(&state, stale)
    }

    /// The state from plain facts, as `conn-state`'s fixture states them.
    #[cfg(test)]
    pub(crate) fn project(
        shell: Option<&ThreadShell>,
        timeline: Option<&OpenTimelineFacts>,
        child: Option<PendingSubagentRequest>,
        connected: bool,
    ) -> Self {
        let state = OpenThreadState::project(shell, timeline, child, connected);
        Self::new(&state, stale_timeline_requests(shell, timeline))
    }
}

/// Whether a connection in `status` counts as lost: the row's and the open thread's
/// Disconnected rule. It failed, or a second reconnect attempt runs (a first one is a blip).
#[uniffi::export]
#[must_use]
pub fn connection_lost(status: &FfiConnectionStatus) -> bool {
    match status {
        FfiConnectionStatus::Failed { .. } => true,
        FfiConnectionStatus::Reconnecting { attempt } => *attempt >= 2,
        FfiConnectionStatus::Connecting | FfiConnectionStatus::Connected => false,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::types::{FfiRowStatus, build_shell_snapshot};

    /// The open-thread replay every client runs: `conn-state` and `conn-app` include the same file.
    pub(crate) const OPEN_THREAD_FIXTURE: &str =
        include_str!("../../conn-state/tests/fixtures/open_thread_transitions.json");

    /// `state` in the fixture's words.
    pub(crate) fn open_state_json(state: &FfiOpenThreadState) -> Value {
        json!({
            "goal": state.goal.as_ref().map(|goal| json!({
                "objective": goal.objective,
                "status": match goal.status {
                    FfiOpenGoalStatus::Checking => "checking",
                    FfiOpenGoalStatus::Active => "active",
                    FfiOpenGoalStatus::Paused => "paused",
                    FfiOpenGoalStatus::Blocked => "blocked",
                    FfiOpenGoalStatus::UsageLimited => "usage_limited",
                    FfiOpenGoalStatus::BudgetLimited => "budget_limited",
                    FfiOpenGoalStatus::RunFailed => "run_failed",
                    FfiOpenGoalStatus::Complete => "complete",
                },
            })),
            "activity": match state.activity {
                FfiOpenActivity::Disconnected => "disconnected",
                FfiOpenActivity::Idle => "idle",
                FfiOpenActivity::Working => "working",
                FfiOpenActivity::Waiting => "waiting",
                FfiOpenActivity::Failed => "failed",
            },
            "pendingRequest": state.pending_request.as_ref().map(|request| json!({
                "kind": match request.kind {
                    FfiOpenRequestKind::Approval => "approval",
                    FfiOpenRequestKind::Question => "question",
                },
                "child": request.child,
                "requestId": request.request_id,
                "entryId": request.entry_id,
            })),
            "unread": state.unread,
            "staleTimelineRequests": state.stale_request_entry_ids,
        })
    }

    /// The sidebar name of a row status, as the fixture writes `row_attention`.
    fn row_name(status: Option<FfiRowStatus>) -> Option<&'static str> {
        Some(match status? {
            FfiRowStatus::Done => "done",
            FfiRowStatus::Working => "working",
            FfiRowStatus::Waiting => "waiting",
            FfiRowStatus::Approval => "approval",
            FfiRowStatus::Question => "question",
            FfiRowStatus::Failed => "failed",
            FfiRowStatus::GoalChecking => "goal_checking",
            FfiRowStatus::GoalActive => "goal_active",
            FfiRowStatus::GoalPaused => "goal_paused",
            FfiRowStatus::GoalLimited => "goal_limited",
            FfiRowStatus::GoalMet => "goal_met",
            FfiRowStatus::GoalBlocked => "goal_blocked",
            FfiRowStatus::GoalRunFailed => "goal_run_failed",
        })
    }

    /// The fixture's thread row for `step`: the base with the step's patch.
    pub(crate) fn step_row(fixture: &Value, step: &Value) -> Option<Value> {
        step["shell"].as_object().map(|patch| {
            let mut row = fixture["base"].clone();
            for (key, field) in patch {
                row[key] = field.clone();
            }
            row
        })
    }

    /// A child of the fixture's thread asking `kind` (`approval`, `user_input`), or settled
    /// and asking nothing when `None`: a subagent for an approval, a side chat for a question.
    pub(crate) fn child_row(fixture: &Value, kind: Option<&str>) -> Value {
        let parent = fixture["base"]["id"].as_str().expect("base id");
        let mut child = fixture["base"].clone();
        child["id"] = json!(format!("{parent}-child"));
        child["title"] = json!("Asking child");
        child["lineage"] = if kind == Some("user_input") {
            json!({ "rootThreadId": parent, "parentThreadId": parent,
                    "relationshipToParent": null, "sideChat": true })
        } else {
            json!({ "rootThreadId": parent, "parentThreadId": parent,
                    "relationshipToParent": "subagent" })
        };
        if let Some(kind) = kind {
            child["status"] = json!("running");
            child["activeRunId"] = json!("run-child");
            child["pendingRuntimeRequest"] = json!({
                "id": "req-child",
                "kind": if kind == "approval" { "permission" } else { "user_input" },
                "createdAt": "2026-12-01T10:01:00.000Z", "blocking": true
            });
        }
        child
    }

    /// Every step of the shared fixture through conn-ffi: the step's row (and an asking child)
    /// go through the shell's reducer, so the child roll-up is the shell's own; the FFI state and
    /// the inbox row's status read what the fixture expects.
    #[test]
    fn open_thread_transitions_replay_the_shared_fixture_through_conn_ffi() {
        let fixture: Value = serde_json::from_str(OPEN_THREAD_FIXTURE).expect("fixture is JSON");
        let steps = fixture["steps"].as_array().expect("fixture has steps");
        assert!(steps.len() >= 20, "the fixture covers every phase");
        let parent = fixture["base"]["id"].as_str().expect("base id");
        let mut shell = ShellState::default();
        for (idx, step) in steps.iter().enumerate() {
            let name = step["name"].as_str().expect("step name");
            let mut threads = Vec::new();
            if let Some(row) = step_row(&fixture, step) {
                threads.push(row);
                if step["child"].is_string() {
                    threads.push(child_row(&fixture, step["child"].as_str()));
                }
            }
            shell.apply(
                conn_contract::from_json(json!({"kind": "snapshot", "snapshot": {
                    "schemaVersion": 1, "snapshotSequence": idx + 1, "projects": [],
                    "threads": threads, "archivedThreads": []
                }}))
                .unwrap_or_else(|error| panic!("{name}: shell does not decode: {error}")),
            );
            let row = shell.find_thread(parent);
            assert_eq!(
                row.is_some(),
                step["expect"]["listed"] == json!(true),
                "{name}"
            );
            let child = shell.subagent_request(parent);
            let timeline: Option<OpenTimelineFacts> = (!step["timeline"].is_null()).then(|| {
                serde_json::from_value(step["timeline"].clone())
                    .unwrap_or_else(|error| panic!("{name}: timeline does not decode: {error}"))
            });
            let connected = step["connected"].as_bool().expect("connected");
            let state = FfiOpenThreadState::project(row, timeline.as_ref(), child, connected);
            let mut actual = open_state_json(&state);
            actual["listed"] = json!(row.is_some());
            let sidebar = build_shell_snapshot(&shell, |_| None)
                .threads
                .iter()
                .find(|t| t.id == parent)
                .and_then(|t| row_name(t.row_status));
            actual["sidebar"] = json!(sidebar);
            assert_eq!(&actual, &step["expect"], "step {name}");
            if let Some(request) = &state.pending_request {
                assert_eq!(request.actionable, request.entry_id.is_some(), "{name}");
            }
        }
    }

    #[test]
    fn connection_lost_matches_the_inbox_rule() {
        assert!(!connection_lost(&FfiConnectionStatus::Connecting));
        assert!(!connection_lost(&FfiConnectionStatus::Connected));
        assert!(!connection_lost(&FfiConnectionStatus::Reconnecting {
            attempt: 1
        }));
        assert!(connection_lost(&FfiConnectionStatus::Reconnecting {
            attempt: 2
        }));
        assert!(connection_lost(&FfiConnectionStatus::Failed {
            message: "gone".into()
        }));
    }
}
