use std::fmt::Write as _;

use chrono::Utc;
use orbit_extension::{
    HostResult,
    task_merge::{Eviction, FeedbackSource, GitHubFeedback},
};
use orbit_proto::instance_check::Commit;

use crate::{database_error, store};

pub(crate) async fn completed(task: i64, source: &FeedbackSource) -> HostResult<Option<bool>> {
    store::sql(
        "SELECT completed_at IS NOT NULL FROM task_feedback_fixups WHERE task_id=?1 AND source=?2",
    )?
    .bind(task)
    .bind(source.key())
    .scalar::<bool>()
    .await
    .map_err(database_error)
}

/// What a red CI repair the implementer got was sent for, which decides the green CI that proves its failure repaired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CiCharge {
    /// The checks of a managed draft. Green CI on a later published head repairs them.
    Draft,
    /// A Ready pull request, whose head was green before, as after a merge queue failure. Another green head proves
    /// nothing about it, only a green rerun of what failed does.
    Ready,
}

/// How many consecutive red CI repairs the implementer got without the failure being repaired. A recorded repair that was
/// never sent is not one ([`charge`]).
pub(crate) async fn red_rounds(task: i64) -> HostResult<u32> {
    let count = store::sql(
        "SELECT COUNT(*) FROM task_feedback_fixups WHERE task_id = ?1 AND source LIKE ?2 AND ci_charge IN ('draft', 'ready')",
    )?
    .bind(task)
    .bind(format!("{}%", FeedbackSource::CHECKS))
    .scalar::<i64>()
    .await
    .map_err(database_error)?
    .unwrap_or(0);
    Ok(u32::try_from(count).unwrap_or(u32::MAX))
}

/// Counts the red CI repair recorded as `source`, once: its turn reached the implementer.
pub(crate) async fn charge(task: i64, source: &str, charge: CiCharge) -> HostResult<()> {
    store::sql(
        "UPDATE task_feedback_fixups SET ci_charge = ?3
         WHERE task_id = ?1 AND source = ?2 AND ci_charge = 'none'",
    )?
    .bind(task)
    .bind(source)
    .bind(match charge {
        CiCharge::Draft => "draft",
        CiCharge::Ready => "ready",
    })
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

/// Ends the count of the repairs that green checks GitHub reported on the published `head` prove done. A head without any
/// check proves nothing, and neither does the head itself about a merge queue eviction. The rows stay, so no head gets a second repair and none counts twice.
pub(crate) async fn recovered(task: i64, head: &Commit) -> HostResult<()> {
    store::sql(
        "UPDATE task_feedback_fixups SET ci_charge = 'recovered'
         WHERE task_id = ?1 AND (ci_charge = 'draft' OR (ci_charge = 'ready' AND source = ?2 AND ci_eviction IS NULL))",
    )?
    .bind(task)
    .bind(FeedbackSource::Checks(head.clone()).key())
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

/// Marks the repair recorded as `source` as one of a merge queue eviction, with the red checks it is for. From then on only
/// [`eviction_recovered`] ends its count.
pub(crate) async fn record_eviction(
    task: i64,
    source: &str,
    eviction: &Eviction,
) -> HostResult<()> {
    store::sql(
        "UPDATE task_feedback_fixups SET ci_eviction = ?3 WHERE task_id = ?1 AND source = ?2",
    )?
    .bind(task)
    .bind(source)
    .bind(
        serde_json::to_string(eviction)
            .map_err(laravel::Error::from)
            .map_err(database_error)?,
    )
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

/// The counted repairs of merge queue evictions, by source.
pub(crate) async fn counted_evictions(task: i64) -> HostResult<Vec<(String, Eviction)>> {
    store::sql(
        "SELECT source, ci_eviction FROM task_feedback_fixups
         WHERE task_id = ?1 AND ci_charge = 'ready' AND ci_eviction IS NOT NULL ORDER BY rowid",
    )?
    .bind(task)
    .select()
    .await
    .map_err(database_error)?
    .iter()
    .map(|row| {
        let eviction: String = row.try_get(1).map_err(database_error)?;
        Ok((
            row.try_get(0).map_err(database_error)?,
            serde_json::from_str(&eviction)
                .map_err(laravel::Error::from)
                .map_err(database_error)?,
        ))
    })
    .collect()
}

/// Ends the count of the eviction repair `source`. The pull request's own hold is not part of it and stays.
pub(crate) async fn eviction_recovered(task: i64, source: &str) -> HostResult<()> {
    store::sql(
        "UPDATE task_feedback_fixups SET ci_charge = 'recovered'
         WHERE task_id = ?1 AND source = ?2 AND ci_charge = 'ready'",
    )?
    .bind(task)
    .bind(source)
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

pub(crate) async fn pending(task: i64) -> HostResult<bool> {
    Ok(store::sql("SELECT EXISTS (SELECT 1 FROM task_feedback_fixups WHERE task_id=?1 AND completed_at IS NULL)")?
    .bind(task)
    .scalar::<bool>()
    .await
    .map_err(database_error)?
    .unwrap_or(false))
}

/// The fix-up brief for trusted GitHub feedback or red CI.
pub(crate) fn brief(feedback: &GitHubFeedback) -> String {
    if let FeedbackSource::Checks(head) = &feedback.source {
        return format!(
            "Make CI pass on the task pull request.\n\n**Red CI**\n- Source: {}\n- Head: {}\n\n**Requested change**\n{}",
            feedback.url,
            head.as_str(),
            feedback.body,
        );
    }
    let mut brief = format!(
        "Address the requested change on the task pull request.\n\n**GitHub feedback**\n- Source: {}\n- Account ID: {}\n",
        feedback.url, feedback.reviewer,
    );
    if let Some((path, line)) = &feedback.location {
        let location = line.map_or_else(|| path.clone(), |line| format!("{path}:{line}"));
        let _ = writeln!(brief, "- Location: {location}");
    }
    let _ = write!(brief, "\n**Requested change**\n{}", feedback.body);
    brief
}

/// The next outstanding repair.
pub(crate) struct Repair {
    pub source: String,
    pub brief: String,
}

/// The oldest pending repair. The current source is completed before looking up its successor.
pub(crate) async fn next(task: i64) -> HostResult<Option<Repair>> {
    store::sql(
        "SELECT source, brief FROM task_feedback_fixups
         WHERE task_id = ?1 AND completed_at IS NULL
         ORDER BY rowid LIMIT 1",
    )?
    .bind(task)
    .select_one()
    .await
    .map_err(database_error)?
    .map(|row| {
        Ok::<_, laravel::Error>(Repair {
            source: row.try_get(0)?,
            brief: row.try_get(1)?,
        })
    })
    .transpose()
    .map_err(database_error)
}

/// Only the fixup that owns the oldest outstanding request can carry the
/// queue through conflict repair. Unrelated pending feedback is still a hold.
pub(crate) async fn holds_conflict(task: i64, active: Option<&str>) -> HostResult<bool> {
    let Some(active) = active else {
        return pending(task).await;
    };
    Ok(next(task)
        .await?
        .is_none_or(|repair| repair.source != active))
}

/// The requested change of the top-level fix-up `source`, for every turn of its round.
pub(crate) async fn request(task: i64, source: &str) -> HostResult<Option<String>> {
    store::sql("SELECT brief FROM task_feedback_fixups WHERE task_id = ?1 AND source = ?2")?
        .bind(task)
        .bind(source)
        .scalar::<String>()
        .await
        .map_err(database_error)
}

/// Marks the top-level fix-up `source` done, at its round's approval.
pub(crate) async fn complete(task: i64, source: &str) -> HostResult<()> {
    store::sql(
        "UPDATE task_feedback_fixups SET completed_at = ?3
         WHERE task_id = ?1 AND source = ?2 AND completed_at IS NULL",
    )?
    .bind(task)
    .bind(source)
    .bind(store::ts(Utc::now()))
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

/// Records the repair of `source`, which also keeps it from being recorded again. Red CI is counted when it is sent.
pub(crate) async fn append(task: i64, source: &str, brief: &str) -> HostResult<()> {
    store::sql(
        "INSERT INTO task_feedback_fixups (task_id, source, subtask_id, brief, completed_at, ci_charge)
             VALUES (?1, ?2, NULL, ?3, NULL, 'none')",
    )?
    .bind(task)
    .bind(source)
    .bind(brief)
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::New;
    use laravel::Application;

    async fn insert(parent: Option<(i64, i64)>, status: &str) -> i64 {
        store::insert(
            &New {
                objectives: None,
                project_id: 1,
                parent,
                title: "t",
                brief: "b",
                status,
                issue: None,
                runner: None,
                mode: None,
                owner: None,
                ready_at: None,
            },
            Utc::now(),
        )
        .await
        .unwrap()
    }

    /// The forward migration keeps every recorded fix-up byte for byte and its keys, and a task may then hold any number
    /// of fix-ups with no subtask, each pending until its `completed_at`.
    #[laravel::test(app = crate::tests::app)]
    async fn task_objective_feedback_upgrade_keeps_every_fixup_and_tracks_completion(
        _app: Application,
    ) {
        let database = laravel::db::default_connection().unwrap();
        database
            .query("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
            .statement()
            .await
            .unwrap();
        let task = insert(None, "waiting_for_review").await;
        let done = insert(Some((task, 1)), "completed").await;
        let open = insert(Some((task, 2)), "todo").await;
        // The table as the earlier chain left it, with two historical fix-ups.
        for statement in [
            "DROP TABLE task_feedback_fixups",
            "CREATE TABLE task_feedback_fixups (
                task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
                source TEXT NOT NULL,
                subtask_id INTEGER NOT NULL UNIQUE REFERENCES tasks (id) ON DELETE CASCADE,
                PRIMARY KEY (task_id, source)
            )",
        ] {
            database.query(statement).statement().await.unwrap();
        }
        for (source, subtask) in [("review:5", done), ("checks:abc", open)] {
            store::sql("INSERT INTO task_feedback_fixups (task_id, source, subtask_id) VALUES (?1, ?2, ?3)")
                .unwrap()
                .bind(task)
                .bind(source)
                .bind(subtask)
                .statement()
                .await
                .unwrap();
        }
        let dump = "SELECT json_group_array(json_array(task_id, source, subtask_id))
             FROM (SELECT * FROM task_feedback_fixups ORDER BY source)";
        let before: String = store::sql(dump).unwrap().scalar().await.unwrap().unwrap();

        for statement in crate::feedback_fixup_migration::STATEMENTS {
            database.query(statement).statement().await.unwrap();
        }

        // The rows recorded before the charge was kept go on counting.
        for statement in crate::feedback_ci_charge_migration::STATEMENTS {
            database.query(statement).statement().await.unwrap();
        }
        let after: String = store::sql(dump).unwrap().scalar().await.unwrap().unwrap();
        assert_eq!(after, before);
        for _ in 0..2 {
            crate::objective::run_upgrade().await;
        }
        assert_eq!(
            completed(task, &FeedbackSource::Review(5)).await.unwrap(),
            Some(true)
        );
        assert!(pending(task).await.unwrap(), "the open fix-up subtask");
        assert_eq!(red_rounds(task).await.unwrap(), 1);

        // Two fix-ups with no subtask on the same task: `UNIQUE` holds any number of `NULL`s.
        let repair = next(task).await.unwrap().unwrap();
        assert_eq!(repair.source, "checks:abc");
        assert_eq!(repair.brief, "b");
        complete(task, &repair.source).await.unwrap();
        crate::objective::run_upgrade().await;
        assert!(!pending(task).await.unwrap());
        for source in ["review:6", "correction:1"] {
            store::sql(
                "INSERT INTO task_feedback_fixups (task_id, source, subtask_id, brief) VALUES (?1, ?2, NULL, 'x')",
            )
            .unwrap()
            .bind(task)
            .bind(source)
            .statement()
            .await
            .unwrap();
        }
        assert_eq!(
            completed(task, &FeedbackSource::Review(6)).await.unwrap(),
            Some(false)
        );
        assert!(pending(task).await.unwrap());
        assert_eq!(
            next(task).await.unwrap().map(|next| next.source),
            Some("review:6".to_owned())
        );
        complete(task, "review:6").await.unwrap();
        assert_eq!(
            completed(task, &FeedbackSource::Review(6)).await.unwrap(),
            Some(true)
        );
        assert!(pending(task).await.unwrap(), "correction:1 is still open");
        complete(task, "correction:1").await.unwrap();
        assert!(!pending(task).await.unwrap());
        assert!(next(task).await.unwrap().is_none());
        // The same source is still recorded once per task.
        assert!(
            store::sql(
                "INSERT INTO task_feedback_fixups (task_id, source) VALUES (?1, 'review:6')"
            )
            .unwrap()
            .bind(task)
            .statement()
            .await
            .is_err()
        );
    }
}
