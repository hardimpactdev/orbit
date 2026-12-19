//! A real engine whose threads are bound to their own folders under a project id this server
//! has no row for (7D-8a), for the rowless Files, VCS and checkout-guard tests (7D-8b).

use std::{path::Path, sync::Arc, time::Duration};

use conn_engine::{Engine, EngineConfig, ProjectConfig, SqliteEngine, fake::FakeProvider};
use serde_json::json;

/// The project id every launch names. No engine here registers it.
pub(crate) const ROWLESS: &str = "project:rowless";

pub(crate) struct Rowless {
    /// The temp folder (canonical), removed on drop.
    pub dir: std::path::PathBuf,
    /// The one registered project's root: a rowless thread never gets it.
    pub project: String,
    pub engine: Arc<SqliteEngine>,
}

impl Drop for Rowless {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(crate) fn git(cwd: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A repository at `path` on `main` with one commit holding `files`.
pub(crate) fn repo(path: &Path, files: &[(&str, &str)]) {
    std::fs::create_dir_all(path).unwrap();
    git(path, &["init", "-q", "-b", "main"]);
    for (name, contents) in files {
        let file = path.join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, contents).unwrap();
    }
    git(path, &["add", "."]);
    git(path, &["commit", "-qm", "init"]);
}

impl Rowless {
    /// A store with one registered project (`<dir>/project`) and no thread.
    pub(crate) fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "conn-server-rowless-{name}-{}",
            conn_support::uuid_v4()
        ));
        std::fs::create_dir_all(dir.join("project")).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        std::fs::write(dir.join("project/hello.txt"), "project").unwrap();
        let project = dir.join("project").to_str().unwrap().to_owned();
        let mut config = EngineConfig::new(dir.join("engine.sqlite"));
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: project.clone(),
        }];
        config.providers = vec![Arc::new(FakeProvider::new("claudeAgent"))];
        let engine = Arc::new(SqliteEngine::open(config).unwrap());
        Self {
            dir,
            project,
            engine,
        }
    }

    pub(crate) fn engine(&self) -> Arc<dyn Engine> {
        self.engine.clone()
    }

    /// `<dir>/<rel>` as a string.
    pub(crate) fn path(&self, rel: &str) -> String {
        self.dir.join(rel).to_str().unwrap().to_owned()
    }

    /// Launches thread `id`, titled `title`, bound to `folder` under [`ROWLESS`]. The text
    /// `hang` keeps its first run working.
    pub(crate) async fn launch(&self, id: &str, title: &str, folder: &str, text: &str) {
        let input = json!({
            "commandId": format!("launch-{id}"), "threadId": id, "projectId": ROWLESS,
            "title": title,
            "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "workspaceStrategy": {"type": "existing_folder", "folderPath": folder},
            "initialMessage": {"messageId": format!("m-{id}"), "text": text, "attachments": []},
        });
        if let Err(error) = self.engine.launch_thread(input).await {
            panic!("the rowless launch of {id} was refused: {error:?}");
        }
    }

    pub(crate) async fn archive(&self, id: &str) {
        self.engine
            .dispatch(
                conn_contract::from_json(json!({
                    "type": "thread.archive", "commandId": format!("archive-{id}"), "threadId": id,
                }))
                .unwrap(),
            )
            .await
            .unwrap();
    }

    /// Waits until `id` has an active run and returns its working-thread row.
    pub(crate) async fn until_working(&self, id: &str) -> conn_engine::WorkingThread {
        for _ in 0..300 {
            let threads = self.engine.working_threads().await.unwrap();
            if let Some(thread) = threads.into_iter().find(|t| t.id == id) {
                return thread;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{id} never started working");
    }

    /// No project row was made for the rowless id or any folder: the registered project is
    /// still the only one.
    pub(crate) async fn assert_no_project_made(&self) {
        let projects = self.engine.projects_snapshot().await.unwrap();
        let roots: Vec<_> = projects
            .iter()
            .map(|p| p["workspaceRoot"].as_str().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(roots, std::slice::from_ref(&self.project), "{projects:?}");
        assert!(projects.iter().all(|p| p["id"] != ROWLESS));
    }
}
