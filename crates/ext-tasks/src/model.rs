//! The words a task record is made of: its statuses, why it needs attention, and the Project's task flow.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::deliverable::Errors;

/// The status of a task.
///
/// `backlog` is preparation and `todo` is ready to start; only these two are set through `task:update`. The Gateway
/// moves a started task through `running` (the implementer agent works), `reviewing` (the reviewer agent works) and
/// `waiting_for_review` (the work is done and waits for its pull request) to an end: `completed`, `failed` or
/// `cancelled`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub(crate) enum TaskStatus {
    Backlog,
    Todo,
    Running,
    Reviewing,
    WaitingForReview,
    Completed,
    Failed,
    Cancelled,
}

/// The status of a subtask, which the Gateway moves as the agents work through it: `todo`, `running`, `reviewing`,
/// then `completed`, `failed` or `cancelled`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub(crate) enum SubtaskStatus {
    Todo,
    Running,
    Reviewing,
    Completed,
    Failed,
    Cancelled,
}

macro_rules! words {
    ($vis:vis $ty:ident { $($variant:ident = $word:literal),+ $(,)? }) => {
        impl $ty {
            /// Every value, in order.
            $vis const ALL: &[Self] = &[$(Self::$variant),+];

            /// The stored and shown word.
            $vis fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $word),+
                }
            }
        }

        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $ty {
            type Err = String;

            fn from_str(s: &str) -> Result<Self, String> {
                match s {
                    $($word => Ok(Self::$variant),)+
                    _ => Err(format!(
                        "must be one of {}",
                        Self::ALL.iter().map(|v| v.as_str()).collect::<Vec<_>>().join(", ")
                    )),
                }
            }
        }
    };
}

words!(pub(crate) TaskStatus {
    Backlog = "backlog",
    Todo = "todo",
    Running = "running",
    Reviewing = "reviewing",
    WaitingForReview = "waiting_for_review",
    Completed = "completed",
    Failed = "failed",
    Cancelled = "cancelled",
});

words!(pub(crate) SubtaskStatus {
    Todo = "todo",
    Running = "running",
    Reviewing = "reviewing",
    Completed = "completed",
    Failed = "failed",
    Cancelled = "cancelled",
});

words!(pub AttentionReason {
    AgentQuestion = "agent_question",
    Approval = "approval",
    MissingReceipt = "missing_receipt",
    TurnFailed = "turn_failed",
    CheckFailed = "check_failed",
    PublishFailed = "publish_failed",
    StartFailed = "start_failed",
    WakeFailed = "wake_failed",
    ReviewLimit = "review_limit",
    ReviewBlocked = "review_blocked",
    CleanupFailed = "cleanup_failed",
    PullRequestMerged = "pull_request_merged",
    NodeOffline = "node_offline",
    UnsavedWork = "unsaved_work",
    BlockerEnded = "blocker_ended",
});

words!(pub AgentScope {
    PerSubtask = "per_subtask",
    PerTaskGroup = "per_task_group",
});

words!(pub TaskMode {
    Automated = "automated",
    Interactive = "interactive",
});

impl TaskStatus {
    pub(crate) fn active(self) -> bool {
        matches!(
            self,
            Self::Running | Self::Reviewing | Self::WaitingForReview
        )
    }

    /// Whether the task has ended.
    pub(crate) fn ended(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    /// Whether the task has left `backlog` and not ended: it takes new subtasks only under the todo contract.
    pub(crate) fn open_after_backlog(self) -> bool {
        !self.ended() && self != Self::Backlog
    }
}

impl SubtaskStatus {
    /// Whether the subtask still counts for the todo contract: not completed and not cancelled.
    pub(crate) fn open(self) -> bool {
        !matches!(self, Self::Completed | Self::Cancelled)
    }
}

/// Why a task needs attention. The Gateway sets it from the agents' events and receipts and clears it when the event
/// clears or the next valid receipt arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AttentionReason {
    /// An agent asked a question.
    AgentQuestion,
    /// An agent asks for an approval.
    Approval,
    /// A turn ended without a valid receipt, after the one nudge.
    MissingReceipt,
    /// A turn failed.
    TurnFailed,
    /// The Project's check failed in a way the agents cannot fix.
    CheckFailed,
    /// A reviewed branch or its pull request could not be published.
    PublishFailed,
    /// A start that waited for the Project's default failed for another reason when it resumed.
    StartFailed,
    /// The task instance slept and could not be woken for the step that needed it; the step waits for `task:start`.
    WakeFailed,
    /// The reviewer requested changes three times on the same piece of work; the next implementer turn waits for
    /// `task:start`.
    ReviewLimit,
    /// The reviewer could not verify the candidate commit because a capability or environment it needs is missing; the
    /// review of the same commit waits for `task:start`.
    ReviewBlocked,
    /// The pull request merged, but the task Instance could not be removed; `task:complete` retries.
    CleanupFailed,
    /// The pull request merged while the task was not only waiting for it; `task:complete` or `task:cancel` ends it.
    PullRequestMerged,
    /// The Conn agent of the task instance's node did not answer repeated probes of the running turn; `task:start`
    /// resumes the task once the node is back.
    NodeOffline,
    /// `task:cancel`, `task:complete` or the end of a merged pull request kept the task Instance: its checkouts hold
    /// uncommitted, untracked, unpushed or unknown work, or could not be read. Saving the work and repeating the end, or
    /// repeating it with `force: true`, removes it.
    UnsavedWork,
    /// A task in `blocked_by` ended `cancelled` or `failed`, or is gone with its Project: the task keeps waiting until
    /// the blocker is removed from `blocked_by`.
    BlockerEnded,
}

/// A Project's declared placement for new task Instances.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Execution {
    WebLab,
    MacRunner,
}

words!(pub(crate) Execution {
    WebLab = "web_lab",
    MacRunner = "mac_runner",
});

/// How a task executes: automated check/review/publish, or interactive user-directed edits with explicit finish.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TaskMode {
    /// Automated implementer, check, independent reviewer and publication loop (the default).
    #[default]
    Automated,
    /// User-directed interactive turns on a macOS runner, paused in idle between turns until explicit `task:finish`.
    Interactive,
}

impl TaskMode {
    /// Whether this task uses the interactive edit loop.
    pub fn is_interactive(self) -> bool {
        self == Self::Interactive
    }
}

/// Where an agent starts and stops: one per subtask, or one for the whole task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AgentScope {
    /// A new agent for each subtask.
    PerSubtask,
    /// One agent for the whole task and all its subtasks.
    PerTaskGroup,
}

/// The `task_orchestration` Project setting: where the implementer agent and the reviewer agent start and stop.
/// Receipts and steps are the same in every combination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct TaskOrchestration {
    /// Where the implementer agent starts and stops.
    pub implementer_agent: AgentScope,
    /// Where the reviewer agent starts and stops.
    pub reviewer_agent: AgentScope,
}

impl Default for TaskOrchestration {
    /// A fresh implementer agent for each subtask, and one reviewer agent for the whole task.
    fn default() -> Self {
        Self {
            implementer_agent: AgentScope::PerSubtask,
            reviewer_agent: AgentScope::PerTaskGroup,
        }
    }
}

impl TaskOrchestration {
    /// The setting's name on a Project.
    pub const NAME: &'static str = "task_orchestration";

    /// Applies a `project:update` value to the current setting. An object changes the members it names; `null` goes
    /// back to the default. Returns `None` for `null`.
    pub(crate) fn changed(self, value: &Value) -> Result<Option<Self>, orbit_extension::Refusal> {
        let at = Self::NAME;
        let map: &Map<String, Value> = match value {
            Value::Null => return Ok(None),
            Value::Object(map) => map,
            _ => {
                let mut e = Errors::default();
                e.add(
                    at,
                    "must be an object with implementer_agent and reviewer_agent, or null",
                );
                return Err(e.refusal());
            }
        };
        let mut e = Errors::default();
        let mut next = self;
        for (key, v) in map {
            let slot = match key.as_str() {
                "implementer_agent" => &mut next.implementer_agent,
                "reviewer_agent" => &mut next.reviewer_agent,
                _ => {
                    e.add(format!("{at}.{key}"), "is not a task_orchestration member");
                    continue;
                }
            };
            match v.as_str().map(str::parse::<AgentScope>) {
                Some(Ok(scope)) => *slot = scope,
                Some(Err(m)) => e.add(format!("{at}.{key}"), m),
                None => e.add(format!("{at}.{key}"), "must be a string"),
            }
        }
        e.finish()?;
        Ok(Some(next))
    }

    pub(crate) fn view(self) -> Value {
        json!(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_round_trip() {
        for status in TaskStatus::ALL {
            assert_eq!(status.as_str().parse::<TaskStatus>(), Ok(*status));
            assert_eq!(json!(status), json!(status.as_str()));
        }
        for reason in AttentionReason::ALL {
            assert_eq!(reason.as_str().parse::<AttentionReason>(), Ok(*reason));
        }
        for mode in TaskMode::ALL {
            assert_eq!(mode.as_str().parse::<TaskMode>(), Ok(*mode));
            assert_eq!(json!(mode), json!(mode.as_str()));
        }
        assert_eq!(
            "settling".parse::<TaskStatus>().unwrap_err(),
            "must be one of backlog, todo, running, reviewing, waiting_for_review, completed, failed, cancelled"
        );
    }

    #[test]
    fn the_default_flow_is_an_implementer_per_subtask_and_a_reviewer_per_task_group() {
        assert_eq!(
            TaskOrchestration::default().view(),
            json!({"implementer_agent": "per_subtask", "reviewer_agent": "per_task_group"})
        );
    }

    #[test]
    fn a_change_names_some_members_and_null_resets() {
        let current = TaskOrchestration::default();
        let next = current
            .changed(&json!({"reviewer_agent": "per_subtask"}))
            .unwrap()
            .unwrap();
        assert_eq!(next.implementer_agent, AgentScope::PerSubtask);
        assert_eq!(next.reviewer_agent, AgentScope::PerSubtask);
        assert_eq!(current.changed(&Value::Null).unwrap(), None);
        let refused = current
            .changed(&json!({"reviewer_agent": "per_thread", "driver": "x"}))
            .unwrap_err();
        assert_eq!(refused.code, "validation_failed");
        let fields = refused.details.unwrap()["fields"].clone();
        assert!(fields["task_orchestration.reviewer_agent"].is_array());
        assert!(fields["task_orchestration.driver"].is_array());
        assert_eq!(
            current.changed(&json!("per_subtask")).unwrap_err().code,
            "validation_failed"
        );
    }
}
