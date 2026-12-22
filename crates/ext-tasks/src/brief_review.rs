//! Brief versions and brief-review verdicts.
//!
//! Every top-level task has immutable, numbered snapshots of its brief in `task_brief_versions`: its title, brief, own
//! deliverables, and its subtasks' ids, titles, briefs and deliverables in position order. Creating a task records
//! version 1, and every write that changes any of that records the next version in the same transaction ([`record`]).
//! A write that changes nothing of it (a runner, a status move) records no version.
//!
//! A verdict in `task_brief_reviews` is bound to one exact version. A verdict naming any version but the current one
//! is refused as stale ([`submit`]), and the review state of a task is the latest verdict on its current version only
//! ([`state`]), so an approval never carries over to an edited brief.
//!
//! System-authored briefs carry a system approval of their own version: `system:create_ready` for task groups the
//! Gateway creates ready (`TaskGroups::create_ready`) and `system:github_feedback` for a fix-up subtask appended from
//! trusted feedback. Tasks already in `todo` when versions were introduced carry a grandfathered
//! `migrated_legacy_todo` approval of version 1.

use chrono::{DateTime, Utc};
use orbit_extension::{HostResult, Refusal};
use serde::Serialize;
use serde_json::{Value, json};

use crate::store::{self, sql, ts};

/// The reviewer of the approval `TaskGroups::create_ready` records with the group it creates.
pub(crate) const CREATE_READY: &str = "system:create_ready";
/// The reviewer of the approval recorded with a fix-up subtask from trusted GitHub feedback.
pub(crate) const GITHUB_FEEDBACK: &str = "system:github_feedback";
/// The reviewer of the grandfathered approval of a task already in `todo` when brief versions were introduced.
const LEGACY_TODO: &str = "migrated_legacy_todo";

const REVIEWER_MAX: usize = 200;
const FINDINGS_MAX: usize = 8000;

/// A brief reviewer's verdict on one brief version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum BriefVerdict {
    /// The brief is ready for its first turn.
    Approved,
    /// The brief needs changes before it runs.
    ChangesRequested,
}

impl BriefVerdict {
    /// The stored and shown name of the verdict.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::ChangesRequested => "changes_requested",
        }
    }
}

impl std::str::FromStr for BriefVerdict {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "approved" => Ok(Self::Approved),
            "changes_requested" => Ok(Self::ChangesRequested),
            _ => Err("must be approved or changes_requested".to_owned()),
        }
    }
}

/// Records the task's brief as its next version when it differs from the current one, and answers the current version
/// number. The caller owns the transaction of the write that changed the brief.
pub(crate) async fn record(task: i64, now: DateTime<Utc>) -> Result<i64, Refusal> {
    // The snapshot expression matches the migration's backfill, so an unchanged brief compares equal.
    sql("INSERT INTO task_brief_versions (task_id, version, snapshot, created_at)
         SELECT t.id,
             coalesce((SELECT max(version) FROM task_brief_versions WHERE task_id = t.id), 0) + 1,
             json_object(
                 'title', t.title,
                 'brief', t.brief,
                 'deliverables', json(t.deliverables),
                 'subtasks', (
                     SELECT json_group_array(json_object(
                         'id', s.id, 'title', s.title, 'brief', s.brief, 'deliverables', json(s.deliverables)))
                     FROM (SELECT id, title, brief, deliverables FROM tasks
                           WHERE parent_id = t.id ORDER BY position, id) s)) AS snapshot,
             ?2
         FROM tasks t
         WHERE t.id = ?1 AND t.parent_id IS NULL
           AND snapshot IS NOT (SELECT snapshot FROM task_brief_versions
                                WHERE task_id = t.id ORDER BY version DESC LIMIT 1)")?
    .bind(task)
    .bind(ts(now))
    .statement()
    .await
    .map_err(store::Error::from)?;
    current(task).await?.ok_or_else(|| {
        crate::database_error(laravel::Error::msg(format!(
            "task {task} has no brief version: it is not a top-level task"
        )))
    })
}

/// The task's current brief version, or none for a subtask or a task that does not exist.
pub(crate) async fn current(task: i64) -> store::Result<Option<i64>> {
    Ok(
        sql("SELECT max(version) FROM task_brief_versions WHERE task_id = ?1")?
            .bind(task)
            .scalar::<Option<i64>>()
            .await?
            .flatten(),
    )
}

/// Records `verdict` on `version` only while it is the task's current version; answers whether it did.
pub(crate) async fn insert(
    task: i64,
    version: i64,
    verdict: BriefVerdict,
    reviewer: &str,
    findings: Option<&str>,
    now: DateTime<Utc>,
) -> store::Result<bool> {
    // One statement, so an edit that lands in between can never leave a verdict on a stale version.
    let id = sql(
        "INSERT INTO task_brief_reviews (task_id, version, verdict, reviewer, findings, created_at)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6
         WHERE ?2 = (SELECT max(version) FROM task_brief_versions WHERE task_id = ?1)
         RETURNING id",
    )?
    .bind(task)
    .bind(version)
    .bind(verdict.as_str())
    .bind(reviewer)
    .bind(findings)
    .bind(ts(now))
    .insert_returning_id()
    .await?;
    Ok(id.is_some())
}

/// Approves the task's current `version` on behalf of the system `reviewer`, in the caller's transaction.
pub(crate) async fn approve(
    task: i64,
    version: i64,
    reviewer: &str,
    now: DateTime<Utc>,
) -> Result<(), Refusal> {
    if insert(task, version, BriefVerdict::Approved, reviewer, None, now).await? {
        Ok(())
    } else {
        Err(stale(task, version, current(task).await?))
    }
}

fn stale(task: i64, version: i64, current: Option<i64>) -> Refusal {
    let Some(current) = current else {
        return Refusal::new(404, "not_found", format!("task {task} not found"));
    };
    Refusal::new(
        409,
        "tasks.brief_review_stale",
        format!("Brief version {version} is not the current brief of task {task}: review version {current}."),
    )
    .with_details(json!({"task_id": task, "version": version, "current_version": current}))
}

/// The code of every refusal for a brief that lacks an approval of its current version.
pub(crate) const REQUIRED: &str = "tasks.brief_review_required";

/// The refusal for a task whose current brief version carries no approval.
pub(crate) fn required(task: i64, state: &State) -> Refusal {
    let status = match &state.verdict {
        None => "pending",
        Some(v) => v.verdict.as_str(),
    };
    let message = match state.version {
        Some(version) => format!(
            "Brief version {version} of task {task} is {status}: approve it with task:brief-review before its first turn."
        ),
        None => format!(
            "Task {task} has no reviewed brief version: approve it with task:brief-review before its first turn."
        ),
    };
    Refusal::conflict(REQUIRED, message)
        .with_details(json!({"task_id": task, "version": state.version, "state": status}))
}

/// Refuses `tasks.brief_review_required` (409) unless the latest verdict on the task's current brief version approves
/// it. An approval of any older version never counts. Read in the caller's transaction, so a check inside the
/// transaction that queues or binds a start sees every edit committed before it.
pub(crate) async fn require(task: i64) -> Result<(), Refusal> {
    let state = state(task).await?;
    if state.approved() {
        Ok(())
    } else {
        Err(required(task, &state))
    }
}

/// A verdict as a reviewer submits it.
#[derive(Debug, Clone)]
pub struct VerdictSubmission {
    /// The exact brief version the reviewer read.
    pub version: i64,
    /// The reviewer's verdict on that version.
    pub verdict: BriefVerdict,
    /// Who reviewed this version.
    pub reviewer: String,
    /// What the reviewer found, required with `changes_requested`.
    pub findings: Option<String>,
}

impl VerdictSubmission {
    /// Applies the verdict rules every reviewer's submission obeys: a reviewer of 1 to 200 characters, trimmed findings
    /// of at most 8000 characters, findings with `changes_requested`, and a version from 1.
    ///
    /// # Errors
    ///
    /// Refuses with `validation_failed` (422) for a submission that breaks one.
    pub(crate) fn normalized(self) -> Result<Self, Refusal> {
        let reviewer = crate::trim_text(&self.reviewer).to_owned();
        if reviewer.is_empty() || reviewer.chars().count() > REVIEWER_MAX {
            return Err(crate::validation(format!(
                "reviewer: must hold 1 to {REVIEWER_MAX} characters"
            )));
        }
        let findings = self
            .findings
            .map(|f| crate::trim_text(&f).to_owned())
            .filter(|f| !f.is_empty());
        if findings
            .as_ref()
            .is_some_and(|f| f.chars().count() > FINDINGS_MAX)
        {
            return Err(crate::validation(format!(
                "findings: must hold at most {FINDINGS_MAX} characters"
            )));
        }
        if self.verdict == BriefVerdict::ChangesRequested && findings.is_none() {
            return Err(crate::validation(
                "findings: are required when the verdict is changes_requested",
            ));
        }
        if self.version < 1 {
            return Err(crate::validation("version: must be a whole number from 1"));
        }
        Ok(Self {
            version: self.version,
            verdict: self.verdict,
            reviewer,
            findings,
        })
    }

    /// Reads `task:brief-review`'s body: `version`, `verdict`, `reviewer` and, with `changes_requested`, `findings`.
    /// The `system:` reviewers and `migrated_legacy_todo` are the Gateway's own, so a caller can never name them.
    ///
    /// # Errors
    ///
    /// Refuses with `validation_failed` (422) for a body that is not such an object.
    pub fn parse(body: &Value) -> Result<Self, Refusal> {
        let Some(map) = body.as_object() else {
            return Err(crate::validation("body: must be a JSON object"));
        };
        let mut errors = Vec::new();
        if let Some(unknown) = map
            .keys()
            .find(|k| !matches!(k.as_str(), "version" | "verdict" | "reviewer" | "findings"))
        {
            errors.push(format!("{unknown}: is not a task:brief-review field"));
        }
        let version = match map.get("version") {
            Some(v) => v.as_i64().filter(|v| *v >= 1),
            None => None,
        };
        if version.is_none() {
            errors.push(
                "version: must be the brief version reviewed, a whole number from 1".to_owned(),
            );
        }
        let verdict = map
            .get("verdict")
            .and_then(Value::as_str)
            .and_then(|v| v.parse::<BriefVerdict>().ok());
        if verdict.is_none() {
            errors.push("verdict: must be approved or changes_requested".to_owned());
        }
        let reviewer = map.get("reviewer").and_then(Value::as_str);
        match reviewer.map(crate::trim_text) {
            None => errors.push("reviewer: must be a string".to_owned()),
            Some(r) if r.starts_with("system:") || r == LEGACY_TODO => {
                errors.push(format!("reviewer: {r} is reserved for the Gateway"));
            }
            Some(_) => {}
        }
        let findings = match map.get("findings") {
            None | Some(Value::Null) => None,
            Some(Value::String(f)) => Some(f.clone()),
            Some(_) => {
                errors.push("findings: must be a string or null".to_owned());
                None
            }
        };
        if !errors.is_empty() {
            return Err(crate::validation(errors.join("; ")));
        }
        let (Some(version), Some(verdict), Some(reviewer)) = (version, verdict, reviewer) else {
            unreachable!("every missing field added an error");
        };
        Ok(Self {
            version,
            verdict,
            reviewer: reviewer.to_owned(),
            findings,
        })
    }
}

/// Records a brief-review verdict on a task's current brief version, and answers the task's review state.
///
/// # Errors
///
/// Refuses with `tasks.brief_review_stale` (409) when `submission.version` is not the task's current version, so a
/// verdict on a brief edited after the reviewer read it is never stored; with `not_found` (404) for a missing task,
/// `tasks.not_a_task` (409) for a subtask, and `validation_failed` (422) for an invalid submission.
pub async fn submit(task: i64, submission: VerdictSubmission) -> HostResult<Value> {
    let VerdictSubmission {
        version,
        verdict,
        reviewer,
        findings,
    } = submission.normalized()?;
    crate::tasks::transaction(async {
        let row = crate::tasks::find(task).await?;
        if row.parent_id.is_some() {
            return Err(Refusal::conflict(
                "tasks.not_a_task",
                "A brief review is of a task; its subtasks are part of its brief.",
            ));
        }
        if !insert(
            task,
            version,
            verdict,
            &reviewer,
            findings.as_deref(),
            Utc::now(),
        )
        .await?
        {
            return Err(stale(task, version, current(task).await?));
        }
        crate::tasks::publish(crate::tasks::UPDATED, task).await?;
        if verdict == BriefVerdict::Approved {
            promote_after_commit(task).await?;
        }
        Ok(view(&state(task).await?))
    })
    .await
}

/// A refusal of the move must not undo the verdict or the reservation.
pub(crate) async fn promote_after_commit(task: i64) -> HostResult<()> {
    laravel::db::after_commit(move || async move {
        promote(task).await;
        Ok(())
    })
    .await
    .map_err(crate::database_error)
}

pub(crate) async fn recover_requested() -> HostResult<()> {
    for task in store::requested_backlog().await? {
        promote(task).await;
    }
    Ok(())
}

pub(crate) async fn promote(task: i64) {
    if let Err(error) = crate::tasks::transaction(async {
        if store::get(task)
            .await?
            .is_some_and(|row| row.parent_id.is_none() && row.status == "backlog")
            && store::task_instance(task)
                .await?
                .is_some_and(|b| b.requested && b.instance_id.is_none())
            && state(task).await?.approved()
        {
            crate::tasks::promote_requested(task).await?;
        }
        Ok(())
    })
    .await
    {
        tracing::warn!(
            task,
            code = error.code,
            "Requested start remains in backlog"
        );
    }
}

/// One stored verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Review {
    pub version: i64,
    pub verdict: BriefVerdict,
    pub reviewer: String,
    pub findings: Option<String>,
    pub created_at: String,
}

/// A task's current brief version and the latest verdict on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct State {
    /// None only for a task that has no recorded version.
    pub version: Option<i64>,
    /// The latest verdict on `version`; verdicts on older versions never count.
    pub verdict: Option<Review>,
}

impl State {
    /// Whether the current brief version is approved.
    pub(crate) fn approved(&self) -> bool {
        self.verdict
            .as_ref()
            .is_some_and(|v| v.verdict == BriefVerdict::Approved)
    }
}

/// The task's review state.
pub(crate) async fn state(task: i64) -> store::Result<State> {
    let version = current(task).await?;
    let Some(version) = version else {
        return Ok(State {
            version: None,
            verdict: None,
        });
    };
    let verdict = sql(
        "SELECT verdict, reviewer, findings, created_at FROM task_brief_reviews
         WHERE task_id = ?1 AND version = ?2 ORDER BY id DESC LIMIT 1",
    )?
    .bind(task)
    .bind(version)
    .select_one()
    .await?
    .map(|r| -> store::Result<Review> {
        let text: String = r.try_get(0)?;
        Ok(Review {
            version,
            verdict: text
                .parse()
                .map_err(|e| laravel::Error::msg(format!("stored brief verdict {text:?}: {e}")))?,
            reviewer: r.try_get(1)?,
            findings: r.try_get(2)?,
            created_at: r.try_get(3)?,
        })
    })
    .transpose()?;
    Ok(State {
        version: Some(version),
        verdict,
    })
}

/// `brief_review` on a task: its current version, `pending`, `approved` or `changes_requested`, and the verdict.
pub(crate) fn view(state: &State) -> Value {
    let status = match &state.verdict {
        None => "pending",
        Some(v) => v.verdict.as_str(),
    };
    json!({
        "version": state.version,
        "state": status,
        "verdict": state.verdict.as_ref().map(|v| json!({
            "version": v.version,
            "verdict": v.verdict,
            "reviewer": v.reviewer,
            "findings": v.findings,
            "created_at": v.created_at,
        })),
    })
}

/// Records the current brief version of a task a test inserted directly and approves it, as a reviewer would.
#[cfg(test)]
pub(crate) async fn approve_for_test(task: i64) {
    let now = Utc::now();
    let version = record(task, now).await.unwrap();
    assert!(
        insert(
            task,
            version,
            BriefVerdict::Approved,
            "test-reviewer",
            None,
            now
        )
        .await
        .unwrap()
    );
}

#[cfg(test)]
mod tests {
    use laravel::Application;
    use serde_json::json;

    use super::*;
    use crate::tasks;

    // The Host the workflow tests bind receives the live events task writes publish.

    async fn project() {
        sql("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
            .unwrap()
            .statement()
            .await
            .unwrap();
    }

    fn review(id: &str) -> Value {
        json!([{"id": id, "type": "review", "description": "Confirm the outcome."}])
    }

    async fn create(body: Value) -> i64 {
        tasks::create(None, &body).await.unwrap()["id"]
            .as_i64()
            .unwrap()
    }

    fn submission(version: i64, verdict: BriefVerdict) -> VerdictSubmission {
        VerdictSubmission {
            version,
            verdict,
            reviewer: "brief-reviewer".into(),
            findings: (verdict == BriefVerdict::ChangesRequested).then(|| "Name the file.".into()),
        }
    }

    async fn shown(task: i64) -> Value {
        tasks::show(task).await.unwrap()["brief_review"].clone()
    }

    #[laravel::test(app = crate::workflow::wake_tests::app)]
    async fn brief_review_version_increments_on_edit(_app: Application) {
        project().await;
        let task = create(
            json!({"project_id": 1, "title": "t", "brief": "b", "deliverables": review("one")}),
        )
        .await;
        assert_eq!(current(task).await.unwrap(), Some(1));
        assert_eq!(
            shown(task).await,
            json!({"version": 1, "state": "pending", "verdict": null})
        );

        tasks::update(task, &json!({"brief": "b2"})).await.unwrap();
        assert_eq!(current(task).await.unwrap(), Some(2));
        tasks::update(task, &json!({"deliverables": review("two")}))
            .await
            .unwrap();
        assert_eq!(current(task).await.unwrap(), Some(3));
        tasks::update(task, &json!({"title": "t2"})).await.unwrap();
        assert_eq!(current(task).await.unwrap(), Some(4));

        // A write that leaves the brief as it was records no version.
        tasks::update(task, &json!({"brief": "b2"})).await.unwrap();
        assert_eq!(current(task).await.unwrap(), Some(4));

        // Each version is an immutable snapshot of its brief.
        let snapshots: Vec<String> =
            sql("SELECT snapshot FROM task_brief_versions WHERE task_id = ?1 ORDER BY version")
                .unwrap()
                .bind(task)
                .select()
                .await
                .unwrap()
                .iter()
                .map(|r| r.try_get(0).unwrap())
                .collect();
        assert_eq!(snapshots.len(), 4);
        let first: Value = serde_json::from_str(&snapshots[0]).unwrap();
        assert_eq!(first["brief"], "b");
        assert_eq!(first["deliverables"][0]["id"], "one");
        let last: Value = serde_json::from_str(&snapshots[3]).unwrap();
        assert_eq!(
            (last["title"].as_str(), last["brief"].as_str()),
            (Some("t2"), Some("b2"))
        );

        // An approval of the current version is shown, and the next edit leaves the new version pending.
        submit(task, submission(4, BriefVerdict::Approved))
            .await
            .unwrap();
        let approved = shown(task).await;
        assert_eq!(
            (approved["version"].as_i64(), approved["state"].as_str()),
            (Some(4), Some("approved"))
        );
        assert_eq!(approved["verdict"]["reviewer"], "brief-reviewer");
        tasks::update(task, &json!({"brief": "b3"})).await.unwrap();
        assert_eq!(
            shown(task).await,
            json!({"version": 5, "state": "pending", "verdict": null})
        );
    }

    #[laravel::test(app = crate::workflow::wake_tests::app)]
    async fn brief_review_rejects_stale_verdict(_app: Application) {
        project().await;
        let task = create(
            json!({"project_id": 1, "title": "t", "brief": "b", "deliverables": review("one")}),
        )
        .await;
        submit(task, submission(1, BriefVerdict::ChangesRequested))
            .await
            .unwrap();
        assert_eq!(shown(task).await["state"], "changes_requested");

        // The reviewer read version 1; the brief changed before the verdict arrived.
        tasks::update(task, &json!({"brief": "b2"})).await.unwrap();
        let refused = submit(task, submission(1, BriefVerdict::Approved))
            .await
            .unwrap_err();
        assert_eq!(
            (refused.status, refused.code),
            (409, "tasks.brief_review_stale")
        );
        assert_eq!(refused.details.unwrap()["current_version"], 2);
        let refused = submit(task, submission(3, BriefVerdict::Approved))
            .await
            .unwrap_err();
        assert_eq!(refused.code, "tasks.brief_review_stale");
        // Nothing was stored, and the older verdict does not cover the new version.
        let stored: i64 = sql("SELECT count(*) FROM task_brief_reviews WHERE task_id = ?1")
            .unwrap()
            .bind(task)
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored, 1);
        assert!(!state(task).await.unwrap().approved());
        assert_eq!(shown(task).await["state"], "pending");

        // A verdict on the current version is kept; a subtask is not reviewed on its own.
        let state = submit(task, submission(2, BriefVerdict::Approved))
            .await
            .unwrap();
        assert_eq!(state["state"], "approved");
        let missing = submit(999, submission(1, BriefVerdict::Approved))
            .await
            .unwrap_err();
        assert_eq!(missing.status, 404);
        let no_findings = VerdictSubmission {
            findings: None,
            ..submission(2, BriefVerdict::ChangesRequested)
        };
        assert_eq!(submit(task, no_findings).await.unwrap_err().status, 422);
    }

    #[laravel::test(app = crate::workflow::wake_tests::app)]
    async fn brief_review_subtask_edit_invalidates_approval(_app: Application) {
        project().await;
        let task = create(json!({
            "project_id": 1, "title": "t", "brief": "b",
            "subtasks": [
                {"title": "s1", "brief": "first", "deliverables": review("one")},
                {"title": "s2", "brief": "second", "deliverables": review("two")},
            ],
        }))
        .await;
        let subtasks = crate::store::subtasks(task).await.unwrap();
        let (first, second) = (subtasks[0].id, subtasks[1].id);
        let mut version = 1;
        for edit in [
            (first, json!({"brief": "first, changed"})),
            (second, json!({"deliverables": review("three")})),
            (second, json!({"position": 1})),
        ] {
            submit(task, submission(version, BriefVerdict::Approved))
                .await
                .unwrap();
            assert!(state(task).await.unwrap().approved());
            tasks::update(edit.0, &edit.1).await.unwrap();
            version += 1;
            let after = state(task).await.unwrap();
            assert_eq!(
                (after.version, after.approved()),
                (Some(version), false),
                "{}",
                edit.1
            );
        }
        // Adding and deleting a subtask change the brief too.
        submit(task, submission(version, BriefVerdict::Approved))
            .await
            .unwrap();
        let added = create(json!({"parent_id": task, "title": "s3", "brief": "third", "deliverables": review("four")})).await;
        assert_eq!(
            state(task).await.unwrap(),
            State {
                version: Some(version + 1),
                verdict: None
            }
        );
        submit(task, submission(version + 1, BriefVerdict::Approved))
            .await
            .unwrap();
        tasks::destroy(added).await.unwrap();
        assert_eq!(
            state(task).await.unwrap(),
            State {
                version: Some(version + 2),
                verdict: None
            }
        );
        let refused = submit(first, submission(1, BriefVerdict::Approved))
            .await
            .unwrap_err();
        assert_eq!(refused.code, "tasks.not_a_task");
    }

    #[laravel::test(app = crate::workflow::wake_tests::app)]
    async fn brief_review_create_ready_records_versioned_approval(_app: Application) {
        project().await;
        let task = tasks::create_ready(
            1,
            orbit_extension::task_groups::ReadyTaskGroup {
                title: "Repair main".into(),
                brief: "**Problem:**\n- Main is red.\n\n**Expected outcome:**\n- Main is green.\n\n**Guardrails:**\n- Must hold: no unrelated changes.\n\n**Proof:**\n- Main CI passes.".into(),
                review: "Confirm main is green.",
            },
        )
        .await
        .unwrap();
        let ready = state(task).await.unwrap();
        assert!(ready.approved());
        let verdict = ready.verdict.unwrap();
        assert_eq!(
            (verdict.reviewer.as_str(), verdict.version),
            (CREATE_READY, 1)
        );
        // The group entered todo with its start queued, under that approval.
        let row = tasks::find(task).await.unwrap();
        assert_eq!(row.status, "todo");
        assert!(
            crate::store::task_instance(task)
                .await
                .unwrap()
                .is_some_and(|binding| binding.requested)
        );
        crate::lifecycle::check_start(&row, None).await.unwrap();

        // Any later change to the brief is a version the system approval does not cover: the first turn needs a review.
        sql("UPDATE tasks SET brief = brief || ' Also the docs.' WHERE id = ?1")
            .unwrap()
            .bind(task)
            .statement()
            .await
            .unwrap();
        assert_eq!(
            tasks::transaction(async { record(task, Utc::now()).await })
                .await
                .unwrap(),
            2
        );
        let edited = state(task).await.unwrap();
        assert_eq!((edited.version, edited.verdict), (Some(2), None));
        let refused = crate::lifecycle::check_start(&tasks::find(task).await.unwrap(), None)
            .await
            .unwrap_err();
        assert_eq!(refused.code, REQUIRED);
        assert_eq!(
            sql("SELECT count(*) FROM task_brief_reviews WHERE task_id = ?1 AND reviewer = ?2")
                .unwrap()
                .bind(task)
                .bind(CREATE_READY)
                .scalar::<i64>()
                .await
                .unwrap(),
            Some(1)
        );
    }

    #[laravel::test(app = crate::workflow::wake_tests::app)]
    async fn brief_review_gates_the_move_to_todo_on_the_current_version(_app: Application) {
        project().await;
        let brief = "**Problem:**\n- It is broken.\n\n**Expected outcome:**\n- It works.\n\n**Guardrails:**\n- Must hold: nothing else changes.";
        let commands = json!([{"id": "tests", "type": "command", "description": "Tests pass.", "command": "cargo test"}]);
        // Created in todo: version 1 has no verdict, so nothing is created.
        let refused = tasks::create(None, &json!({"project_id": 1, "title": "t", "brief": brief, "deliverables": commands, "status": "todo"}))
            .await
            .unwrap_err();
        assert_eq!((refused.status, refused.code), (409, REQUIRED));
        let count: Option<i64> = sql("SELECT count(*) FROM tasks")
            .unwrap()
            .scalar()
            .await
            .unwrap();
        assert_eq!(count, Some(0));

        let task = create(
            json!({"project_id": 1, "title": "t", "brief": brief, "deliverables": commands}),
        )
        .await;
        let readiness = tasks::show(task).await.unwrap()["todo_readiness"].clone();
        assert_eq!(readiness["ready"], false);
        assert_eq!(readiness["issues"][0]["code"], REQUIRED);
        assert_eq!(
            tasks::update(task, &json!({"status": "todo"}))
                .await
                .unwrap_err()
                .code,
            REQUIRED
        );
        // Changes requested blocks the move as a missing verdict does.
        submit(task, submission(1, BriefVerdict::ChangesRequested))
            .await
            .unwrap();
        assert_eq!(
            tasks::update(task, &json!({"status": "todo"}))
                .await
                .unwrap_err()
                .code,
            REQUIRED
        );
        submit(task, submission(1, BriefVerdict::Approved))
            .await
            .unwrap();
        assert_eq!(
            tasks::show(task).await.unwrap()["todo_readiness"],
            json!({"ready": true, "issues": []})
        );
        let moved = tasks::update(task, &json!({"status": "todo"}))
            .await
            .unwrap();
        assert_eq!(moved["status"], "todo");
        assert!(tasks::show(task).await.unwrap()["todo_readiness"].is_null());
    }

    #[test]
    fn brief_review_submission_refuses_reserved_reviewers_and_bad_fields() {
        let ok = VerdictSubmission::parse(
            &json!({"version": 2, "verdict": "approved", "reviewer": "brief-reviewer"}),
        )
        .unwrap();
        assert_eq!((ok.version, ok.verdict), (2, BriefVerdict::Approved));
        for body in [
            json!({"version": 1, "verdict": "approved", "reviewer": "system:create_ready"}),
            json!({"version": 1, "verdict": "approved", "reviewer": "migrated_legacy_todo"}),
            json!({"version": 0, "verdict": "approved", "reviewer": "r"}),
            json!({"version": 1, "verdict": "maybe", "reviewer": "r"}),
            json!({"version": 1, "verdict": "approved"}),
            json!({"version": 1, "verdict": "approved", "reviewer": "r", "extra": true}),
            json!([]),
        ] {
            assert_eq!(
                VerdictSubmission::parse(&body).unwrap_err().code,
                "validation_failed",
                "{body}"
            );
        }
    }

    #[laravel::test(app = crate::workflow::wake_tests::app)]
    async fn brief_review_backfill_grandfathers_only_todo_tasks(_app: Application) {
        project().await;
        let insert = async |status: &'static str, parent: Option<(i64, i64)>| {
            crate::store::insert(
                &crate::store::New {
                    project_id: 1,
                    parent,
                    title: "t",
                    brief: "b",
                    status,
                    deliverables: None,
                    issue: None,
                    runner: None,
                    mode: None,
                    ready_at: None,
                },
                Utc::now(),
            )
            .await
            .unwrap()
        };
        let todo = insert("todo", None).await;
        let backlog = insert("backlog", None).await;
        insert("todo", Some((todo, 1))).await;
        for statement in crate::brief_review_migration::BACKFILL {
            sql(statement).unwrap().statement().await.unwrap();
        }
        let grandfathered = state(todo).await.unwrap();
        assert_eq!(grandfathered.version, Some(1));
        assert_eq!(
            grandfathered.verdict.unwrap().reviewer,
            "migrated_legacy_todo"
        );
        assert_eq!(
            state(backlog).await.unwrap(),
            State {
                version: Some(1),
                verdict: None
            }
        );
        // The backfill's snapshot is the one `record` makes, so an unchanged brief keeps version 1.
        assert_eq!(record(todo, Utc::now()).await.unwrap(), 1);
        // It runs once per task.
        for statement in crate::brief_review_migration::BACKFILL {
            sql(statement).unwrap().statement().await.unwrap();
        }
        let versions: i64 = sql("SELECT count(*) FROM task_brief_versions")
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(versions, 2);
    }
}
