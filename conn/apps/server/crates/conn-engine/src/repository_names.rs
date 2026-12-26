//! Gives the refs and branch config an older server wrote Conn's names, once per store
//! ([`conn_vcs::former_names`]). Step 7 of the schema renames the refs the store itself holds.

use std::{collections::HashSet, path::PathBuf, time::Duration};

use crate::engine::SqliteEngine;

const DONE_KEY: &str = "repositories_renamed_v1";
/// A folder on a mount that hangs must not keep the server from starting.
const LIMIT: Duration = Duration::from_secs(20);

/// Each folder a thread or project works in, or has checkpoints of.
const FOLDERS_SQL: &str = "
SELECT workspace_root FROM projects
UNION SELECT json_extract(body, '$.cwd') FROM entities
  WHERE kind = 'checkpointScopes' AND json_valid(body)
UNION SELECT json_extract(thread, '$.worktreePath') FROM threads WHERE json_valid(thread)
UNION SELECT json_extract(thread, '$.folderPath') FROM threads WHERE json_valid(thread)";

impl SqliteEngine {
    /// Call it before anything reads a checkpoint or a branch's base, and never for a copy of
    /// another server's state: the repositories belong to the original. A repository that fails
    /// is reported and tried again at the next start.
    pub async fn rename_repositories(&self) {
        let done = match tokio::time::timeout(LIMIT, self.rename_each_repository()).await {
            Ok(result) => result,
            Err(_) => Err(format!("not finished after {} s", LIMIT.as_secs())),
        };
        if let Err(error) = done {
            eprintln!("conn-engine: could not rename every repository's T3 refs: {error}");
        }
    }

    async fn rename_each_repository(&self) -> Result<(), String> {
        let folders = self
            .inner
            .db(|store| {
                let conn = store.raw();
                let done = conn
                    .prepare("SELECT 1 FROM meta WHERE key = ?1")?
                    .exists([DONE_KEY])?;
                if done {
                    return Ok(None);
                }
                conn.prepare(FOLDERS_SQL)?
                    .query_map([], |row| row.get::<_, Option<String>>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map(Some)
            })
            .await
            .map_err(|e| e.to_string())?;
        let Some(folders) = folders else {
            return Ok(());
        };
        let mut seen = HashSet::new();
        let mut failed = None;
        for folder in folders.into_iter().flatten().map(PathBuf::from) {
            let renamed = async {
                let repository = conn_vcs::former_names::repository(&folder).await?;
                if repository.is_some_and(|repository| seen.insert(repository)) {
                    conn_vcs::former_names::rename(&folder).await?;
                }
                Ok::<_, conn_vcs::VcsError>(())
            };
            if let Err(error) = renamed.await {
                failed = Some(format!("{}: {error}", folder.display()));
            }
        }
        if let Some(error) = failed {
            return Err(error);
        }
        self.inner
            .db(|store| {
                store.raw().execute(
                    "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, 1)",
                    [DONE_KEY],
                )
            })
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}
