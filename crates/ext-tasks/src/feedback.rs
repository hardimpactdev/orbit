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

pub(crate) async fn completed(task: i64, source: &FeedbackSource) -> HostResult<Option<bool>> {
    store::sql(
        "SELECT s.status = 'completed' FROM task_feedback_fixups f JOIN tasks s ON s.id = f.subtask_id
         WHERE f.task_id = ?1 AND f.source = ?2",
    )?.bind(task).bind(source.key()).scalar::<bool>().await.map_err(database_error)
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
    Ok(store::sql(
        "SELECT EXISTS (SELECT 1 FROM task_feedback_fixups f JOIN tasks s ON s.id = f.subtask_id
         WHERE f.task_id = ?1 AND s.status != 'completed')",
    )?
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

/// Appends a fix-up subtask for the requested change `brief`, recorded once per `source`.
pub(crate) async fn append(group: &Row, source: &str, title: &str, brief: &str) -> HostResult<Row> {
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
            project_id: group.project_id,
            parent: Some((group.id, position)),
            title,
            brief,
            status: SubtaskStatus::Todo.as_str(),
            deliverables: Some(&deliverables),
            issue: None,
            pr_mode: None,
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
