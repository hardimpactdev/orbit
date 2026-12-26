//! The local branches saved tasks start from or work on, when the engine gives a repository's
//! branches new names ([`conn_engine::SqliteEngine::rename_repositories`]). A run whose base is
//! missing falls back to another branch, so a base left on a former name would run the task on the
//! wrong commit without a word.

use std::{collections::HashMap, path::Path, sync::OnceLock};

use conn_app_db::AppHandle;
use conn_contract::from_json;
use conn_engine::{BoxFuture, BranchReferences, BranchRename};
use conn_vcs::former_names::renamed_revision;
use serde_json::Value;

use super::{ScheduledTasks, import_legacy_json};

/// The saved tasks of a server that starts: in `app.sqlite` until the service holds them.
#[derive(Debug)]
pub struct SavedBranches {
    app: AppHandle,
    service: OnceLock<ScheduledTasks>,
}

impl SavedBranches {
    /// Tasks a server from before `app.sqlite` left in its file are imported first, so they are
    /// renamed too.
    pub async fn open(app: AppHandle, state_dir: &Path, now_ms: i64) -> Self {
        if let Err(error) = import_legacy_json(&app, state_dir, now_ms).await {
            eprintln!("scheduled tasks: legacy JSON import failed: {error}");
        }
        Self {
            app,
            service: OnceLock::new(),
        }
    }

    /// From here on the service's own copy of each task changes with its row.
    pub fn attach(&self, service: ScheduledTasks) {
        let _ = self.service.set(service);
    }
}

impl BranchReferences for SavedBranches {
    fn rename(&self, change: BranchRename) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            match self.service.get() {
                Some(service) => service.rename_branch(&change).await,
                None => rename_rows(&self.app, &change).await.map(drop),
            }
        })
    }
}

impl ScheduledTasks {
    async fn rename_branch(&self, change: &BranchRename) -> Result<(), String> {
        let mut tasks = self.inner.tasks.lock().await;
        self.before_write().await?;
        let mut renamed = rename_rows(&self.inner.app, change).await?;
        if renamed.is_empty() {
            return Ok(());
        }
        for task in tasks.iter_mut() {
            if let Some(strategy) = renamed.remove(&task.id) {
                task.workspace_strategy =
                    from_json(strategy).map_err(|e| format!("bad workspaceStrategy: {e}"))?;
            }
        }
        drop(tasks);
        self.notify_changed();
        Ok(())
    }
}

/// Changes the rows, all or none, and answers the new strategy of each by its task ID.
async fn rename_rows(
    app: &AppHandle,
    change: &BranchRename,
) -> Result<HashMap<String, Value>, String> {
    app.scope(async || {
        laravel::db::transaction(async |tx| {
            let rows = laravel::db::query!(
                tx,
                "SELECT task_id, project_id, workspace_strategy_json FROM scheduled_tasks"
            )
            .select()
            .await?;
            let mut renamed = HashMap::new();
            for row in rows {
                let project: String = row.try_get("project_id")?;
                let strategy: String = row.try_get("workspace_strategy_json")?;
                // A row that does not parse is left for the service to report.
                let Ok(mut strategy) = serde_json::from_str::<Value>(&strategy) else {
                    continue;
                };
                if !change.projects.contains(&project) || !rename_in(&mut strategy, change) {
                    continue;
                }
                let id: String = row.try_get("task_id")?;
                let text = strategy.to_string();
                laravel::db::query!(
                    tx,
                    "UPDATE scheduled_tasks SET workspace_strategy_json = {text} WHERE task_id = {id}"
                )
                .update()
                .await?;
                renamed.insert(id, strategy);
            }
            Ok(renamed)
        })
        .await
    })
    .await
    .map_err(|error| format!("scheduled tasks: {error:#}"))
}

/// A new worktree names the branch it starts from. Any other strategy names the one it works on.
/// A new worktree's own `branch` is one still to be made, so it stays.
fn rename_in(strategy: &mut Value, change: &BranchRename) -> bool {
    let field = if strategy["type"] == "worktree" {
        "baseRef"
    } else {
        "branch"
    };
    let renamed = strategy[field]
        .as_str()
        .and_then(|text| renamed_revision(text, &change.name, &change.renamed));
    match renamed {
        Some(text) => {
            strategy[field] = Value::from(text);
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, sync::Arc, time::Duration};

    use conn_app_services::clock::SystemClock;
    use conn_engine::{Engine, EngineConfig, ProjectConfig, SqliteEngine, fake::FakeProvider};
    use serde_json::json;

    use super::*;
    use crate::{Config, EngineRunner, tests::input};

    fn git(cwd: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "git {args:?}: {error}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// Makes worktrees as the server's host does, with the fallback a saved base gets.
    struct Worktrees(PathBuf, conn_vcs::WorktreeSetups);
    impl conn_engine::EngineHost for Worktrees {
        fn provision_worktree(
            &self,
            request: conn_engine::WorktreeRequest,
        ) -> BoxFuture<'_, Result<conn_engine::ProvisionedWorktree, String>> {
            Box::pin(async move {
                let request = conn_vcs::setup::ProvisionRequest {
                    thread_id: request.thread_id,
                    project_root: request.project_root.into(),
                    base_ref: request.base_ref,
                    branch: request.branch,
                    start_from_origin: request.start_from_origin,
                    setup: None,
                    worktrees_dir: self.0.clone(),
                    submodules: None,
                    missing_base: request.missing_base,
                };
                let made = conn_vcs::setup::provision(&self.1, request).await;
                let made = made.map_err(|e| e.to_string())?;
                Ok(conn_engine::ProvisionedWorktree {
                    path: made.path.to_string_lossy().into_owned(),
                    branch: made.branch,
                })
            })
        }
    }

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A saved task whose runs start from a generated branch that only this machine has. The branch
    /// is renamed before the service holds the task, or later, when a volume that was away is back.
    #[tokio::test]
    async fn the_next_run_starts_from_the_commit_of_a_renamed_local_base() {
        for late in [false, true] {
            let name = format!("conn-saved-base-{}-{}", late, conn_support::uuid_v4());
            let dir = Dir(std::env::temp_dir().join(name));
            let repo = dir.0.join("repo");
            std::fs::create_dir_all(&repo).unwrap();
            let repo = repo.canonicalize().unwrap();
            git(&repo, &["init", "-q", "-b", "main"]);
            git(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
            git(&repo, &["checkout", "-q", "-b", "t3/0a1b2c3d"]);
            git(
                &repo,
                &["commit", "-q", "--allow-empty", "-m", "unpublished"],
            );
            let base = git(&repo, &["rev-parse", "HEAD"]);
            git(&repo, &["checkout", "-q", "main"]);

            let root = repo.to_str().unwrap().to_owned();
            let project = SqliteEngine::project_id_for(&root);
            let database = dir.0.join("engine.sqlite");
            let engine = || {
                let mut config = EngineConfig::new(database.clone());
                config.home = Some(dir.0.join("home"));
                let worktrees = Worktrees(dir.0.join("worktrees"), Default::default());
                config.host = Some(Arc::new(worktrees));
                config.projects = vec![ProjectConfig {
                    title: "Project".into(),
                    workspace_root: root.clone(),
                }];
                config.providers = vec![Arc::new(FakeProvider::new("claudeAgent"))];
                Arc::new(SqliteEngine::open(config).unwrap())
            };
            let app = AppHandle::boot_with_options(&dir.0, None, None)
                .await
                .unwrap();
            let start = async |engine: &Arc<SqliteEngine>| {
                ScheduledTasks::start(Config {
                    app: app.clone(),
                    state_dir: dir.0.clone(),
                    clock: Arc::new(SystemClock),
                    zone: jiff::tz::TimeZone::UTC,
                    runner: Arc::new(EngineRunner::new(engine.clone())),
                    secret_requests: None,
                    start_timer: false,
                })
                .await
                .unwrap()
            };
            {
                let engine = engine();
                let service = start(&engine).await;
                for (id, project) in [("here", project.as_str()), ("elsewhere", "project:other")] {
                    let task = input(json!({"id": id, "projectId": project,
                        "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
                        "workspaceStrategy": {"type": "worktree", "baseRef": "t3/0a1b2c3d",
                            "startFromOrigin": false}}));
                    service.upsert(task).await.unwrap();
                }
                service.stop().await;
                engine.shutdown().await;
            }
            // As a store from before the rename opens.
            rusqlite::Connection::open(&database)
                .unwrap()
                .execute_batch("DROP TABLE former_repositories; PRAGMA user_version = 6;")
                .unwrap();

            let engine = engine();
            let saved = SavedBranches::open(app.clone(), &dir.0, 0).await;
            let service = if late {
                let service = start(&engine).await;
                saved.attach(service.clone());
                assert!(!engine.rename_repositories(&saved).await, "all done");
                service
            } else {
                assert!(!engine.rename_repositories(&saved).await, "all done");
                start(&engine).await
            };
            let base_of = async |id: &str| {
                let task = service.find(id).await.unwrap();
                conn_contract::to_json(&task.workspace_strategy)["baseRef"].clone()
            };
            assert_eq!(base_of("here").await, "conn/0a1b2c3d", "late: {late}");
            assert_eq!(base_of("elsewhere").await, "t3/0a1b2c3d", "late: {late}");

            let run = service.run_now("here").await.unwrap();
            let thread = run.thread_id.unwrap_or_else(|| panic!("{:?}", run.task));
            let mut worktree = Value::Null;
            for _ in 0..300 {
                let shell = engine.get_thread_projection(thread.clone().into()).await;
                worktree = shell.unwrap()["thread"]["worktreePath"].clone();
                if worktree.is_string() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let worktree = PathBuf::from(worktree.as_str().expect("a worktree"));
            assert_eq!(git(&worktree, &["rev-parse", "HEAD"]), base, "late: {late}");
            service.stop().await;
            engine.shutdown().await;
        }
    }
}
