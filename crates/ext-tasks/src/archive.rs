//! `task:archive` and the temporary conversation history it deletes (ADR 0279, `task/archive`).
//!
//! Conn Server owns each agent's live conversation. The Hub may hold one temporary, redacted export of each
//! conversation it recorded for a task (`task_conversation_exports`) and of each child thread captured under it
//! (`task_conversation_child_exports`), so an ended task stays debuggable after its task instance is gone. Archiving an
//! ended task records `archived_at` and deletes all of that history in one transaction, and keeps everything else: the
//! task record, agent and conversation metadata, usage and costs, line diffs, receipts, findings, checks, the pull
//! request and the retained revision.
//!
//! In the same transaction the Hub purges the raw capture context of every annotation bound to the task or one of
//! its subtasks (`Host::purge_archived_annotations`): it records them as archived, empties each payload to `{}` and
//! queues each screenshot's file, keeping comments, summaries, status and identity. The files are unlinked only after
//! the commit (`Host::drain_annotation_purge`); a leftover is retried at the next drain and at Hub startup. From
//! then on the Hub refuses annotation writes that name the task or a subtask with `annotations.task_archived`.
//!
//! The screenshots of the task's UI previews go in the same transaction; each recorded result stays and no longer counts
//! as verified.
//!
//! The database refuses every export write once a task is archived (the `*_archived_*` triggers), inside the write's
//! own transaction, so an export racing the archive either lands first and is purged with the rest, or is refused.
//! Orbit never archives a task by itself.

use chrono::{DateTime, Utc};
use orbit_extension::{Host, HostResult, Refusal};

use crate::SLUG;
use crate::store::{sql, ts};
use crate::tasks;

/// A complete export describes one snapshot. Replace it only with a complete snapshot covering
/// every saved item. Compare identities in the upsert so even concurrent captures cannot lose turns.
pub(crate) mod history {
    use chrono::Utc;
    use orbit_extension::{HostResult, Refusal};

    use crate::store::{sql, ts};

    /// The refusal an export write meets once its task is archived.
    fn archived() -> Refusal {
        Refusal::conflict(
            "tasks.archived",
            "The task is archived: its conversation history was deleted and takes no new exports.",
        )
    }

    /// Maps a write the archive guard refused to [`archived`] and one the metadata guard refused to a validation
    /// failure; any other failure is a database error.
    fn export_error(error: laravel::Error) -> Refusal {
        let text = error.to_string();
        if text.contains("tasks.archived") {
            archived()
        } else if text.contains("tasks.export_metadata") {
            crate::validation(
                "export: an incomplete capture names its reason and the envelope version is at least 1",
            )
        } else {
            crate::database_error(error)
        }
    }

    /// One redacted export: its message content and its tool activity, as Conn Server redacted them, and how complete
    /// the capture is.
    #[derive(Debug, Clone, Copy)]
    pub(crate) struct Export<'a> {
        pub messages: &'a str,
        pub tool_activity: &'a str,
        pub capture: Capture<'a>,
    }

    /// How a capture went, in the `task.history` vocabulary: the envelope version it read, `incomplete` with a safe
    /// `reason` when entries are missing or the capture failed part-way, and a JSON description of what it left out.
    #[derive(Debug, Clone, Copy)]
    pub(crate) struct Capture<'a> {
        pub envelope_version: u32,
        pub status: orbit_proto::rpc::TaskHistoryStatus,
        pub reason: Option<&'a str>,
        pub omitted: Option<&'a serde_json::Value>,
    }

    impl Capture<'_> {
        /// A capture of every entry with the current envelope version.
        pub(crate) const COMPLETE: Capture<'static> = Capture {
            envelope_version: orbit_proto::conn::TASK_HISTORY_VERSION,
            status: orbit_proto::rpc::TaskHistoryStatus::Complete,
            reason: None,
            omitted: None,
        };

        fn status(&self) -> &'static str {
            match self.status {
                orbit_proto::rpc::TaskHistoryStatus::Complete => "complete",
                orbit_proto::rpc::TaskHistoryStatus::Incomplete => "incomplete",
            }
        }

        fn omitted(&self) -> Option<String> {
            self.omitted.map(serde_json::Value::to_string)
        }
    }

    /// The condition under which a new capture replaces a stored one; see [`self`].
    macro_rules! replaces {
        () => {
            " WHERE (excluded.status = 'complete' OR (saved.status = 'incomplete'
                       AND json_array_length(excluded.messages) > json_array_length(saved.messages)))
                AND NOT EXISTS (
                    SELECT CASE WHEN excluded.status = 'complete' THEN value ->> '$.itemId' ELSE value END
                    FROM json_each(saved.messages)
                    EXCEPT
                    SELECT CASE WHEN excluded.status = 'complete' THEN value ->> '$.itemId' ELSE value END
                    FROM json_each(excluded.messages)
                )"
        };
    }

    /// Stores the temporary export of a recorded conversation (`task_agent_conversations.id`), unless a stored one is
    /// kept ([`self`]). Answers whether this capture is stored now. Refuses with `tasks.archived` once the
    /// conversation's task is archived.
    pub(crate) async fn store_export(conversation: i64, export: Export<'_>) -> HostResult<bool> {
        let capture = export.capture;
        let stored = sql(concat!(
            "INSERT INTO task_conversation_exports AS saved
                (conversation_id, messages, tool_activity, exported_at, envelope_version, status, reason, omitted)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (conversation_id) DO UPDATE SET
                 messages = excluded.messages, tool_activity = excluded.tool_activity, exported_at = excluded.exported_at,
                 envelope_version = excluded.envelope_version, status = excluded.status, reason = excluded.reason,
                 omitted = excluded.omitted",
            replaces!()
        ))?
        .bind(conversation)
        .bind(export.messages)
        .bind(export.tool_activity)
        .bind(ts(Utc::now()))
        .bind(i64::from(capture.envelope_version))
        .bind(capture.status())
        .bind(capture.reason)
        .bind(capture.omitted())
        .update()
        .await
        .map_err(export_error)?;
        Ok(stored > 0)
    }

    /// Stores the temporary export of a child thread captured under a recorded conversation, unless a stored one is
    /// kept ([`self`]). Answers whether this capture is stored now. Refuses with `tasks.archived` once the
    /// conversation's task is archived.
    pub(crate) async fn store_child_export(
        conversation: i64,
        environment: &str,
        child_thread: &str,
        export: Export<'_>,
    ) -> HostResult<bool> {
        let capture = export.capture;
        let stored = sql(concat!(
            "INSERT INTO task_conversation_child_exports AS saved
                (conversation_id, environment_id, child_thread_id, messages, tool_activity, exported_at,
                 envelope_version, status, reason, omitted)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT (conversation_id, environment_id, child_thread_id) DO UPDATE SET
                 messages = excluded.messages, tool_activity = excluded.tool_activity, exported_at = excluded.exported_at,
                 envelope_version = excluded.envelope_version, status = excluded.status, reason = excluded.reason,
                 omitted = excluded.omitted",
            replaces!()
        ))?
        .bind(conversation)
        .bind(environment)
        .bind(child_thread)
        .bind(export.messages)
        .bind(export.tool_activity)
        .bind(ts(Utc::now()))
        .bind(i64::from(capture.envelope_version))
        .bind(capture.status())
        .bind(capture.reason)
        .bind(capture.omitted())
        .update()
        .await
        .map_err(export_error)?;
        Ok(stored > 0)
    }
}

/// What [`archive_in_transaction`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Archived {
    /// The task is archived now and its history is gone.
    Now,
    /// The task was already archived: nothing changed.
    Already,
}

/// Checks the task and archives it in the caller's transaction: records `archived_at`, deletes the temporary
/// history of every conversation of every agent the task ran, which covers its subtasks, every attempt and every
/// captured child thread, and has the Hub purge the raw capture context and screenshots of every annotation bound
/// to the task or one of its subtasks. A failure rolls the whole transaction back. The screenshot files go only once
/// the caller's transaction commits: drain them with [`Host::drain_annotation_purge`].
pub(crate) async fn archive_in_transaction(
    host: &dyn Host,
    id: i64,
    now: DateTime<Utc>,
) -> HostResult<Archived> {
    let task = tasks::find(id).await?;
    if task.parent_id.is_some() {
        return Err(Refusal::conflict(
            "tasks.subtask_lifecycle",
            "A subtask's conversation history is archived with its task.",
        ));
    }
    if task.archived_at.is_some() {
        // The annotation purge repeats without change; it also covers a task archived before the Hub purged.
        purge_annotations(host, id).await?;
        return Ok(Archived::Already);
    }
    if !tasks::status_of(&task)?.ended() {
        return Err(Refusal::conflict(
            "tasks.not_archivable",
            "Archive a task once it has ended: complete or cancel it first.",
        ));
    }
    let set = sql(
        "UPDATE tasks SET archived_at = ?2, updated_at = ?2 WHERE id = ?1 AND archived_at IS NULL",
    )?
    .bind(id)
    .bind(ts(now))
    .update()
    .await
    .map_err(crate::database_error)?;
    if set == 0 {
        return Ok(Archived::Already);
    }
    for purge in [
        "DELETE FROM task_conversation_child_exports WHERE conversation_id IN (
             SELECT c.id FROM task_agent_conversations c JOIN task_agents a ON a.id = c.agent_id WHERE a.task_id = ?1)",
        "DELETE FROM task_conversation_exports WHERE conversation_id IN (
             SELECT c.id FROM task_agent_conversations c JOIN task_agents a ON a.id = c.agent_id WHERE a.task_id = ?1)",
    ] {
        sql(purge)?
            .bind(id)
            .statement()
            .await
            .map_err(crate::database_error)?;
    }
    crate::evidence::preview::purge(id).await?;
    purge_annotations(host, id).await?;
    Ok(Archived::Now)
}

/// Has the Hub end the annotation capture context of task `id` and each of its subtasks, in the caller's
/// transaction.
async fn purge_annotations(host: &dyn Host, id: i64) -> HostResult<()> {
    let mut task_ids = vec![id];
    task_ids.extend(
        sql("SELECT id FROM tasks WHERE parent_id = ?1 ORDER BY id")?
            .bind(id)
            .select()
            .await
            .map_err(crate::database_error)?
            .iter()
            .map(|row| row.try_get::<i64>(0))
            .collect::<Result<Vec<_>, _>>()
            .map_err(crate::database_error)?,
    );
    host.purge_archived_annotations(&task_ids).await
}

/// `task:archive`: under the task lock and in one transaction, archives an ended task, deletes its temporary
/// conversation history and purges the raw capture context of its and its subtasks' annotations. Repeating it changes
/// nothing and publishes nothing. One `task.updated`, naming the task only, follows the commit, and then the purged
/// screenshot files are unlinked: a file that cannot be unlinked stays queued in the Hub, which retries it at the
/// next drain and at startup, so its failure is only logged.
pub(crate) async fn archive(host: &dyn Host, id: i64) -> HostResult<()> {
    let _lock = host.try_lock(SLUG, &id.to_string())?;
    tasks::transaction(async {
        if archive_in_transaction(host, id, Utc::now()).await? == Archived::Now {
            tasks::publish(tasks::UPDATED, id).await?;
        }
        Ok(())
    })
    .await?;
    if let Err(refusal) = host.drain_annotation_purge().await {
        tracing::warn!(task = id, code = %refusal.code, "unlink purged annotation screenshots");
    }
    Ok(())
}

#[cfg(test)]
mod tests;
