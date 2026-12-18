//! A real engine holding one thread bound to its own folder (`folderPath`), for the terminal
//! binding test and the refusal tests of the consumers that do not serve bound threads yet
//! (HTTP Files and definitions, Phase 2G-7).

use std::{path::PathBuf, sync::Arc};

use conn_engine::{Engine, EngineConfig, ProjectConfig, SqliteEngine, fake::FakeProvider};
use serde_json::json;

pub(crate) const THREAD: &str = "thread-bound";

pub(crate) struct Bound {
    pub dir: PathBuf,
    /// The project's root: a bound thread must never get it.
    pub project: String,
    /// The thread's own folder.
    pub folder: String,
    pub engine: Arc<SqliteEngine>,
}

impl Bound {
    pub(crate) fn engine(&self) -> Arc<dyn Engine> {
        self.engine.clone()
    }
}

impl Drop for Bound {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A store with [`THREAD`] bound to `<dir>/folder`; archived when `archived`.
pub(crate) async fn bound(name: &str, archived: bool) -> Bound {
    let dir =
        std::env::temp_dir().join(format!("conn-server-binding-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("project")).unwrap();
    std::fs::create_dir_all(dir.join("folder")).unwrap();
    let dir = std::fs::canonicalize(dir).unwrap();
    std::fs::write(dir.join("project/hello.txt"), "project").unwrap();
    std::fs::write(dir.join("folder/hello.txt"), "folder").unwrap();
    for root in ["project", "folder"] {
        std::fs::write(dir.join(root).join("pic.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    }
    let text = |p: PathBuf| p.to_str().unwrap().to_owned();
    let (project, folder) = (text(dir.join("project")), text(dir.join("folder")));
    let mut config = EngineConfig::new(dir.join("engine.sqlite"));
    config.projects = vec![ProjectConfig {
        title: "Project".into(),
        workspace_root: project.clone(),
    }];
    config.providers = vec![Arc::new(FakeProvider::new("claudeAgent"))];
    let engine = Arc::new(SqliteEngine::open(config).unwrap());
    let command = |value| conn_contract::from_json(value).unwrap();
    engine
        .dispatch(command(json!({
            "type": "thread.create", "commandId": "c1", "threadId": THREAD,
            "projectId": SqliteEngine::project_id_for(&project), "title": "Bound",
            "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "branch": null, "worktreePath": null, "createdBy": "user", "creationSource": "web",
        })))
        .await
        .unwrap();
    engine
        .seed_thread_fields(THREAD, json!({"folderPath": folder}))
        .await
        .unwrap();
    if archived {
        engine
            .dispatch(command(
                json!({"type": "thread.archive", "commandId": "c2", "threadId": THREAD}),
            ))
            .await
            .unwrap();
    }
    Bound {
        dir,
        project,
        folder,
        engine,
    }
}
