//! A task's `problem`: what is wrong, in plain words, once Orbit has stopped and a person must act. A task Orbit works
//! on, retries or simply waits with has none.
//!
//! [`of`] is the one rule every read shows. It judges, in order, the task's attention, the hold recorded where Orbit
//! gave up on the pull request ([`settle`]) and the merge queue's last refusal. It only reads: no retry, admission or
//! parking depends on it. The texts are fixed per reason and never hold a stored message, check name, path or code.

use chrono::{DateTime, Utc};
use orbit_extension::HostResult;
use orbit_proto::instance_check::Commit;
use serde::Serialize;

use crate::{
    model::{AttentionReason, HoldReason, TaskStatus},
    pulls::MAIN_RED,
    retries,
    store::{self, Row, summary::Summary},
    tasks,
    workflow::{self, FailedPublication},
};

/// How long a merge refusal stands, with nothing else changing on the task, before the task is stuck.
pub(crate) use orbit_proto::task_insights::STALE_REFUSAL;

/// What is wrong with a task and since when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Problem {
    cause: &'static str,
    explanation: Option<&'static str>,
    since: DateTime<Utc>,
}

/// The fixed words of one reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Text {
    cause: &'static str,
    explanation: &'static str,
}

const fn text(cause: &'static str, explanation: &'static str) -> Text {
    Text { cause, explanation }
}

impl Text {
    fn since(self, since: DateTime<Utc>) -> Problem {
        Problem {
            cause: self.cause,
            explanation: Some(self.explanation),
            since,
        }
    }
}

/// The problem of `task` at `now`, from what a page of reads loaded for it.
pub(crate) fn of(task: &Row, data: &Summary, now: DateTime<Utc>) -> Option<Problem> {
    // A historical board status has no lifecycle, so nothing of it waits for a person.
    let status = task.status.parse::<TaskStatus>().ok()?;
    let ended = task.ended_at.is_some() || status.ended();
    if let Some(attention) = &task.attention {
        let reason = attention.reason;
        let stale_merge_refusal = reason == AttentionReason::MergeRefused
            && data.card.pull.as_ref().is_some_and(|pull| {
                task.merge
                    .refused_head
                    .as_deref()
                    .is_some_and(|head| head != pull.commit.as_str())
            });
        let moves_on = if ended {
            // Only what ending the task itself raised outlives its end; an active cleanup retry still moves on.
            !matches!(
                reason,
                AttentionReason::UnsavedWork | AttentionReason::CleanupFailed
            ) || retries::retried_by(reason)
                .iter()
                .any(|kind| data.retries.contains(kind))
        } else {
            stale_merge_refusal
                || retries::retried_by(reason)
                    .iter()
                    .any(|kind| data.retries.contains(kind))
                || works_on(data, reason)
        };
        return attention_text(reason, &data.publication)
            .filter(|_| !moves_on)
            .map(|text| text.since(attention.since));
    }
    if ended
        || task.merged_at.is_some()
        || !status.active()
        || data.work.turn
        || data.work.running
        || data.wake.requested
        // A failed run or unsent prompt waits for its automatic retry.
        || data.retries.contains(&retries::RetryKind::TurnFailure)
        || data.retries.contains(&retries::RetryKind::TurnDispatch)
    {
        return None;
    }
    // A hold or a refusal of an earlier published commit says nothing about this one; [`observe_head`] ends those of an
    // earlier head someone else pushed over.
    let published = data.card.pull.as_ref()?.commit.as_str();
    let refusal = current_refusal(task, published);
    // Whether nothing changed or worked on the task for long enough since `at`.
    let stale = |at: DateTime<Utc>| {
        let worked = data.work.last_progress_at.unwrap_or(at);
        now - task.updated_at.max(at).max(worked) >= STALE_REFUSAL
    };
    if let Some((hold, refusal)) = current_hold(task, published) {
        return match refusal {
            Refused::AtOnce(text) => Some(text.since(hold.since)),
            Refused::Stale(text) if stale(hold.since) => Some(text.since(hold.since)),
            Refused::Never | Refused::Stale(_) => None,
        };
    }
    // Before review, and while a saved step of the task is about to run, an old refusal is not what holds it.
    if !matches!(status, TaskStatus::Reviewing | TaskStatus::WaitingForReview) || data.work.next {
        return None;
    }
    let refused_at = task.merge.refused_at?;
    let code = refusal?;
    match refusal_text(code) {
        Refused::Never => None,
        Refused::AtOnce(text) => Some(text.since(refused_at)),
        // Another task repairs the check of the base branch this one waits for, or just did and it runs again.
        Refused::Stale(_) if code == MAIN_RED && data.repairs.active => None,
        Refused::Stale(text) => {
            let repaired = data
                .repairs
                .last_finished_at
                .filter(|_| code == MAIN_RED)
                .unwrap_or(refused_at);
            stale(refused_at.max(repaired)).then(|| text.since(refused_at))
        }
    }
}

/// Whether Orbit or an agent works on a task that needs attention for `reason`, other than by an automatic retry.
fn works_on(data: &Summary, reason: AttentionReason) -> bool {
    let work = &data.work;
    work.running
        || data.wake.requested
        // The turn of a node that does not answer is the one Orbit lost sight of.
        || (work.turn && reason != AttentionReason::NodeOffline)
        || match reason {
            AttentionReason::StartFailed => data.start.as_ref().is_some_and(|s| s.requested),
            // The round a merge overtook still sends its next turn; every other hold stops it.
            AttentionReason::PullRequestMerged => work.next,
            _ => false,
        }
}

/// The words of an attention reason; a question and an approval are no problem. A conflict round is resumed by another
/// action than the task's other work.
fn attention_text(reason: AttentionReason, work: &FailedPublication) -> Option<Text> {
    let conflict = work.conflict_round;
    Some(match reason {
        AttentionReason::AgentQuestion | AttentionReason::Approval => return None,
        AttentionReason::MissingReceipt => text(
            "Agent handed in no result",
            "The agent ended its turn without handing in its result, also after a reminder. Read its conversation, then start the task again.",
        ),
        AttentionReason::TurnFailed if conflict => text(
            "Merge conflict not resolved",
            "The agent that resolves the pull request's merge conflict could not start or stopped early. Resolve conflicts on the task again, or start the task again.",
        ),
        AttentionReason::TurnFailed => text(
            "Agent stopped",
            "The agent could not start or finish its turn, and Orbit does not try again by itself. Start the task again to retry.",
        ),
        AttentionReason::CheckFailed => text(
            "Check failed",
            "The check of the task's work did not pass, and Orbit has stopped trying to repair it. Look at the check's result, then start the task again.",
        ),
        AttentionReason::PublishFailed if conflict => text(
            "Resolved conflict not published",
            "The merge conflict is resolved, but Orbit could not push the result to the pull request. Resolve conflicts on the task again to retry the push.",
        ),
        AttentionReason::PublishFailed => text(
            "Work not published",
            "Orbit could not push the finished work or update its pull request. Check the repository and the task's branch on GitHub, then start the task again.",
        ),
        AttentionReason::StartFailed => text(
            "Task did not start",
            "Orbit could not start the task. Check the task, its Project and the machine it runs on, then start it again.",
        ),
        AttentionReason::WakeFailed => text(
            "Task machine did not wake",
            "The task's machine sleeps, and Orbit could not wake it. Check that its host is online, then start the task again.",
        ),
        AttentionReason::ReviewLimit => text(
            "Review limit reached",
            "The repairs stopped before the work was approved. Read the last findings, then start the task again with guidance or take the work over.",
        ),
        AttentionReason::CleanupFailed => text(
            "Cleanup failed",
            "The task completed, but Orbit could not remove the task's machine. Complete the task again to retry.",
        ),
        AttentionReason::PullRequestMerged => text(
            "Merged before the work ended",
            "The pull request merged while the task was still at work. Complete the task to end it.",
        ),
        AttentionReason::NodeOffline => text(
            "Machine offline",
            "The host the task runs on does not answer. Bring it back online, then start the task again.",
        ),
        AttentionReason::UnsavedWork => text(
            "Unsaved work",
            "Orbit kept the task's machine because it may hold work that is saved nowhere else. Look at that work and start the task again, or save it elsewhere and end the task again.",
        ),
        AttentionReason::BlockerEnded => text(
            "Waits for a task that did not complete",
            "A task this one waits for ended without completing. Remove it from the tasks this one waits for.",
        ),
        AttentionReason::MergeRefused => text(
            "GitHub refused the merge",
            "GitHub refused to merge or enqueue the pull request. Read the task's attention message, fix the repository or app permission, then push a new commit, reopen the pull request or merge it by hand.",
        ),
        AttentionReason::OwnerThreadMissing => text(
            "Owner thread is gone",
            "The conversation that steers this task no longer exists. Give the task another owner, or remove its owner.",
        ),
        AttentionReason::OwnerThreadArchived => text(
            "Owner thread is archived",
            "The conversation that steers this task is archived and cannot be woken. Unarchive it, or give the task another owner.",
        ),
        AttentionReason::OwnerEnvironmentMissing => text(
            "Owner's Conn is gone",
            "The machine whose conversation steers this task was removed. Give the task another owner, or remove its owner.",
        ),
        AttentionReason::Unknown => text(
            "Needs a person",
            "Orbit has stopped working on this task and cannot continue by itself. Open the task to see what happened.",
        ),
    })
}

fn current_refusal<'a>(task: &'a Row, published: &str) -> Option<&'a str> {
    task.admission_refusal
        .as_deref()
        .filter(|_| task.merge.refused_head.as_deref() == Some(published))
}

fn current_hold<'a>(task: &'a Row, published: &str) -> Option<(&'a store::Hold, Refused)> {
    let hold = task.merge.hold.as_ref()?;
    let reason = hold.reason.parse::<HoldReason>().ok();
    // A spent base repair matters only while this head still waits for the base.
    if hold.head.as_deref() != Some(published)
        || (reason == Some(HoldReason::BaseRepairSpent)
            && current_refusal(task, published) != Some(MAIN_RED))
    {
        return None;
    }
    Some((hold, hold_text(reason)))
}

/// The current hold that needs the owner's help now. Orbit retries a policy read itself.
pub(crate) fn immediate_hold<'a>(
    task: &'a Row,
    published: &str,
) -> Option<(&'a store::Hold, &'static str)> {
    let (hold, Refused::AtOnce(text)) = current_hold(task, published)? else {
        return None;
    };
    (task.merged_at.is_none()
        && task.ended_at.is_none()
        && hold.reason != HoldReason::PolicyUnread.as_str())
    .then_some((hold, text.explanation))
}

/// The words of a hold Orbit recorded on the pull request, and when it is a problem; `None` is a reason this version does
/// not know.
fn hold_text(reason: Option<HoldReason>) -> Refused {
    const CONFLICT: &str = "Merge conflict";
    Refused::AtOnce(match reason {
        Some(HoldReason::ConflictInstance) => text(
            CONFLICT,
            "Orbit cannot resolve the pull request's merge conflict because the task's machine no longer exists. Resolve the conflict on the pull request and merge it by hand.",
        ),
        Some(HoldReason::ConflictHost) => text(
            CONFLICT,
            "Orbit cannot resolve the pull request's merge conflict because the task's machine is offline. Bring its host back online; Orbit then tries again.",
        ),
        Some(HoldReason::ConflictConversation) => text(
            CONFLICT,
            "Orbit cannot resolve the pull request's merge conflict because the conversation of the agent that did the work cannot be continued. Resolve the conflict on the pull request and merge it by hand.",
        ),
        Some(HoldReason::ConflictMoved) => text(
            CONFLICT,
            "Orbit does not resolve the pull request's merge conflict because the pull request is no longer as Orbit published it. Resolve the conflict on the pull request and merge it by hand.",
        ),
        Some(HoldReason::ConflictNoBase) => text(
            CONFLICT,
            "Orbit cannot resolve the pull request's merge conflict because the Project has no default branch. Set the default branch; Orbit then tries again.",
        ),
        Some(HoldReason::ConflictRepeated) => text(
            CONFLICT,
            "Orbit already tried to resolve this merge conflict, and it is still there. Resolve it on the pull request and merge it by hand.",
        ),
        Some(HoldReason::ConflictRefused) => text(
            CONFLICT,
            "Orbit could not start to resolve the pull request's merge conflict. Resolve it on the pull request and merge it by hand.",
        ),
        Some(HoldReason::BaseRepairSpent) => text(
            "Target branch is broken",
            "Checks fail on the branch the pull request merges into, and Orbit's repairs did not fix them. Repair that branch by hand; the task then continues.",
        ),
        Some(HoldReason::DraftInstance) => text(
            "Task machine is gone",
            "The task's machine no longer exists, so Orbit cannot finish the pull request. Finish and merge it by hand, or cancel the task.",
        ),
        Some(HoldReason::DraftAuthor) => WRONG_AUTHOR,
        Some(HoldReason::DraftBranch) => WRONG_PLACE,
        // A commit someone pushed waits as any other pull request without an approval does.
        Some(HoldReason::DraftMoved) => {
            return Refused::Stale(text(
                "Pull request was changed",
                "The pull request has commits Orbit did not make, so Orbit does not go on with it. Check what changed, then merge it by hand.",
            ));
        }
        Some(HoldReason::Redrafted) => return Refused::Never,
        Some(HoldReason::PolicyUnread) => POLICY_UNREAD,
        None => CANNOT_MERGE,
    })
}

/// When a merge refusal or a recorded hold is a problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refused {
    /// A choice a person made, or a wait for another pull request.
    Never,
    /// Nothing but a person ends it.
    AtOnce(Text),
    /// Only once it stood for [`STALE_REFUSAL`] while nothing worked on the task.
    Stale(Text),
}

const CANNOT_MERGE: Text = text(
    "Pull request does not merge",
    "Something holds the pull request, and Orbit cannot continue by itself. Open the pull request to see what it waits for.",
);

const WRONG_AUTHOR: Text = text(
    "Pull request from someone else",
    "Orbit did not open this pull request, so it does not merge it. Merge it by hand if it is right.",
);

const POLICY_UNREAD: Text = text(
    "Rules of main could not be read",
    "GitHub did not completely answer what main requires, so the pull request waits and Orbit tries again by itself. If this stays, a repository administrator must check the rules of main and GitHub's status.",
);

const WRONG_PLACE: Text = text(
    "Wrong repository or branch",
    "The pull request is not in the Project's repository, not on the task's branch, or does not merge into the default branch. Correct that on GitHub, or merge it by hand.",
);

/// The words of the merge refusal recorded as `code`, and when it is a problem.
fn refusal_text(code: &str) -> Refused {
    match code {
        "tasks.pr_merge.auto_merge_off"
        | "tasks.pr_merge.manually_dequeued"
        | "tasks.pr_merge.not_ready"
        | "tasks.pr_merge.dependency_waiting" => Refused::Never,
        "tasks.pr_merge.outside_author" => Refused::AtOnce(WRONG_AUTHOR),
        "tasks.pr_merge.outside_task" => Refused::AtOnce(WRONG_PLACE),
        "tasks.pr_merge.direct_merge_refused" => Refused::AtOnce(text(
            "GitHub refused the merge",
            "GitHub did not let Orbit merge the pull request. Check the rules of the target branch, then reopen the pull request to retry or merge it by hand.",
        )),
        "tasks.pr_merge.enqueue_refused" => Refused::AtOnce(text(
            "GitHub refused the merge queue",
            "GitHub refused to enqueue the pull request. Read the task's attention message, fix the repository or app permission, then push a new commit, reopen the pull request or merge it by hand.",
        )),
        "tasks.pr_merge.conflict" => Refused::Stale(text(
            "Merge conflict",
            "The pull request conflicts with the branch it merges into, and nothing is resolving it. Resolve conflicts on the task, or do it by hand.",
        )),
        "tasks.pr_merge.review_required" => Refused::Stale(text(
            "Approval missing",
            "The latest commit of the pull request has no approval from the task's review. Check what changed on the pull request, then merge it by hand.",
        )),
        "tasks.pr_merge.failed_check" => Refused::Stale(text(
            "Failed in the merge queue",
            "GitHub took the pull request out of the merge queue because checks failed there. Look at those checks, then request changes on the task.",
        )),
        "tasks.pr_merge.dequeue_pending" => Refused::Stale(text(
            "Left the merge queue",
            "GitHub took the pull request out of the merge queue without saying why. Put it back in the queue, or reopen the pull request.",
        )),
        "tasks.pr_merge.ci_not_green" => Refused::Stale(text(
            "Checks have not passed",
            "The checks of the pull request have not passed for at least an hour. Look at them on GitHub, then run them again or request changes on the task.",
        )),
        "tasks.pr_merge.ci_infra_failure" => Refused::Stale(text(
            "Checks were cut off",
            "The checks of the pull request were cancelled or timed out before they could decide. Run them again on GitHub.",
        )),
        "tasks.pr_merge.ci_retry" => Refused::Stale(text(
            "Checks run once more",
            "GitHub has run a failed check that this change did not cause again for at least an hour, and it has not finished. Look at the run on GitHub.",
        )),
        "tasks.pr_merge.ci_repeated_failure" => Refused::AtOnce(text(
            "Unrelated check fails again",
            "A check that this change did not break failed again after Orbit had it run once more. Read the task's attention message, then have the cause repaired in a newer commit.",
        )),
        "tasks.pr_merge.merge_queue_unavailable" => Refused::Stale(text(
            "No merge queue",
            "GitHub has no merge queue for the branch the pull request merges into. Turn it on in the repository's settings, or merge the pull request by hand.",
        )),
        "tasks.pr_merge.orbit_project" => Refused::AtOnce(text(
            "Orbit's Project is set up wrong",
            "This Project must use Orbit's own repository with the default branch main. Whoever manages the Hub must correct that; the pull request then goes on.",
        )),
        "tasks.pr_merge.orbit_base" => Refused::AtOnce(text(
            "Pull request does not target main",
            "Orbit's own pull requests merge only through the merge queue of main, and this one targets another branch or repository. The pull request's author must change its target to main on GitHub.",
        )),
        "tasks.pr_merge.orbit_default" => Refused::AtOnce(text(
            "Default branch is not main",
            "GitHub does not show main as the default branch of Orbit's own repository, so the pull request waits. A repository administrator must make main the default branch again.",
        )),
        "tasks.pr_merge.orbit_policy_unread" => Refused::AtOnce(POLICY_UNREAD),
        "tasks.pr_merge.orbit_queue" => Refused::AtOnce(text(
            "No merge queue on main",
            "Orbit's own pull requests merge only through the merge queue of main, and GitHub shows none for this one. A repository administrator must restore it on GitHub.",
        )),
        "tasks.pr_merge.orbit_policy" => Refused::AtOnce(text(
            "Rules of main are incomplete",
            "GitHub does not show that main requires its merge queue and its required checks. A repository administrator must repair the branch rules or the GitHub App's access to them.",
        )),
        MAIN_RED => Refused::Stale(text(
            "Target branch is broken",
            "The pull request waits because checks also failed on the branch it merges into, and nothing is repairing them for it. Look at the checks of both, then repair what still fails.",
        )),
        _ => Refused::Stale(CANNOT_MERGE),
    }
}

/// Which decision a hold belongs to. Each one records and clears only its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    /// Whether a merge conflict's repair starts.
    Conflict,
    /// Whether the shared repair of the base branch goes on. Any other hold, which must end first, stays.
    BaseRepair,
    /// Whether a managed draft is still the task's own publication, so Orbit goes on with it.
    Ownership,
    /// Whether a person turned the ready pull request back into a draft.
    Redraft,
    /// Whether GitHub answered what Orbit's own `main` requires. Any other hold says more and stays.
    Policy,
}

impl HoldReason {
    /// The decision that records this hold.
    pub(crate) const fn decision(self) -> Decision {
        match self {
            Self::ConflictInstance
            | Self::ConflictHost
            | Self::ConflictConversation
            | Self::ConflictMoved
            | Self::ConflictNoBase
            | Self::ConflictRepeated
            | Self::ConflictRefused => Decision::Conflict,
            Self::BaseRepairSpent => Decision::BaseRepair,
            Self::DraftInstance | Self::DraftAuthor | Self::DraftBranch | Self::DraftMoved => {
                Decision::Ownership
            }
            Self::Redrafted => Decision::Redraft,
            Self::PolicyUnread => Decision::Policy,
        }
    }
}

/// A reconciliation read `head` as the live head of `task`'s pull request: what was recorded for another one ends.
pub(crate) async fn observe_head(task: i64, head: &Commit) -> HostResult<()> {
    tasks::transaction(async {
        if store::observe_head(task, head.as_str()).await? {
            workflow::changed(task).await?;
            crate::owner::resume_after_commit().await?;
        }
        Ok(())
    })
    .await
}

/// Records what `decision` just found on `task`: its hold, or that it holds nothing. The same hold again keeps its time.
pub(crate) async fn settle(
    task: i64,
    decision: Decision,
    hold: Option<HoldReason>,
) -> HostResult<()> {
    tasks::transaction(async {
        let changed = match hold {
            Some(hold) => store::hold_merge(task, decision, hold, Utc::now()).await?,
            None => store::release_merge(task, Some(decision)).await?,
        };
        if changed {
            workflow::changed(task).await?;
            if hold.is_none() {
                crate::owner::resume_after_commit().await?;
            }
        }
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests;
