//! `delivery_revisions` on `GET /api/v1/tasks/{task}` for a top-level task: every revision Orbit published, oldest
//! first, each with its eight delivery stages.
//!
//! The read is strictly passive, like the rest of the evidence: it reads `task_published_revisions`, the review and
//! delivery handoffs, the saved workflow's reviewer turn, the Hub's checks, the remembered pull request state and the
//! task's own merge and deployment columns. It never asks GitHub and never wakes the task instance.
//!
//! Only the latest revision (`current`) has a live pull request, queue, merge, deployment, verification or preview; an
//! earlier one keeps its own review and checks. A stage that cannot apply says `not_applicable`, and a merged pull
//! request or a missing preview never implies a deployment or its verification. A merged task whose Project has no
//! production Instance keeps `deployment` and `verification` `pending`: nothing deployed it.
//!
//! A review or check without a record waits (`pending`) only on the current revision while it is open. Its review is
//! `active` only while an accepted reviewer turn works on that exact commit; the task's status alone never says so.

use chrono::{DateTime, Utc};
use orbit_extension::{Host, HostResult};
use orbit_hub_operations::task::{
    DeliveryStage, DeliveryStageState as State, DeliveryStages, TaskDeliveryRevision,
};

use crate::{
    database_error as db, model::TaskStatus, store::Row, store::sql, task_checks::UNCONFIGURED,
    tasks, workflow::Reviewing,
};

/// One row of `task_published_revisions`.
#[derive(Debug, Clone)]
struct Published {
    commit: String,
    pr_number: i64,
    pr_url: String,
    /// When the revision was published, as stored.
    at: String,
}

/// What `task_pull_state` remembers about the current revision's pull request.
#[derive(Debug, Clone, Default)]
struct PullState {
    failed_sha: Option<String>,
    failed_check: Option<String>,
    /// When a live read found every selected check of `failed_sha` green after the failure.
    recovered_at: Option<String>,
    dequeued_sha: Option<String>,
    dequeued_reason: Option<String>,
    open: bool,
}

impl PullState {
    /// When GitHub's checks of `commit` were found green after their recorded failure. An eviction for red CI is a
    /// failure of the merge group, which no green check of the head itself ends.
    fn recovered(&self, commit: &str) -> Option<&str> {
        let evicted = same_commit(self.dequeued_sha.as_deref(), commit)
            && matches!(
                self.dequeued_reason.as_deref(),
                Some("CI_FAILURE" | "CI_TIMEOUT")
            );
        self.recovered_at.as_deref().filter(|_| !evicted)
    }
}

/// The latest review receipt's verdict for a commit, and when it was recorded.
#[derive(Debug, Clone)]
struct ReviewFact {
    verdict: Option<String>,
    /// Which earlier approval counts for the commit, when it has no review of its own.
    carried: Option<String>,
    at: String,
}

/// The latest check the Hub ran on a delivered commit.
#[derive(Debug, Clone)]
struct CheckFact {
    status: String,
    summary: String,
    at: String,
}

/// The task-wide facts every revision's stages read.
#[derive(Debug, Clone, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is an independent recorded fact about the task"
)]
struct TaskFacts {
    cancelled: bool,
    ended: bool,
    running: bool,
    manual: bool,
    merged_at: Option<DateTime<Utc>>,
    merge_commit_sha: Option<String>,
    deployed_at: Option<DateTime<Utc>>,
    deploy_commit: Option<String>,
    deploy_release_id: Option<String>,
    deploy_outcome: Option<String>,
    admission_refusal: Option<String>,
    admission_refused_head: Option<String>,
    auto_merge: bool,
    preview_url: Option<String>,
    /// The review under way, whatever commit it is of.
    reviewing: Option<Reviewing>,
}

/// The published revisions of top-level task `task`, oldest first; empty before its first publication. `preview_url`
/// is the live preview the same read found (`interactive.preview.url`), if any.
pub(crate) async fn revisions(
    host: &dyn Host,
    task: &Row,
    preview_url: Option<String>,
) -> HostResult<Vec<TaskDeliveryRevision>> {
    let published = published(task.id).await?;
    let Some(latest) = published.last() else {
        return Ok(Vec::new());
    };
    let status = tasks::status_of(task)?;
    let facts = TaskFacts {
        cancelled: status == TaskStatus::Cancelled,
        ended: status.ended(),
        running: status == TaskStatus::Running,
        manual: task.mode.is_manual(),
        merged_at: task.merged_at,
        merge_commit_sha: task.deploy.merge_commit_sha.clone(),
        deployed_at: task.deploy.deployed_at,
        deploy_commit: task.deploy.commit.clone(),
        deploy_release_id: task.deploy.release_id.clone(),
        deploy_outcome: task.deploy.outcome.clone(),
        admission_refusal: task.admission_refusal.clone(),
        admission_refused_head: task.merge.refused_head.clone(),
        auto_merge: crate::pulls::auto_merge(host, task.project_id).await?,
        preview_url,
        // Read before the receipts below, so a verdict recorded in between is shown instead of a turn that just ended.
        reviewing: crate::workflow::reviewing(task.id).await?,
    };
    let pull = pull_state(task.project_id, latest.pr_number).await?;
    let count = published.len();
    let mut revisions = Vec::with_capacity(count);
    for (index, revision) in published.into_iter().enumerate() {
        let current = index + 1 == count;
        let review = review(task.id, &revision.commit).await?;
        let check = check(task.id, &revision.commit).await?;
        let stages = stages(
            &revision,
            current,
            &facts,
            current.then_some(pull.as_ref()).flatten(),
            review.as_ref(),
            check.as_ref(),
        );
        revisions.push(TaskDeliveryRevision {
            revision: u32::try_from(index + 1).unwrap_or(u32::MAX),
            commit: revision.commit.to_ascii_lowercase(),
            published_at: rfc3339(&revision.at),
            current,
            stages,
        });
    }
    Ok(revisions)
}

fn stage(state: State) -> DeliveryStage {
    DeliveryStage {
        state,
        detail: None,
        url: None,
        at: None,
    }
}

fn same_commit(recorded: Option<&str>, commit: &str) -> bool {
    recorded.is_some_and(|sha| sha.eq_ignore_ascii_case(commit))
}

fn time(t: Option<DateTime<Utc>>) -> Option<String> {
    t.map(|t| t.to_rfc3339())
}

/// A stored time as RFC 3339; a time this side cannot read is shown as stored.
fn rfc3339(stored: &str) -> String {
    DateTime::parse_from_str(stored, "%F %T%.f%:z")
        .or_else(|_| DateTime::parse_from_rfc3339(stored))
        .map_or_else(
            |_| stored.to_owned(),
            |t| t.with_timezone(&Utc).to_rfc3339(),
        )
}

/// Every stage of one revision, from recorded facts only. `pull` is the remembered pull request state, given for the
/// current revision only.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "`current` is the one per-revision flag; the rest are records"
)]
fn stages(
    revision: &Published,
    current: bool,
    facts: &TaskFacts,
    pull: Option<&PullState>,
    review: Option<&ReviewFact>,
    check: Option<&CheckFact>,
) -> DeliveryStages {
    let merged = facts.merged_at.is_some();
    // A pull request closed unmerged, as last read.
    let closed = pull.is_some_and(|p| !p.open);
    // The only revision whose missing review and checks can still come.
    let open = current && !facts.ended && !merged && !closed;
    // A merge recorded before the merge commit was kept is never deployed or verified.
    let undeployable = !current || facts.cancelled || (merged && facts.merge_commit_sha.is_none());

    let reviewing = facts
        .reviewing
        .as_ref()
        .filter(|turn| same_commit(Some(turn.commit.as_str()), &revision.commit));
    let review = match review {
        None if !open => stage(State::NotApplicable),
        None => reviewing.map_or_else(
            || stage(State::Pending),
            |turn| DeliveryStage {
                at: time(turn.accepted_at),
                ..stage(State::Active)
            },
        ),
        Some(fact) => {
            let state = match fact.verdict.as_deref() {
                Some("approved") => State::Passed,
                Some("changes_requested") => State::Failed,
                Some("blocked") => State::Blocked,
                _ => State::NotApplicable,
            };
            DeliveryStage {
                detail: fact.carried.clone(),
                at: (state != State::NotApplicable).then(|| rfc3339(&fact.at)),
                ..stage(state)
            }
        }
    };

    let red = pull.filter(|p| same_commit(p.failed_sha.as_deref(), &revision.commit));
    let checks = if let Some(red) = red {
        match red.recovered(&revision.commit) {
            Some(at) => DeliveryStage {
                at: Some(rfc3339(at)),
                ..stage(State::Passed)
            },
            None => DeliveryStage {
                detail: red.failed_check.clone(),
                ..stage(State::Failed)
            },
        }
    } else if let Some(fact) = check {
        let state = match fact.status.as_str() {
            "passed" => State::Passed,
            "failed" | "refused" | "error" => State::Failed,
            // Neither a pass nor a wait: `detail` has the warning.
            UNCONFIGURED => State::NotApplicable,
            _ => State::Pending,
        };
        DeliveryStage {
            detail: Some(fact.summary.clone()),
            at: Some(rfc3339(&fact.at)),
            ..stage(state)
        }
    } else if open {
        stage(State::Pending)
    } else {
        stage(State::NotApplicable)
    };

    let preview = match &facts.preview_url {
        Some(url) if facts.manual && current && !facts.ended => DeliveryStage {
            url: Some(url.clone()),
            ..stage(State::Active)
        },
        _ => stage(State::NotApplicable),
    };

    let pr = if !current {
        DeliveryStage {
            url: Some(revision.pr_url.clone()),
            ..stage(State::Superseded)
        }
    } else if merged {
        DeliveryStage {
            url: Some(revision.pr_url.clone()),
            at: time(facts.merged_at),
            ..stage(State::Passed)
        }
    } else if facts.cancelled || closed {
        DeliveryStage {
            url: Some(revision.pr_url.clone()),
            ..stage(State::Failed)
        }
    } else {
        DeliveryStage {
            url: Some(revision.pr_url.clone()),
            at: Some(rfc3339(&revision.at)),
            ..stage(State::Active)
        }
    };

    let dequeued = pull.filter(|p| same_commit(p.dequeued_sha.as_deref(), &revision.commit));
    let refusal = (!facts.running)
        .then_some(facts.admission_refusal.as_ref())
        .flatten()
        .filter(|_| {
            facts.admission_refused_head.is_none()
                || same_commit(facts.admission_refused_head.as_deref(), &revision.commit)
        });
    let queue = if !current {
        stage(State::Superseded)
    } else if merged {
        DeliveryStage {
            at: time(facts.merged_at),
            ..stage(State::Passed)
        }
    } else if facts.cancelled || !facts.auto_merge {
        stage(State::NotApplicable)
    } else if let Some(dequeued) = dequeued {
        DeliveryStage {
            detail: dequeued.dequeued_reason.clone(),
            ..stage(State::Blocked)
        }
    } else if let Some(refusal) = refusal {
        DeliveryStage {
            detail: Some(refusal.clone()),
            ..stage(State::Blocked)
        }
    } else {
        stage(State::Pending)
    };

    let merge = if !current {
        stage(State::Superseded)
    } else if merged {
        DeliveryStage {
            detail: facts.merge_commit_sha.clone(),
            at: time(facts.merged_at),
            ..stage(State::Passed)
        }
    } else if facts.cancelled {
        stage(State::NotApplicable)
    } else {
        stage(State::Pending)
    };

    let outcome = if merged {
        facts.deploy_outcome.as_deref()
    } else {
        None
    };
    let deployment = if undeployable {
        stage(State::NotApplicable)
    } else {
        match outcome {
            Some("verified") => DeliveryStage {
                detail: facts.deploy_release_id.clone(),
                at: time(facts.deployed_at),
                ..stage(State::Passed)
            },
            Some("failed" | "rolled_back") => DeliveryStage {
                detail: facts.deploy_release_id.clone(),
                ..stage(State::Failed)
            },
            Some("untracked") => stage(State::NotApplicable),
            // Unmerged, merged without a recorded deployment outcome, or a Project with no production Instance.
            _ => stage(State::Pending),
        }
    };

    let verification = if undeployable {
        stage(State::NotApplicable)
    } else {
        match outcome {
            Some("verified") if facts.deployed_at.is_some() => DeliveryStage {
                detail: facts.deploy_commit.clone(),
                at: time(facts.deployed_at),
                ..stage(State::Passed)
            },
            Some("failed" | "rolled_back") => DeliveryStage {
                detail: facts.deploy_commit.clone(),
                ..stage(State::Failed)
            },
            Some("untracked") => stage(State::NotApplicable),
            _ => stage(State::Pending),
        }
    };

    DeliveryStages {
        review,
        checks,
        preview,
        pr,
        queue,
        merge,
        deployment,
        verification,
    }
}

async fn published(task: i64) -> HostResult<Vec<Published>> {
    sql(
        "SELECT commit_sha, pr_number, pr_url, published_at FROM task_published_revisions
         WHERE task_id = ?1 ORDER BY id",
    )?
    .bind(task)
    .select()
    .await
    .map_err(db)?
    .iter()
    .map(|row| {
        Ok(Published {
            commit: row.try_get(0).map_err(db)?,
            pr_number: row.try_get(1).map_err(db)?,
            pr_url: row.try_get(2).map_err(db)?,
            at: row.try_get(3).map_err(db)?,
        })
    })
    .collect()
}

async fn pull_state(project: i64, pull_request: i64) -> HostResult<Option<PullState>> {
    let rows = sql(
        "SELECT failed_sha, failed_check, dequeued_sha, dequeued_reason, open, recovered_at FROM task_pull_state
         WHERE project_id = ?1 AND pull_request = ?2",
    )?
    .bind(project)
    .bind(pull_request)
    .select()
    .await
    .map_err(db)?;
    rows.first()
        .map(|row| {
            Ok(PullState {
                failed_sha: row.try_get(0).map_err(db)?,
                failed_check: row.try_get(1).map_err(db)?,
                dequeued_sha: row.try_get(2).map_err(db)?,
                dequeued_reason: row.try_get(3).map_err(db)?,
                open: row.try_get::<i64>(4).map_err(db)? != 0,
                recovered_at: row.try_get(5).map_err(db)?,
            })
        })
        .transpose()
}

async fn review(group: i64, commit: &str) -> HostResult<Option<ReviewFact>> {
    let rows = sql(
        "SELECT json_extract(receipt, '$.verdict'), created_at FROM task_handoffs
         WHERE task_id = ?1 AND kind = 'review' AND lower(commit_sha) = lower(?2)
         ORDER BY id DESC LIMIT 1",
    )?
    .bind(group)
    .bind(commit.to_owned())
    .select()
    .await
    .map_err(db)?;
    if let Some(row) = rows.first() {
        return Ok(Some(ReviewFact {
            verdict: row.try_get(0).map_err(db)?,
            carried: None,
            at: row.try_get(1).map_err(db)?,
        }));
    }
    Ok(crate::workflow::carry::evidence(group, commit)
        .await?
        .map(|(carried, at)| ReviewFact {
            verdict: Some("approved".into()),
            carried: Some(carried),
            at,
        }))
}

async fn check(group: i64, commit: &str) -> HostResult<Option<CheckFact>> {
    let rows = sql(
        "SELECT c.status, c.safe_summary, c.created_at FROM task_checks c
         JOIN task_handoffs h ON h.id = c.handoff_id
         WHERE c.task_id = ?1 AND h.kind = 'delivery' AND lower(c.commit_sha) = lower(?2)
         ORDER BY c.id DESC LIMIT 1",
    )?
    .bind(group)
    .bind(commit.to_owned())
    .select()
    .await
    .map_err(db)?;
    rows.first()
        .map(|row| {
            Ok(CheckFact {
                status: row.try_get(0).map_err(db)?,
                summary: row.try_get(1).map_err(db)?,
                at: row.try_get(2).map_err(db)?,
            })
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use State::{Active, Failed, NotApplicable, Passed, Pending, Superseded};

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const M: &str = "mmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmm";

    fn revision() -> Published {
        Published {
            commit: A.into(),
            pr_number: 7,
            pr_url: "https://github.com/o/r/pull/7".into(),
            at: "2026-12-20 10:00:00+00:00".into(),
        }
    }

    fn open_pull() -> PullState {
        PullState {
            open: true,
            ..PullState::default()
        }
    }

    fn auto() -> TaskFacts {
        TaskFacts {
            auto_merge: true,
            ..TaskFacts::default()
        }
    }

    fn merged(outcome: Option<&str>, merge_commit: Option<&str>) -> TaskFacts {
        TaskFacts {
            merged_at: Some(Utc::now()),
            merge_commit_sha: merge_commit.map(str::to_owned),
            deployed_at: (outcome == Some("verified")).then(Utc::now),
            deploy_commit: outcome.map(|_| "m".repeat(40)),
            deploy_release_id: outcome.map(|_| "hub_release:1".into()),
            deploy_outcome: outcome.map(str::to_owned),
            ..auto()
        }
    }

    fn states(s: &DeliveryStages) -> [State; 8] {
        [
            s.review.state,
            s.checks.state,
            s.preview.state,
            s.pr.state,
            s.queue.state,
            s.merge.state,
            s.deployment.state,
            s.verification.state,
        ]
    }

    #[test]
    fn an_open_revision_waits_and_a_missing_preview_is_not_applicable() {
        let s = stages(&revision(), true, &auto(), Some(&open_pull()), None, None);
        assert_eq!(
            states(&s),
            [
                Pending,
                Pending,
                NotApplicable,
                Active,
                Pending,
                Pending,
                Pending,
                Pending
            ]
        );
        assert_eq!(s.pr.url.as_deref(), Some("https://github.com/o/r/pull/7"));
        assert!(s.pr.at.is_some());
        for waiting in [&s.review, &s.checks] {
            assert_eq!(
                (&waiting.detail, &waiting.url, &waiting.at),
                (&None, &None, &None)
            );
        }

        // Nothing can come any more for a superseded, closed, merged, cancelled or otherwise ended one, also while the
        // saved workflow still names a reviewer on the commit.
        let reviewing = || {
            Some(Reviewing {
                commit: orbit_proto::instance_check::Commit::parse(A).unwrap(),
                accepted_at: None,
            })
        };
        let live = |facts: TaskFacts| TaskFacts {
            reviewing: reviewing(),
            ..facts
        };
        let ended = |cancelled| TaskFacts {
            cancelled,
            ended: true,
            ..auto()
        };
        let closed = PullState::default();
        let open = open_pull();
        for (current, facts, pull) in [
            (false, auto(), None),
            (true, auto(), Some(&closed)),
            (true, merged(None, Some(M)), Some(&open)),
            (true, ended(true), Some(&open)),
            (true, ended(false), Some(&open)),
        ] {
            for facts in [facts.clone(), live(facts)] {
                let s = stages(&revision(), current, &facts, pull, None, None);
                assert_eq!(
                    (s.review.state, s.checks.state),
                    (NotApplicable, NotApplicable),
                    "{current} {facts:?} {pull:?}"
                );
            }
        }
        let s = stages(&revision(), true, &live(auto()), Some(&open), None, None);
        assert_eq!((s.review.state, s.checks.state), (Active, Pending));
    }

    #[test]
    fn a_merge_without_a_verified_deployment_never_implies_one() {
        let s = stages(&revision(), true, &merged(None, Some(M)), None, None, None);
        assert_eq!(s.merge.state, State::Passed);
        assert_eq!(s.merge.detail.as_deref(), Some(M));
        assert_eq!(s.pr.state, State::Passed);
        assert_eq!(s.queue.state, State::Passed);
        assert_eq!(s.deployment.state, State::Pending);
        assert_eq!(s.verification.state, State::Pending);
        // An open pull request state left over does not keep the checks pending once merged.
        assert_eq!(s.checks.state, State::NotApplicable);
    }

    #[test]
    fn deployment_outcomes_map_to_deployment_and_verification() {
        let s = stages(
            &revision(),
            true,
            &merged(Some("verified"), Some(M)),
            None,
            None,
            None,
        );
        assert_eq!(s.deployment.state, State::Passed);
        assert_eq!(s.deployment.detail.as_deref(), Some("hub_release:1"));
        assert_eq!(s.verification.state, State::Passed);
        assert!(s.verification.at.is_some());
        for outcome in ["failed", "rolled_back"] {
            let s = stages(
                &revision(),
                true,
                &merged(Some(outcome), Some(M)),
                None,
                None,
                None,
            );
            assert_eq!(
                (s.deployment.state, s.verification.state),
                (State::Failed, State::Failed)
            );
        }
        // A pure non-Hub merge is neither deployed nor verified by a Hub release.
        let untracked = TaskFacts {
            deploy_commit: None,
            deploy_release_id: None,
            ..merged(Some("untracked"), Some(M))
        };
        let s = stages(&revision(), true, &untracked, None, None, None);
        assert_eq!(
            (s.deployment.state, s.verification.state),
            (State::NotApplicable, State::NotApplicable)
        );
        // A verified outcome without its deployment time is not a verification.
        let mut facts = merged(Some("verified"), Some(M));
        facts.deployed_at = None;
        let s = stages(&revision(), true, &facts, None, None, None);
        assert_eq!(s.verification.state, State::Pending);
        // A legacy merge with no merge commit is never deployed.
        let s = stages(&revision(), true, &merged(None, None), None, None, None);
        assert_eq!(s.merge.state, State::Passed);
        assert_eq!(
            (s.deployment.state, s.verification.state),
            (State::NotApplicable, State::NotApplicable)
        );
    }

    #[test]
    fn a_cancelled_task_and_a_closed_pull_request() {
        let facts = TaskFacts {
            cancelled: true,
            ended: true,
            ..auto()
        };
        let s = stages(&revision(), true, &facts, Some(&open_pull()), None, None);
        assert_eq!(
            states(&s)[3..],
            [
                Failed,
                NotApplicable,
                NotApplicable,
                NotApplicable,
                NotApplicable
            ]
        );
        let closed = PullState::default();
        let s = stages(&revision(), true, &auto(), Some(&closed), None, None);
        assert_eq!((s.pr.state, s.checks.state), (Failed, NotApplicable));
        assert_eq!(s.queue.state, Pending);
    }

    #[test]
    fn the_queue_reads_auto_merge_dequeues_and_admission_refusals() {
        let off = TaskFacts::default();
        let s = stages(&revision(), true, &off, Some(&open_pull()), None, None);
        assert_eq!(s.queue.state, State::NotApplicable);

        let dequeued = PullState {
            dequeued_sha: Some(A.to_uppercase()),
            dequeued_reason: Some("manual".into()),
            ..open_pull()
        };
        let s = stages(&revision(), true, &auto(), Some(&dequeued), None, None);
        assert_eq!(s.queue.state, State::Blocked);
        assert_eq!(s.queue.detail.as_deref(), Some("manual"));

        let other = PullState {
            dequeued_sha: Some("b".repeat(40)),
            ..open_pull()
        };
        let s = stages(&revision(), true, &auto(), Some(&other), None, None);
        assert_eq!(s.queue.state, State::Pending);

        let refused = TaskFacts {
            admission_refusal: Some("tasks.pr_merge.red".into()),
            admission_refused_head: Some(A.into()),
            ..auto()
        };
        let s = stages(&revision(), true, &refused, Some(&open_pull()), None, None);
        assert_eq!(s.queue.state, State::Blocked);
        assert_eq!(s.queue.detail.as_deref(), Some("tasks.pr_merge.red"));

        let stale_head = TaskFacts {
            admission_refusal: Some("tasks.pr_merge.conflict".into()),
            admission_refused_head: Some("b".repeat(40)),
            ..auto()
        };
        let s = stages(
            &revision(),
            true,
            &stale_head,
            Some(&open_pull()),
            None,
            None,
        );
        assert_eq!(s.queue.state, State::Pending);
        assert_eq!(s.queue.detail, None);

        let recovering = TaskFacts {
            running: true,
            admission_refusal: Some("tasks.pr_merge.conflict".into()),
            admission_refused_head: Some(A.into()),
            ..auto()
        };
        let s = stages(
            &revision(),
            true,
            &recovering,
            Some(&open_pull()),
            None,
            None,
        );
        assert_eq!(s.queue.state, State::Pending);
        assert_eq!(s.queue.detail, None);
    }

    #[test]
    fn review_and_checks_read_their_records() {
        let review = |verdict: &str| ReviewFact {
            carried: None,
            verdict: Some(verdict.into()),
            at: "2026-12-20 10:00:00+00:00".into(),
        };
        let check = |status: &str| CheckFact {
            status: status.into(),
            summary: "s".into(),
            at: "2026-12-20 10:00:00+00:00".into(),
        };
        for (verdict, state) in [
            ("approved", State::Passed),
            ("changes_requested", State::Failed),
            ("blocked", State::Blocked),
        ] {
            let s = stages(
                &revision(),
                true,
                &auto(),
                None,
                Some(&review(verdict)),
                None,
            );
            assert_eq!(s.review.state, state);
        }
        assert_eq!(
            stages(
                &revision(),
                true,
                &auto(),
                None,
                Some(&review("approved")),
                None
            )
            .review
            .at
            .as_deref(),
            Some("2026-12-20T10:00:00+00:00")
        );
        for (status, state) in [
            ("passed", State::Passed),
            ("failed", State::Failed),
            ("refused", State::Failed),
            ("error", State::Failed),
            ("unverified", State::Pending),
            ("unconfigured", State::NotApplicable),
        ] {
            let s = stages(
                &revision(),
                false,
                &auto(),
                None,
                None,
                Some(&check(status)),
            );
            assert_eq!(s.checks.state, state);
            // The warning of an unconfigured check is its summary.
            assert_eq!(s.checks.detail, Some(check(status).summary));
        }
        // A red GitHub check on the current head wins over a green Hub check.
        let red = PullState {
            failed_sha: Some(A.into()),
            failed_check: Some("ci / test".into()),
            ..open_pull()
        };
        for status in ["passed", "unconfigured"] {
            let s = stages(
                &revision(),
                true,
                &auto(),
                Some(&red),
                None,
                Some(&check(status)),
            );
            assert_eq!(s.checks.state, State::Failed);
            assert_eq!(s.checks.detail.as_deref(), Some("ci / test"));
        }

        // A green rerun of that head passes, whatever the Hub's own check of a repeated delivery said.
        let recovered = PullState {
            recovered_at: Some("2026-12-20T11:00:00.000000Z".into()),
            ..red
        };
        let checks = |pull: &PullState, status: &str| {
            let check = check(status);
            stages(&revision(), true, &auto(), Some(pull), None, Some(&check)).checks
        };
        for status in ["passed", "refused", "unconfigured"] {
            let shown = checks(&recovered, status);
            assert_eq!((shown.state, shown.detail), (State::Passed, None));
            assert_eq!(shown.at.as_deref(), Some("2026-12-20T11:00:00+00:00"));
        }
        // GitHub evicting the green head for red CI on its merge group is no recovery. Any other dequeue is.
        for (reason, state) in [
            ("CI_FAILURE", State::Failed),
            ("CI_TIMEOUT", State::Failed),
            ("MANUAL", State::Passed),
        ] {
            let evicted = PullState {
                dequeued_sha: Some(A.into()),
                dequeued_reason: Some(reason.into()),
                ..recovered.clone()
            };
            assert_eq!(checks(&evicted, "passed").state, state, "{reason}");
        }
    }

    #[test]
    fn an_earlier_revision_is_superseded_and_keeps_its_review_and_checks() {
        let review = ReviewFact {
            carried: None,
            verdict: Some("approved".into()),
            at: "2026-12-20 10:00:00+00:00".into(),
        };
        let check = CheckFact {
            status: "passed".into(),
            summary: "s".into(),
            at: "2026-12-20 10:00:00+00:00".into(),
        };
        let facts = TaskFacts {
            manual: true,
            preview_url: Some("https://p.example".into()),
            ..merged(Some("verified"), Some(M))
        };
        let s = stages(
            &revision(),
            false,
            &facts,
            None,
            Some(&review),
            Some(&check),
        );
        assert_eq!(
            states(&s),
            [
                Passed,
                Passed,
                NotApplicable,
                Superseded,
                Superseded,
                Superseded,
                NotApplicable,
                NotApplicable
            ]
        );
        // The current one of a live manual task shows its preview.
        let facts = TaskFacts {
            manual: true,
            preview_url: Some("https://p.example".into()),
            ..auto()
        };
        let s = stages(&revision(), true, &facts, None, None, None);
        assert_eq!(s.preview.state, Active);
        assert_eq!(s.preview.url.as_deref(), Some("https://p.example"));
    }

    async fn run(statement: &'static str, args: &[&str]) {
        let mut query = sql(statement).unwrap();
        for arg in args {
            query = query.bind((*arg).to_owned());
        }
        query.statement().await.unwrap();
    }

    /// The review and check lookups compare commits case-insensitively and take the latest record, and a check counts
    /// only on a delivery handoff.
    #[laravel::test(app = crate::tests::app)]
    async fn the_latest_review_and_delivery_check_of_a_commit(_app: laravel::Application) {
        run("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')", &[]).await;
        let task = crate::store::insert(
            &crate::store::New {
                parent: None,
                objectives: None,
                project_id: 1,
                title: "t",
                brief: "b",
                status: "waiting_for_review",
                issue: None,
                runner: None,
                mode: None,
                owner: None,
                ready_at: None,
            },
            Utc::now(),
        )
        .await
        .unwrap();
        assert_eq!(task, 1);
        let upper = A.to_uppercase();
        run("INSERT INTO task_agents (id, task_id, scope_id, role, scope, provider, model, effort, state, created_at)
             VALUES (1, 1, 1, 'reviewer', 'per_task_group', 'p', 'm', 'e', 'idle', '2026-12-20 09:00:00+00:00')", &[]).await;
        for (id, kind, commit, receipt) in [
            ("1", "delivery", A, "{}"),
            ("2", "review", A, r#"{"verdict": "changes_requested"}"#),
            ("3", "review", upper.as_str(), r#"{"verdict": "approved"}"#),
            (
                "4",
                "review",
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                r#"{"verdict": "blocked"}"#,
            ),
        ] {
            run("INSERT INTO task_handoffs (id, task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
                 VALUES (?1, 1, 1, 1, ?1, ?2, ?3, ?4, '2026-12-20 10:00:00+00:00')", &[id, kind, commit, receipt]).await;
        }
        for (handoff, status) in [("1", "failed"), ("1", "passed"), ("2", "error")] {
            run("INSERT INTO task_checks
                 (task_id, work_id, handoff_id, operation_id, kind, commit_sha, status, safe_summary, created_at)
                 VALUES (1, 1, ?1, 'op-' || ?3, 'command', ?2, ?3, 's', '2026-12-20 10:00:00+00:00')", &[handoff, &upper, status]).await;
        }

        // A head without a review of its own shows the approval that was carried to it, and where it comes from.
        let carried = "d".repeat(40);
        assert!(review(task, &carried).await.unwrap().is_none());
        run("INSERT INTO task_approval_carries (task_id, pull_request, review_handoff_id, objectives_sha256, source,
                 approved_head, previous_head, published_base, candidate_head, target_branch, kind, approved_base, candidate_base,
                 target_head, created_at)
             VALUES (1, 7, 3, 'x', 'push', ?1, ?1, 'old', ?2, 'main', 'merge', 'old', 'new', 'tip', '2026-12-20 11:00:00+00:00')",
            &[A, &carried]).await;
        let fact = review(task, &carried).await.unwrap().unwrap();
        let shown = stages(&revision(), true, &auto(), None, Some(&fact), None).review;
        assert_eq!(shown.state, Passed);
        assert_eq!(shown.at.as_deref(), Some("2026-12-20T11:00:00+00:00"));
        assert_eq!(
            shown.detail.unwrap(),
            format!(
                "Approval of {A} (review handoff 3) carried from {A} over a clean merge of main at new"
            )
        );

        let fact = review(task, A).await.unwrap().unwrap();
        assert_eq!(fact.verdict.as_deref(), Some("approved"));
        // The review handoff's check is not a delivery check; the latest delivery check passed.
        assert_eq!(check(task, A).await.unwrap().unwrap().status, "passed");
        assert!(review(task, &"c".repeat(40)).await.unwrap().is_none());
        assert!(check(task, &"b".repeat(40)).await.unwrap().is_none());
        assert!(published(task).await.unwrap().is_empty());
        assert!(pull_state(1, 7).await.unwrap().is_none());
    }
}
