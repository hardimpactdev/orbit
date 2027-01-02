use futures::future::BoxFuture;
use std::{collections::HashMap, sync::Arc};

use orbit_extension::{
    Host, HostResult, ReviewedPullRequest,
    task_merge::{
        ConflictCheck, FeedbackAdmission, GitHubFeedback, TaskBranch, TaskMergeTarget,
        TaskPublicationMatch, TaskReviews,
    },
};
use orbit_proto::instance_check::Commit;

use crate::{
    conflict, database_error, interventions, publish, receipt, store, task_checks, workflow,
};

/// The latest task reviewer receipt for this commit must belong to the parent or
/// exactly match the migrated verdict. Check scope after selecting the latest
/// receipt so an unrelated review never exposes a superseded approval. Either way it stands only for the objectives it
/// was given for.
/// Only admission needs the repair and CI checks, since a fix must publish before its CI can run.
pub(crate) async fn approval(
    task: i64,
    commit: &Commit,
) -> HostResult<Option<ReviewedPullRequest>> {
    let Some(row) = store::sql(
        "SELECT coalesce(json_extract(w.state,'$.review.migrated')=json_array(h.work_id,h.id), h.work_id=h.task_id),
                h.receipt, h.objectives_sha256 FROM task_handoffs h
         LEFT JOIN task_workflows w ON w.task_id=h.task_id
         JOIN task_agents a ON a.id = h.agent_id AND a.task_id = h.task_id
         WHERE h.task_id = ?1 AND h.kind = 'review' AND h.commit_sha = ?2
           AND a.role = 'reviewer'
         ORDER BY h.id DESC LIMIT 1",
    )?
    .bind(task)
    .bind(commit.as_str())
    .select_one()
    .await
    .map_err(database_error)?
    else {
        // No review of its own: the head may hold an approval carried from an earlier one.
        let group = crate::tasks::find(task).await?;
        return workflow::carry::approval(&group, commit).await;
    };
    if !row.try_get::<bool>(0).map_err(database_error)? {
        return Ok(None);
    }
    let json: String = row.try_get(1).map_err(database_error)?;
    let Ok(review) = serde_json::from_str::<receipt::Review>(&json) else {
        return Ok(None);
    };
    let assessed: Option<String> = row.try_get(2).map_err(database_error)?;
    let group = crate::tasks::find(task).await?;
    // An override covers a review's findings, never objectives nobody reviewed.
    if !assessed_now(&group, assessed.as_deref())? {
        return Ok(None);
    }
    if overrides(&group, commit).await? {
        return Ok(Some(overridden(&group, commit).await?));
    }
    Ok(verified_review(&group, commit, review))
}

/// Whether the caller of manual task `group` published `commit` over its review, for the objectives it has now.
async fn overrides(group: &store::Row, commit: &Commit) -> HostResult<bool> {
    match group.objectives.as_deref() {
        Some(items) if group.mode.is_manual() => {
            interventions::overrides_review(group.id, commit, &workflow::carry::digest(items)?)
                .await
        }
        _ => Ok(false),
    }
}

/// Whether a review that assessed the objectives with digest `assessed` covers those `group` has now. A review without
/// one is from before reviews recorded it, when the objectives of a started task never changed.
fn assessed_now(group: &store::Row, assessed: Option<&str>) -> HostResult<bool> {
    let (Some(assessed), Some(items)) = (assessed, group.objectives.as_deref()) else {
        return Ok(true);
    };
    Ok(assessed == workflow::carry::digest(items)?)
}

/// The pull request of a commit the caller of a manual task publishes over its review. The public text names the
/// decision, never the caller's reason.
async fn overridden(group: &store::Row, commit: &Commit) -> HostResult<ReviewedPullRequest> {
    let checked = task_checks::observation(group.id, group.id, commit)
        .await?
        .filter(|check| check.admits(group.objectives.as_deref()))
        .map_or_default(|check| format!(" {}", check.statement()));
    Ok(ReviewedPullRequest {
        draft: false,
        preserve_body: false,
        commit: commit.clone(),
        title: group.title.clone(),
        body: format!(
            "Orbit task {}.{checked} The task's caller published this commit over the findings of its independent review.",
            group.key().await?
        ),
        pull_request: None,
    })
}

pub(crate) fn verified_review(
    group: &store::Row,
    commit: &Commit,
    review: receipt::Review,
) -> Option<ReviewedPullRequest> {
    if group
        .objectives
        .as_deref()
        .is_none_or(|items| items.is_empty() || review.validate_objectives(items).is_err())
    {
        return None;
    }
    match review {
        receipt::Review::Approved {
            commit: reviewed,
            title,
            body,
            ..
        } if reviewed == *commit => Some(ReviewedPullRequest {
            draft: false,
            preserve_body: false,
            commit: reviewed,
            title,
            body,
            pull_request: None,
        }),
        _ => None,
    }
}

/// Check the latest reviewer receipt for each held head in one read. As in
/// `approval()`, apply the parent/migration constraint *after* selecting the latest
/// verdict. A pending feedback round also disqualifies the head for corrections.
/// A head without a review of its own can hold an approval carried to it on the pull
/// request number the page shows. The same statement reads that review, so a page
/// reads each table once whatever it holds.
pub(crate) async fn correction_approvals(
    mut candidates: HashMap<i64, (&store::Row, u64, workflow::HeldApproval)>,
) -> HostResult<Vec<(i64, workflow::HeldApproval)>> {
    let heads: Vec<_> = candidates
        .values()
        .map(|(task, number, approval)| (task.id, approval.commit.as_str(), number))
        .collect();
    let rows = store::sql(
        "SELECT h.task_id, h.receipt, h.commit_sha, h.objectives_sha256
         FROM json_each(?1) c
         LEFT JOIN task_approval_carries k ON k.task_id = json_extract(c.value,'$[0]')
              AND k.candidate_head = json_extract(c.value,'$[1]') AND k.pull_request = json_extract(c.value,'$[2]')
              AND k.kind IS NOT NULL
              AND k.review_handoff_id = (SELECT max(r.id) FROM task_handoffs r
                                         WHERE r.task_id = k.task_id AND r.kind = 'review')
         JOIN task_handoffs h ON h.id = coalesce((
            SELECT r.id FROM task_handoffs r
            JOIN task_agents a ON a.id = r.agent_id AND a.task_id = r.task_id
            WHERE r.task_id = json_extract(c.value,'$[0]') AND r.kind = 'review'
              AND r.commit_sha = json_extract(c.value,'$[1]') AND a.role = 'reviewer'
            ORDER BY r.id DESC LIMIT 1
         ), k.review_handoff_id)
         JOIN task_agents reviewer ON reviewer.id = h.agent_id AND reviewer.task_id = h.task_id
              AND reviewer.role = 'reviewer'
         JOIN task_workflows w ON w.task_id = h.task_id
         WHERE coalesce(json_extract(w.state,'$.review.migrated')=json_array(h.work_id,h.id), h.work_id=h.task_id)
           AND NOT EXISTS (SELECT 1 FROM task_feedback_fixups f WHERE f.task_id=h.task_id AND f.completed_at IS NULL)",
    )?
    .bind(serde_json::to_string(&heads).expect("task ids and commit strings serialize"))
    .select().await.map_err(database_error)?;
    let mut verified = Vec::new();
    for row in rows {
        let id = row.try_get::<i64>(0).map_err(database_error)?;
        let Some((task, _, approval)) = candidates.remove(&id) else {
            continue;
        };
        let json: String = row.try_get(1).map_err(database_error)?;
        let reviewed: String = row.try_get(2).map_err(database_error)?;
        let assessed: Option<String> = row.try_get(3).map_err(database_error)?;
        let approved = if reviewed == approval.commit.as_str() {
            assessed_now(task, assessed.as_deref())?
                && (serde_json::from_str(&json)
                    .is_ok_and(|review| verified_review(task, &approval.commit, review).is_some())
                    || overrides(task, &approval.commit).await?)
        } else {
            workflow::carry::verified(task, &reviewed, assessed.as_deref(), &json)?.is_some()
        };
        if approved {
            verified.push((id, approval));
        }
    }
    Ok(verified)
}

const CONFLICT: &str = "tasks.pr_merge.conflict";

/// Publication can advance between the GitHub read and the refusal. Check the
/// commit in the same transaction that stamps it.
pub(crate) async fn record_conflict(task: i64, head: &Commit) -> HostResult<()> {
    crate::tasks::transaction(async {
        if publish::already_published(task, head).await? {
            Reviews
                .set_admission_refusal(task, Some(CONFLICT.to_owned()))
                .await?;
        }
        Ok(())
    })
    .await
}

/// A clean managed successor can wait for CI while the original repair stays open.
/// Leave refusals from other decisions, including spent queue re-entry, alone.
pub(crate) async fn clear_successor_conflict(task: i64, head: &Commit) -> HostResult<()> {
    crate::tasks::transaction(async {
        if Reviews.admission_refusal(task).await?.as_deref() == Some(CONFLICT)
            && publish::already_published(task, head).await?
            && workflow::conflict_view(task)
                .await?
                .and_then(|view| view.round)
                .is_some_and(|round| round.head != *head)
        {
            Reviews.set_admission_refusal(task, None).await?;
        }
        Ok(())
    })
    .await
}

pub(super) struct Reviews;

impl TaskReviews for Reviews {
    fn branch<'a>(
        &'a self,
        host: &'a dyn Host,
        task: i64,
    ) -> BoxFuture<'a, HostResult<Option<TaskBranch>>> {
        Box::pin(async move {
            let Some(group) = store::get(task)
                .await?
                .filter(|task| task.parent_id.is_none() && task.ended_at.is_none())
            else {
                return Ok(None);
            };
            let Some(binding) = store::task_instance(task).await? else {
                return Ok(None);
            };
            let Some(instance) = binding.instance_id else {
                return Ok(None);
            };
            // Restricted task copies use their reserved Instance name as their branch.
            Ok(host.instance(instance).await?.and_then(|instance| {
                (instance.project_id == group.project_id
                    && instance.restricted
                    && instance.status == "active"
                    && instance.branch.as_deref() == Some(&binding.name))
                .then_some(TaskBranch {
                    project: group.project_id,
                    name: binding.name,
                })
            }))
        })
    }

    fn approved<'a>(&'a self, task: i64, commit: &'a Commit) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(async move {
            let group = crate::tasks::find(task).await?;
            let blocked_for_approval = crate::pulls::blocked(&group)
                && !group.attention.as_ref().is_some_and(|attention| {
                    attention.reason == crate::model::AttentionReason::MergeRefused
                });
            if blocked_for_approval
                || group.merged_at.is_some()
                || group.status != "waiting_for_review"
                || !workflow::repair_allows_merge(task, commit).await?
            {
                return Ok(false);
            }
            Ok(approval(task, commit).await?.is_some())
        })
    }

    fn merge_target(&self, task: i64) -> BoxFuture<'_, HostResult<Option<TaskMergeTarget>>> {
        Box::pin(async move {
            let Some(group) = store::get(task)
                .await?
                .filter(|task| task.parent_id.is_none())
            else {
                return Ok(None);
            };
            Ok(Some(TaskMergeTarget {
                project: group.project_id,
                pull_request: publish::pull_request(task).await?,
            }))
        })
    }

    fn published_tasks(
        &self,
        project: i64,
        matching: TaskPublicationMatch,
    ) -> BoxFuture<'_, HostResult<Vec<(i64, u64)>>> {
        Box::pin(async move {
            let (number, commit, any) = match &matching {
                TaskPublicationMatch::Number(number) => (i64::try_from(*number).ok(), None, false),
                TaskPublicationMatch::Commit(commit) => (None, Some(commit.as_str()), false),
                // Only tasks still open: an ended task has nothing left to repair.
                TaskPublicationMatch::Any => (None, None, true),
                _ => return Ok(Vec::new()),
            };
            let rows = store::sql(
                "SELECT t.id, json_extract(p.pull_request, '$.number')
                 FROM task_publications p JOIN tasks t ON t.id = p.task_id
                 WHERE t.project_id = ?1 AND t.parent_id IS NULL
                   AND ((?2 IS NOT NULL AND json_extract(p.pull_request, '$.number') = ?2)
                     OR (?3 IS NOT NULL AND json_extract(p.pull_request, '$.commit') = ?3)
                     OR (?4 AND t.ended_at IS NULL))
                 ORDER BY t.id",
            )?
            .bind(project)
            .bind(number)
            .bind(commit)
            .bind(any)
            .select()
            .await
            .map_err(database_error)?;
            rows.iter()
                .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
                .collect::<laravel::Result<_>>()
                .map_err(database_error)
        })
    }

    fn published_projects(&self) -> BoxFuture<'_, HostResult<Vec<i64>>> {
        Box::pin(async move {
            store::sql(
                "SELECT DISTINCT t.project_id FROM task_publications p JOIN tasks t ON t.id = p.task_id
                 WHERE t.parent_id IS NULL AND t.ended_at IS NULL ORDER BY t.project_id",
            )?
            .select()
            .await
            .map_err(database_error)?
            .iter()
            .map(|row| row.try_get(0))
            .collect::<laravel::Result<_>>()
            .map_err(database_error)
        })
    }

    fn set_admission_refusal(
        &self,
        task: i64,
        reason: Option<String>,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            crate::tasks::transaction(async {
                // A changed refusal is a change of the task, so it starts the clock `task-insights` reads to call a
                // refusal stuck; recording the same refusal again keeps it.
                // The same refusal of a newly published commit is recorded as new for `crate::problem`, not for that clock.
                // One recorded before refusals named their commit gets it and keeps its time.
                let changed = store::sql(
                    "UPDATE tasks SET admission_refusal = ?2,
                         updated_at = CASE WHEN admission_refusal IS ?2 THEN updated_at ELSE ?3 END,
                         admission_refused_at = CASE WHEN ?2 IS NULL THEN NULL
                             WHEN admission_refusal IS ?2 AND admission_refused_head IS NULL
                             THEN COALESCE(admission_refused_at, ?3) ELSE ?3 END,
                         admission_refused_head = CASE WHEN ?2 IS NULL THEN NULL ELSE published.head END
                     FROM (SELECT (SELECT json_extract(pull_request, '$.commit') FROM task_publications
                                   WHERE task_id = ?1) AS head) AS published
                     WHERE id = ?1 AND parent_id IS NULL AND ended_at IS NULL
                       AND (admission_refusal IS NOT ?2
                            OR (?2 IS NOT NULL AND admission_refused_head IS NOT published.head))",
                )?
                .bind(task)
                .bind(reason.as_deref())
                .bind(store::ts(chrono::Utc::now()))
                .update()
                .await
                .map_err(database_error)?;
                if changed > 0 {
                    workflow::changed(task).await?;
                }
                Ok(())
            })
            .await
        })
    }

    fn admission_refusal(&self, task: i64) -> BoxFuture<'_, HostResult<Option<String>>> {
        Box::pin(async move {
            Ok(store::get(task)
                .await?
                .and_then(|task| task.admission_refusal))
        })
    }

    fn conflict_event(
        &self,
        host: Arc<dyn Host>,
        task: i64,
        number: u64,
        mergeable: Option<bool>,
    ) -> BoxFuture<'_, HostResult<ConflictCheck>> {
        Box::pin(conflict::event(host, task, number, mergeable))
    }

    fn admits_feedback<'a>(
        &'a self,
        task: i64,
        feedback: &'a GitHubFeedback,
    ) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(workflow::admits_feedback(task, feedback))
    }

    fn record_feedback(
        &self,
        task: i64,
        feedback: GitHubFeedback,
    ) -> BoxFuture<'_, HostResult<FeedbackAdmission>> {
        Box::pin(workflow::record_feedback(task, feedback))
    }

    fn dispatch_feedback<'a>(
        &'a self,
        host: &'a dyn Host,
        task: i64,
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(workflow::dispatch_feedback(host, task))
    }
}
