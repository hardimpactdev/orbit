//! Gives the refs, branch config and branches an older server named Conn's names
//! ([`conn_vcs::former_names`]), once per repository. Step 7 of the schema renames the refs the
//! store itself holds and lists the folders (`former_repositories`). A folder leaves the list when
//! its repository was renamed, so one on a volume that is away is renamed when it is back.

use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use conn_vcs::former_names;
use serde_json::Value;

use crate::{
    engine::{Inner, SqliteEngine},
    store::{Draft, StoreResult, Tx},
};

/// A folder on a mount that hangs must not keep the server from starting.
const START_LIMIT: Duration = Duration::from_secs(20);
const RETRY_EVERY: Duration = Duration::from_secs(60);

impl SqliteEngine {
    /// Renames what can be read now. Call it before anything reads a checkpoint or a branch, and
    /// never for a copy of another server's state: the repositories belong to the original.
    /// Answers a task that goes on with the folders still listed, `None` when there is none.
    pub async fn rename_repositories(&self) -> Option<tokio::task::JoinHandle<()>> {
        let inner = Arc::clone(&self.inner);
        let pass = tokio::time::timeout(START_LIMIT, rename_listed(&inner));
        let left = pass.await.unwrap_or(Ok(true)).unwrap_or_else(|error| {
            report(&error);
            true
        });
        left.then(|| {
            tokio::spawn(async move {
                let mut last = None;
                loop {
                    tokio::time::sleep(RETRY_EVERY).await;
                    match rename_listed(&inner).await {
                        Ok(false) => return,
                        Ok(true) => last = None,
                        // The same failure every minute is one line.
                        Err(error) if last.as_ref() == Some(&error) => {}
                        Err(error) => {
                            report(&error);
                            last = Some(error);
                        }
                    }
                }
            })
        })
    }
}

fn report(error: &str) {
    eprintln!("conn-engine: a repository keeps its former ref and branch names for now: {error}");
}

/// One pass over the listed folders. Answers whether any is left waiting; an error names the last
/// repository that could be read but not renamed.
pub(crate) async fn rename_listed(inner: &Inner) -> Result<bool, String> {
    let folders = inner
        .db(|store| -> rusqlite::Result<Vec<String>> {
            store
                .raw()
                .prepare("SELECT folder FROM former_repositories")?
                .query_map([], |row| row.get(0))?
                .collect()
        })
        .await
        .map_err(|e| e.to_string())?;
    let mut renamed = HashSet::new();
    let mut left = false;
    let mut failed = None;
    for folder in folders {
        let path = Path::new(&folder);
        let done = match former_names::repository(path).await {
            Ok(None) => Ok(false),
            Ok(Some(repository)) if renamed.contains(&repository) => Ok(true),
            Ok(Some(repository)) => rename_one(inner, path, &repository).await.map(|()| {
                renamed.insert(repository);
                true
            }),
            Err(error) => Err(error.to_string()),
        };
        match done {
            Ok(true) => {
                inner
                    .db(move |store| {
                        store.raw().execute(
                            "DELETE FROM former_repositories WHERE folder = ?1",
                            [folder],
                        )
                    })
                    .await
                    .map_err(|e| e.to_string())?;
            }
            Ok(false) => left = true,
            Err(error) => failed = Some(format!("{folder}: {error}")),
        }
    }
    failed.map_or(Ok(left), Err)
}

async fn rename_one(inner: &Inner, cwd: &Path, repository: &Path) -> Result<(), String> {
    former_names::rename(cwd).await.map_err(|e| e.to_string())?;
    let branches = former_names::branches(cwd)
        .await
        .map_err(|e| e.to_string())?;
    if branches.is_empty() {
        return Ok(());
    }
    let bound = bound_threads(inner, repository, &branches).await?;
    let mut failed = None;
    for (name, renamed) in branches {
        // The threads go first: a stop in between leaves the branch to be renamed again, while a
        // renamed branch would no longer say which threads it had.
        let threads = bound.get(&name).cloned().unwrap_or_default();
        bind(inner, threads.clone(), &renamed).await?;
        if let Err(error) = former_names::rename_branch(cwd, &name, &renamed).await {
            bind(inner, threads, &name).await?;
            failed = Some(error.to_string());
        }
    }
    failed.map_or(Ok(()), Err)
}

/// A thread's ID and branch, the folder it works in, and its project's.
type OnBranch = (String, String, Option<String>, Option<String>);

/// The threads on each of `branches` in `repository`. A deleted thread counts: the cleanup of its
/// worktree goes by the branch it had.
async fn bound_threads(
    inner: &Inner,
    repository: &Path,
    branches: &[(String, String)],
) -> Result<BTreeMap<String, Vec<String>>, String> {
    // A stop between the two steps of an earlier pass left the thread on the new name.
    let former: BTreeMap<String, String> = branches
        .iter()
        .flat_map(|(name, renamed)| {
            [
                (name.clone(), name.clone()),
                (renamed.clone(), name.clone()),
            ]
        })
        .collect();
    let threads = inner
        .db(|store| -> rusqlite::Result<Vec<OnBranch>> {
            store
                .raw()
                .prepare(
                    "SELECT t.id, json_extract(t.thread, '$.branch'),
                       COALESCE(json_extract(t.thread, '$.worktreePath'),
                                json_extract(t.thread, '$.folderPath')),
                       (SELECT workspace_root FROM projects WHERE id = t.project_id)
                     FROM threads t
                     WHERE json_valid(t.thread)
                       AND json_type(t.thread, '$.branch') = 'text'",
                )?
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })?
                .collect()
        })
        .await
        .map_err(|e| e.to_string())?;
    let mut repositories: BTreeMap<PathBuf, Option<PathBuf>> = BTreeMap::new();
    let mut bound: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (id, branch, folder, root) in threads {
        let Some(name) = former.get(&branch) else {
            continue;
        };
        // A worktree that is gone, or away, belongs to its project's repository.
        for folder in [folder, root].into_iter().flatten().map(PathBuf::from) {
            let found = match repositories.get(&folder) {
                Some(found) => found.clone(),
                None => {
                    let found = former_names::repository(&folder)
                        .await
                        .map_err(|e| e.to_string())?;
                    repositories.insert(folder, found.clone());
                    found
                }
            };
            if let Some(found) = found {
                if found == repository {
                    bound.entry(name.clone()).or_default().push(id);
                }
                break;
            }
        }
    }
    Ok(bound)
}

async fn bind(inner: &Inner, threads: Vec<String>, branch: &str) -> Result<(), String> {
    if threads.is_empty() {
        return Ok(());
    }
    let branch = branch.to_owned();
    inner
        .write(move |tx| {
            for id in &threads {
                bind_thread(tx, id, &branch)?;
            }
            Ok(())
        })
        .await
}

fn bind_thread(tx: &mut Tx<'_>, id: &str, branch: &str) -> StoreResult<()> {
    match tx.thread(id)? {
        // Clients that resume from an event cursor must see the name too.
        Some(mut thread) => {
            if thread["branch"] != branch {
                thread["branch"] = Value::from(branch);
                tx.append(Draft::new(id, "thread.metadata-updated", thread).payload_instance())?;
            }
        }
        None => tx.set_deleted_branch(id, branch)?,
    }
    Ok(())
}
