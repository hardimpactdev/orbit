//! The words a task record is made of: its statuses, why it needs attention, and the Project's task flow.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
#[cfg(test)]
use serde_json::json;

/// The status of a task.
///
/// `backlog` is preparation and `todo` is ready to start; only these two are set through `task:update`. The Hub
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
    CleanupFailed = "cleanup_failed",
    PullRequestMerged = "pull_request_merged",
    NodeOffline = "node_offline",
    UnsavedWork = "unsaved_work",
    BlockerEnded = "blocker_ended",
    MergeRefused = "merge_refused",
    OwnerThreadMissing = "owner_thread_missing",
    OwnerThreadArchived = "owner_thread_archived",
    OwnerEnvironmentMissing = "owner_environment_missing",
    Unknown = "unknown",
});

words!(pub(crate) HoldReason {
    ConflictInstance = "conflict_instance",
    ConflictHost = "conflict_host",
    ConflictConversation = "conflict_conversation",
    ConflictMoved = "conflict_moved",
    ConflictNoBase = "conflict_no_base",
    ConflictRepeated = "conflict_repeated",
    ConflictRefused = "conflict_refused",
    BaseRepairSpent = "base_repair_spent",
    DraftInstance = "draft_instance",
    DraftAuthor = "draft_author",
    DraftBranch = "draft_branch",
    DraftMoved = "draft_moved",
    Redrafted = "redrafted",
    PolicyUnread = "policy_unread",
});

words!(pub TaskMode {
    Autopilot = "autopilot",
    Manual = "manual",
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
}

/// Why a task needs attention. The Hub sets it from the agents' events and receipts and clears it when the event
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
    /// Automated post-publication repairs are exhausted, or the reviews reached their limit.
    ReviewLimit,
    /// The pull request merged, but the task Instance could not be removed; `task:complete` retries.
    CleanupFailed,
    /// The pull request merged while the task was not only waiting for it; `task:complete` or `task:cancel` ends it.
    PullRequestMerged,
    /// The Conn agent of the task instance's node did not answer repeated probes of the running turn; `task:start`
    /// resumes the task once the node is back.
    NodeOffline,
    /// The task Instance is kept for work that could be lost. An implementer's settled handoff left uncommitted,
    /// misplaced or unknown work that its one correction did not settle or could not safely ask for: `task:start`
    /// continues it. Or `task:cancel`, `task:complete` or the end of a merged pull request found uncommitted, untracked,
    /// unpushed or unknown work, or could not read it. Saving the work and repeating the end, or repeating it with
    /// `force: true`, removes the Instance.
    UnsavedWork,
    /// A task in `blocked_by` ended `cancelled` or `failed`, or is gone with its Project: the task keeps waiting until
    /// the blocker is removed from `blocked_by`.
    BlockerEnded,
    /// GitHub permanently refused to merge or enqueue the pull request (such as a missing GitHub App permission or
    /// repository rule violation).
    MergeRefused,
    /// The Conn thread that owns the task no longer exists, so nobody hears of its events. Another owner ends it.
    OwnerThreadMissing,
    /// The Conn thread that owns the task is archived and takes no wake. Its next wake or another owner ends it.
    OwnerThreadArchived,
    /// The Hub knows no Conn environment of the owner's any more, as its Instance or node was removed. Another owner ends
    /// it, or the environment once it is back.
    OwnerEnvironmentMissing,
    /// A stored reason this version does not know. Never set, only read.
    Unknown,
}

impl AttentionReason {
    /// Whether the flag only says that the task's owner cannot be told of its events (`crate::deliveries`). No step of the
    /// workflow waits for that, so it holds up no turn, check, retry, publication or merge.
    pub(crate) const fn owner_unreachable(self) -> bool {
        matches!(
            self,
            Self::OwnerThreadMissing | Self::OwnerThreadArchived | Self::OwnerEnvironmentMissing
        )
    }
}

/// Why Orbit gave up on a task's pull request without an attention flag (`crate::problem`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HoldReason {
    /// A merge conflict, but the task has no Instance of its own to resolve it in.
    ConflictInstance,
    /// A merge conflict, but the task's Instance cannot run now, as on an offline node.
    ConflictHost,
    /// A merge conflict, but the implementer that delivered the published commit has no conversation to continue.
    ConflictConversation,
    /// A merge conflict on a pull request whose head, branch, target or author is not what the task published.
    ConflictMoved,
    /// A merge conflict, but the Project has no default branch.
    ConflictNoBase,
    /// A merge conflict that stands after a round on the same head and base.
    ConflictRepeated,
    /// A merge conflict whose round was refused for any other reason a later read does not end.
    ConflictRefused,
    /// The shared repairs of a check that is red on the base branch are spent.
    BaseRepairSpent,
    /// A managed draft whose task has no Instance of its own any more.
    DraftInstance,
    /// A managed draft the Orbit GitHub App did not open.
    DraftAuthor,
    /// A managed draft off the task's branch or the Project's default branch.
    DraftBranch,
    /// A managed draft with a head the task did not publish.
    DraftMoved,
    /// A person turned the ready pull request back into a draft: their choice, never a problem.
    Redrafted,
    /// GitHub did not answer what `main` of Orbit's own repository requires. The next complete read ends it.
    PolicyUnread,
}

impl AttentionReason {
    /// Old rows keep their hold without accepting the retired reason on new writes, and a reason another version stored
    /// keeps its task readable.
    pub(crate) fn stored(reason: &str) -> Self {
        match reason {
            "review_blocked" => Self::TurnFailed,
            other => other.parse().unwrap_or(Self::Unknown),
        }
    }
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

/// Who advances a task between its steps. Both modes run the same engine: the same implementer and reviewer turns,
/// receipts, Project check, publication and merge queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TaskMode {
    /// Orbit takes every step by itself.
    Autopilot,
    /// Orbit pauses at a gate ([`GateKind`]) after each step until `task:step` names the next one.
    Manual,
}

impl TaskMode {
    /// Whether the task pauses at its gates.
    pub fn is_manual(self) -> bool {
        self == Self::Manual
    }
}

/// The gate a manual task is paused at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GateKind {
    /// The implementer's turn ended and its Project check settled, passed or failed.
    ImplementFinished,
    /// The reviewer decided on the checked commit.
    ReviewFinished,
    /// Red CI, a merge conflict or requested changes reached the published pull request.
    PostPublishAttention,
}

words!(pub(crate) GateKind {
    ImplementFinished = "implement_finished",
    ReviewFinished = "review_finished",
    PostPublishAttention = "post_publish_attention",
});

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
}
