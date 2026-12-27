//! Shell reads: the snapshot, its stored rows and changes, and what worktree cleanup weighs.

use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

use super::projects::shell_project;
use super::{Store, StoreRead, StoreResult, err, json_rows, keyed_rows, parse};

/// `SHELL_RESUME_MAX_GAP`: past this many events a snapshot is cheaper than the replay.
const SHELL_RESUME_MAX_GAP: u64 = 1_000;
/// `SHELL_REPLAY_PAYLOAD_BUDGET_BYTES`: raw event bytes a shell resume may replay.
const SHELL_REPLAY_BUDGET_BYTES: i64 = 8 * 1024 * 1024;

/// The shell fields worktree cleanup reads; the rest is dropped as each row is read.
fn cleanup_fields(mut shell: Value) -> Value {
    const KEPT: [&str; 26] = [
        "id",
        "projectId",
        "title",
        "branch",
        "worktreePath",
        "folderPath",
        "lineage",
        "status",
        "activeRunId",
        "pendingBackgroundTasks",
        "pendingRuntimeRequest",
        "latestUserMessageAt",
        "latestRunId",
        "latestRunRequestedAt",
        "latestRunStartedAt",
        "latestRunCompletedAt",
        "createdAt",
        "updatedAt",
        "archivedAt",
        "settledAt",
        "settledOverride",
        "pinnedAt",
        "lastErrorClass",
        "usageLimitResetAt",
        "limitRecovery",
        "deletedAt",
    ];
    match shell.as_object_mut() {
        Some(map) => {
            map.retain(|key, _| KEPT.contains(&key.as_str()));
            shell
        }
        None => Value::Null,
    }
}

impl Store {
    pub(crate) fn limit_recovery_page(&self, after: &str) -> StoreResult<Vec<Value>> {
        self.reader().limit_recovery_page(after)
    }

    #[cfg(test)]
    pub(crate) fn shell_snapshot(&self) -> StoreResult<Value> {
        self.reader().shell_snapshot()
    }

    #[cfg(test)]
    pub(crate) fn stored_shell(&self, thread_id: &str) -> StoreResult<Option<Value>> {
        self.reader().stored_shell(thread_id)
    }

    #[cfg(test)]
    pub(crate) fn shell_changes_since(&self, after: u64) -> StoreResult<Option<Vec<Value>>> {
        self.reader().shell_changes_since(after)
    }
}

impl StoreRead<'_> {
    /// `OrchestrationV2ShellSnapshot` as of [`Self::high_water`].
    pub(crate) fn shell_snapshot(&self) -> StoreResult<Value> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT shell FROM threads INDEXED BY threads_active_shell
                 WHERE deleted = 0 AND shell IS NOT NULL AND json_extract(shell, '$.archivedAt') IS NULL
                 ORDER BY rowid",
            )
            .map_err(err)?;
        let threads: Vec<Value> = json_rows(
            stmt.query_map([], |row| row.get::<_, String>(0))
                .map_err(err)?,
        )?;
        let projects = self.projects_snapshot()?;
        Ok(json!({
            "schemaVersion": 2,
            "snapshotSequence": self.high_water(),
            "threads": threads,
            "archivedThreads": [],
            "projects": projects,
        }))
    }

    /// The stored shell row of a live thread.
    pub(crate) fn stored_shell(&self, thread_id: &str) -> StoreResult<Option<Value>> {
        self.conn
            .prepare_cached(
                "SELECT shell FROM threads WHERE id = ?1 AND deleted = 0 AND shell IS NOT NULL",
            )
            .map_err(err)?
            .query_row([thread_id], |row| row.get::<_, String>(0))
            .optional()
            .map_err(err)?
            .map(parse)
            .transpose()
    }

    /// What worktree cleanup weighs (upstream `storageCleanup.ts`): the shells of live and archived
    /// threads, and deleted threads that had a worktree and a branch, each
    /// with its project's root as `workspaceRoot`, or `null` when this server has no row for
    /// its project. Such a thread stays in the list, so cleanup keeps its worktree and says
    /// why, instead of never seeing it.
    pub(crate) fn cleanup_threads(&self) -> StoreResult<(Vec<Value>, Vec<Value>)> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT shell FROM threads WHERE deleted = 0 AND shell IS NOT NULL ORDER BY rowid",
            )
            .map_err(err)?;
        let live = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(err)?
            .map(|row| row.map_err(err).and_then(parse).map(cleanup_fields))
            .collect::<StoreResult<Vec<Value>>>()?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT p.workspace_root, t.thread FROM threads t LEFT JOIN projects p ON p.id = t.project_id
                 WHERE t.deleted = 1 AND json_extract(t.thread, '$.worktreePath') IS NOT NULL
                   AND json_extract(t.thread, '$.branch') IS NOT NULL ORDER BY t.rowid",
            )
            .map_err(err)?;
        let deleted = keyed_rows(
            stmt.query_map([], |row| {
                Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(err)?,
        )?
        .into_iter()
        .map(|(root, thread)| {
            let mut thread = cleanup_fields(thread);
            thread["workspaceRoot"] = root.map_or(Value::Null, Value::String);
            thread
        })
        .collect();
        Ok((live, deleted))
    }

    /// Each live or archived thread with a stored worktree path or a well-formed folder
    /// binding, as `{id, projectId, worktreePath, folderPath}`: archiving keeps a thread's
    /// checkout on disk. The binding is read from the thread record, as
    /// [`Self::bound_folders`] reads it; a malformed one comes back as null.
    pub(crate) fn work_threads(&self) -> StoreResult<Vec<Value>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT id, project_id, json_extract(shell, '$.worktreePath'),
                        CASE WHEN json_type(thread, '$.folderPath') = 'text'
                             THEN json_extract(thread, '$.folderPath') END
                 FROM threads
                 WHERE deleted = 0 AND shell IS NOT NULL
                   AND (json_extract(shell, '$.worktreePath') IS NOT NULL
                        OR json_type(thread, '$.folderPath') = 'text')
                 ORDER BY rowid",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .map_err(err)?;
        let mut threads = Vec::new();
        for row in rows {
            let (id, project_id, worktree_path, folder_path) = row.map_err(err)?;
            let folder_path = folder_path.and_then(|path| {
                let thread = json!({"worktreePath": null, "folderPath": path});
                match crate::directory::resolve(&thread, None) {
                    Ok(crate::directory::ThreadDirectory::Folder(path)) => Some(path),
                    _ => None,
                }
            });
            if worktree_path.is_none() && folder_path.is_none() {
                continue;
            }
            threads.push(json!({
                "id": id,
                "projectId": project_id,
                "worktreePath": worktree_path,
                "folderPath": folder_path,
            }));
        }
        Ok(threads)
    }

    /// Live and archived threads with an active run: archiving does not stop a run.
    pub(crate) fn working_threads(&self) -> StoreResult<Vec<crate::WorkingThread>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT id, project_id, json_extract(shell, '$.title'),
                        json_extract(shell, '$.worktreePath'),
                        json_type(thread, '$.folderPath'), json_extract(thread, '$.folderPath')
                 FROM threads
                 WHERE deleted = 0 AND shell IS NOT NULL
                   AND json_extract(shell, '$.activityRunStatus') IS NOT NULL ORDER BY rowid",
            )
            .map_err(err)?;
        stmt.query_map([], |row| {
            // The binding is read from the thread record, as the directory resolver reads
            // it: one that is not a string still marks the thread bound, to no folder.
            let folder_path = match (
                row.get::<_, Option<String>>(4)?.as_deref(),
                row.get::<_, rusqlite::types::Value>(5)?,
            ) {
                (None | Some("null"), _) => None,
                (Some("text"), rusqlite::types::Value::Text(path)) => Some(path),
                _ => Some(String::new()),
            };
            Ok(crate::WorkingThread {
                id: row.get(0)?,
                project_id: row.get(1)?,
                title: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                worktree_path: row.get(3)?,
                folder_path,
            })
        })
        .map_err(err)?
        .map(|row| row.map_err(err))
        .collect()
    }

    /// The well-formed stored folder bindings of live and archived threads, not deleted
    /// ones ([`crate::Engine::bound_folders`]).
    pub(crate) fn bound_folders(&self) -> StoreResult<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT json_extract(thread, '$.folderPath') FROM threads
                 WHERE deleted = 0 AND json_type(thread, '$.folderPath') = 'text' ORDER BY rowid",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(err)?;
        let mut folders = Vec::new();
        for path in rows {
            let path = path.map_err(err)?;
            let thread = json!({"worktreePath": null, "folderPath": path});
            if let Ok(crate::directory::ThreadDirectory::Folder(path)) =
                crate::directory::resolve(&thread, None)
            {
                folders.push(path);
            }
        }
        Ok(folders)
    }

    /// Every stored thread's folder binding, deleted threads included, as `(thread id,
    /// folderPath)`, read from the thread records themselves, not their shells: worktree
    /// cleanup keeps any checkout that holds one. A binding that is not a string comes back
    /// as stored, or as `true` when it cannot be read.
    pub(crate) fn folder_bindings(&self) -> StoreResult<Vec<(String, Value)>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, json_type(thread, '$.folderPath'), json_extract(thread, '$.folderPath')
                 FROM threads WHERE json_type(thread, '$.folderPath') IS NOT NULL
                   AND json_type(thread, '$.folderPath') != 'null' ORDER BY rowid",
            )
            .map_err(err)?;
        stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let kind: String = row.get(1)?;
            let raw: rusqlite::types::Value = row.get(2)?;
            let binding = match (kind.as_str(), raw) {
                ("text", rusqlite::types::Value::Text(path)) => Value::String(path),
                (_, rusqlite::types::Value::Text(json)) => {
                    serde_json::from_str(&json).unwrap_or(Value::Bool(true))
                }
                (_, rusqlite::types::Value::Integer(n)) => Value::from(n),
                (_, rusqlite::types::Value::Real(n)) => Value::from(n),
                _ => Value::Bool(true),
            };
            Ok((id, binding))
        })
        .map_err(err)?
        .map(|row| row.map_err(err))
        .collect()
    }

    /// `getThreadWorktreePaths`: each live thread with a stored worktree path.
    pub(crate) fn worktree_bindings(&self) -> StoreResult<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, json_extract(shell, '$.worktreePath') FROM threads
                 WHERE deleted = 0 AND shell IS NOT NULL
                   AND json_extract(shell, '$.worktreePath') IS NOT NULL ORDER BY rowid",
            )
            .map_err(err)?;
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(err)?
            .map(|row| row.map_err(err))
            .collect()
    }

    pub(crate) fn limit_recovery_page(&self, after: &str) -> StoreResult<Vec<Value>> {
        let mut statement = self.conn.prepare(
            "SELECT shell FROM threads WHERE deleted = 0 AND json_extract(shell, '$.status') = 'failed'
                AND json_extract(shell, '$.lastErrorClass') = 'usage_limit' AND id > ?1 ORDER BY id LIMIT 32"
        ).map_err(err)?;
        statement
            .query_map([after], |row| row.get::<_, String>(0))
            .map_err(err)?
            .map(|row| parse(row.map_err(err)?))
            .collect()
    }

    /// The cleanup fields of the live shells of `ids` (`getThreadShell`).
    pub(crate) fn cleanup_shells(&self, ids: &[String]) -> StoreResult<Vec<Value>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT shell FROM threads WHERE id = ?1 AND deleted = 0 AND shell IS NOT NULL",
            )
            .map_err(err)?;
        let mut shells = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(text) = stmt
                .query_row([id], |row| row.get::<_, String>(0))
                .optional()
                .map_err(err)?
            {
                shells.push(cleanup_fields(parse(text)?));
            }
        }
        Ok(shells)
    }

    pub(crate) fn projects_snapshot(&self) -> StoreResult<Vec<Value>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT body FROM projects ORDER BY rowid")
            .map_err(err)?;
        let projects = json_rows(
            stmt.query_map([], |row| row.get::<_, String>(0))
                .map_err(err)?,
        )?
        .into_iter()
        .filter(|project| project["deletedAt"].is_null())
        .map(|project| shell_project(&project))
        .collect();
        Ok(projects)
    }

    /// The threads that own a task in a linked environment, which a trimmed shell keeps.
    pub(crate) fn remote_task_owners(&self) -> StoreResult<std::collections::HashSet<String>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT DISTINCT thread_id FROM entities
                 WHERE kind = 'subagents' AND json_type(body, '$.remoteChild') = 'object'
                   AND json_extract(body, '$.origin') = 'app_owned'
                   AND json_type(body, '$.childThreadId') IS NOT 'text'",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(err)?;
        rows.map(|row| row.map_err(err)).collect()
    }

    /// Shell changes after `after`, or `None` when retention already dropped some of them.
    pub(crate) fn shell_changes_since(&self, after: u64) -> StoreResult<Option<Vec<Value>>> {
        let pruned: i64 = self
            .conn
            .prepare_cached(
                "SELECT COALESCE((SELECT value FROM meta WHERE key = 'shell_pruned_through'), 0)",
            )
            .map_err(err)?
            .query_row([], |row| row.get(0))
            .map_err(err)?;
        // Every change above the pruned mark is kept.
        if (after as i64) < pruned {
            return Ok(None);
        }
        self.shell_changes_after(after).map(Some)
    }

    /// Whether a shell stream resumes from `after` with changes rather than a snapshot
    /// (`canResumeShellFrom`), for the socket's `afterSequence` and the HTTP `resumeFrom`: at
    /// most [`SHELL_RESUME_MAX_GAP`] events and [`SHELL_REPLAY_BUDGET_BYTES`] of them behind.
    pub(crate) fn shell_resumable(&self, after: u64) -> StoreResult<bool> {
        let high = self.high_water();
        if !crate::streams::can_replay(after, high, self.imported_through()) {
            return Ok(false);
        }
        if after == high {
            return Ok(true);
        }
        if high - after > SHELL_RESUME_MAX_GAP {
            return Ok(false);
        }
        let bytes: i64 = self
            .conn
            .prepare_cached(
                "SELECT COALESCE(SUM(length(CAST(event AS BLOB))), 0) FROM events
                 WHERE seq > ?1 AND seq <= ?2",
            )
            .map_err(err)?
            .query_row(params![after as i64, high as i64], |row| row.get(0))
            .map_err(err)?;
        if bytes > SHELL_REPLAY_BUDGET_BYTES {
            return Ok(false);
        }
        let pruned: i64 = self
            .conn
            .prepare_cached(
                "SELECT COALESCE((SELECT value FROM meta WHERE key = 'shell_pruned_through'), 0)",
            )
            .map_err(err)?
            .query_row([], |row| row.get(0))
            .map_err(err)?;
        Ok(i64::try_from(after).is_ok_and(|after| after >= pruned))
    }

    pub(crate) fn shell_changes_after(&self, after: u64) -> StoreResult<Vec<Value>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT item FROM shell_changes WHERE seq > ?1 ORDER BY seq")
            .map_err(err)?;
        let rows = json_rows(
            stmt.query_map([after as i64], |row| row.get::<_, String>(0))
                .map_err(err)?,
        )?;
        Ok(rows)
    }
}
