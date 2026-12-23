use std::fmt::Write as _;

use chrono::Utc;
use orbit_extension::{
    HostResult,
    task_merge::{FeedbackSource, GitHubFeedback},
};

use crate::{
    database_error,
    deliverable::Deliverable,
    model::SubtaskStatus,
    store::{self, New, Row},
};

/// Whether a fix-up is done: its subtask completed, or, for a round on the task itself (no subtask), its approval set
/// `completed_at`.
macro_rules! fixup_done {
    () => {
        "CASE WHEN f.subtask_id IS NULL THEN f.completed_at IS NOT NULL ELSE s.status = 'completed' END"
    };
}

pub(crate) async fn completed(task: i64, source: &FeedbackSource) -> HostResult<Option<bool>> {
    store::sql(concat!(
        "SELECT ",
        fixup_done!(),
        " FROM task_feedback_fixups f LEFT JOIN tasks s ON s.id = f.subtask_id
         WHERE f.task_id = ?1 AND f.source = ?2"
    ))?
    .bind(task)
    .bind(source.key())
    .scalar::<bool>()
    .await
    .map_err(database_error)
}

/// How many red CI rounds the task had.
pub(crate) async fn red_rounds(task: i64) -> HostResult<u32> {
    let count = store::sql(
        "SELECT COUNT(*) FROM task_feedback_fixups WHERE task_id = ?1 AND source LIKE ?2",
    )?
    .bind(task)
    .bind(format!("{}%", FeedbackSource::CHECKS))
    .scalar::<i64>()
    .await
    .map_err(database_error)?
    .unwrap_or(0);
    Ok(u32::try_from(count).unwrap_or(u32::MAX))
}

pub(crate) async fn is_fixup(subtask: i64) -> HostResult<bool> {
    Ok(
        store::sql("SELECT EXISTS (SELECT 1 FROM task_feedback_fixups WHERE subtask_id = ?1)")?
            .bind(subtask)
            .scalar::<bool>()
            .await
            .map_err(database_error)?
            .unwrap_or(false),
    )
}

pub(crate) async fn pending(task: i64) -> HostResult<bool> {
    Ok(store::sql(concat!(
        "SELECT EXISTS (SELECT 1 FROM task_feedback_fixups f LEFT JOIN tasks s ON s.id = f.subtask_id
         WHERE f.task_id = ?1 AND NOT (",
        fixup_done!(),
        "))"
    ))?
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
            "**Slice:** Make CI pass on the task pull request.\n\n**Red CI**\n- Source: {}\n- Head: {}\n\n**Requested change**\n{}",
            feedback.url,
            head.as_str(),
            feedback.body,
        );
    }
    let mut brief = format!(
        "**Slice:** Address the requested change on the task pull request.\n\n**GitHub feedback**\n- Source: {}\n- Account ID: {}\n",
        feedback.url, feedback.reviewer,
    );
    if let Some((path, line)) = &feedback.location {
        let location = line.map_or_else(|| path.clone(), |line| format!("{path}:{line}"));
        let _ = writeln!(brief, "- Location: {location}");
    }
    let _ = write!(brief, "\n**Requested change**\n{}", feedback.body);
    brief
}

/// A fix-up round on the task itself that has not started: an interactive task's, which has no subtask to wait in.
pub(crate) struct TopLevel {
    pub source: String,
    pub brief: String,
}

/// The oldest top-level fix-up still waiting for its round, other than the one running now.
pub(crate) async fn next_top_level(
    task: i64,
    running: Option<&str>,
) -> HostResult<Option<TopLevel>> {
    store::sql(
        "SELECT source, brief FROM task_feedback_fixups
         WHERE task_id = ?1 AND subtask_id IS NULL AND completed_at IS NULL AND source IS NOT ?2
         ORDER BY rowid LIMIT 1",
    )?
    .bind(task)
    .bind(running)
    .select_one()
    .await
    .map_err(database_error)?
    .map(|row| {
        Ok::<_, laravel::Error>(TopLevel {
            source: row.try_get(0)?,
            brief: row.try_get::<Option<String>>(1)?.unwrap_or_default(),
        })
    })
    .transpose()
    .map_err(database_error)
}

/// The requested change of the top-level fix-up `source`, for every turn of its round.
pub(crate) async fn top_level_brief(task: i64, source: &str) -> HostResult<Option<String>> {
    store::sql(
        "SELECT brief FROM task_feedback_fixups WHERE task_id = ?1 AND source = ?2 AND subtask_id IS NULL",
    )?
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
         WHERE task_id = ?1 AND source = ?2 AND subtask_id IS NULL AND completed_at IS NULL",
    )?
    .bind(task)
    .bind(source)
    .bind(store::ts(Utc::now()))
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

/// Appends a fix-up subtask for the requested change `brief`, recorded once per `source`, and returns the work its round
/// runs on. Interactive tasks and tasks with objectives keep the fix-up on the task itself.
pub(crate) async fn append(group: &Row, source: &str, title: &str, brief: &str) -> HostResult<Row> {
    if group.mode.is_interactive() || group.objectives.is_some() {
        store::sql(
            "INSERT INTO task_feedback_fixups (task_id, source, subtask_id, brief, completed_at)
             VALUES (?1, ?2, NULL, ?3, NULL)",
        )?
        .bind(group.id)
        .bind(source)
        .bind(brief)
        .statement()
        .await
        .map_err(database_error)?;
        return crate::tasks::find(group.id).await;
    }
    let position = store::subtasks(group.id)
        .await?
        .last()
        .and_then(|row| row.position)
        .unwrap_or(0)
        + 1;
    let deliverables = [Deliverable::Review {
        id: "github-feedback".into(),
        description:
            "Verify the new commit addresses the requested change and preserves the task outcome."
                .into(),
    }];
    let id = store::insert(
        &New {
            objectives: None,
            project_id: group.project_id,
            parent: Some((group.id, position)),
            title,
            brief,
            status: SubtaskStatus::Todo.as_str(),
            deliverables: Some(&deliverables),
            issue: None,
            runner: None,
            mode: None,
            ready_at: None,
        },
        Utc::now(),
    )
    .await?;
    store::sql(
        "INSERT INTO task_feedback_fixups (task_id, source, subtask_id) VALUES (?1, ?2, ?3)",
    )?
    .bind(group.id)
    .bind(source)
    .bind(id)
    .statement()
    .await
    .map_err(database_error)?;
    // The fix-up is part of the task's brief, so it makes a new version. The Gateway wrote it, so the version keeps the
    // approval of the one before; an unreviewed edit before it stays unreviewed.
    let reviewed = crate::brief_review::state(group.id).await?.approved();
    let now = Utc::now();
    let version = crate::brief_review::record(group.id, now).await?;
    if reviewed {
        crate::brief_review::approve(group.id, version, crate::brief_review::GITHUB_FEEDBACK, now)
            .await?;
    }
    crate::tasks::find(id).await
}

#[cfg(test)]
mod tests {
    use laravel::Application;

    use super::*;

    async fn insert(parent: Option<(i64, i64)>, status: &str) -> i64 {
        store::insert(
            &New {
                objectives: None,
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
    }

    /// The forward migration keeps every recorded fix-up byte for byte and its keys, and a task may then hold any number
    /// of fix-ups with no subtask, each pending until its `completed_at`.
    #[laravel::test(app = crate::tests::app)]
    async fn the_nullable_feedback_fixup_migration_keeps_every_fixup_and_tracks_completion(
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

        let after: String = store::sql(dump).unwrap().scalar().await.unwrap().unwrap();
        assert_eq!(after, before);
        assert_eq!(
            completed(task, &FeedbackSource::Review(5)).await.unwrap(),
            Some(true)
        );
        assert!(pending(task).await.unwrap(), "the open fix-up subtask");
        assert_eq!(red_rounds(task).await.unwrap(), 1);

        // Two fix-ups with no subtask on the same task: `UNIQUE` holds any number of `NULL`s.
        store::sql("UPDATE tasks SET status = 'completed' WHERE id = ?1")
            .unwrap()
            .bind(open)
            .statement()
            .await
            .unwrap();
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
            next_top_level(task, None)
                .await
                .unwrap()
                .map(|next| next.source),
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
        assert!(next_top_level(task, None).await.unwrap().is_none());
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
