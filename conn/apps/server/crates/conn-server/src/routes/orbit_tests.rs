//! The sidecar routes over real HTTP, on an engine with the scripted fake provider and a
//! throwaway project folder or git repository.

use std::{path::PathBuf, process::Command, sync::Arc, time::Duration};

use conn_contract::from_json;
use conn_engine::{Engine, EngineConfig, ProjectConfig, SqliteEngine};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::{AppState, auth, table::MethodTable};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("conn-orbit-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(std::fs::canonicalize(&dir).unwrap())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(cwd: &std::path::Path, args: &[&str]) {
    let out = Command::new("git")
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

struct Server {
    _dir: TempDir,
    root: PathBuf,
    addr: std::net::SocketAddr,
    engine: Arc<SqliteEngine>,
    auth: Arc<auth::AuthStore>,
    /// The engine's one provider: a test sends its sessions typed provider events.
    fake: Arc<conn_engine::fake::FakeProvider>,
    /// A session with every standard scope.
    token: String,
    /// A session without `orchestration:read`.
    narrow: String,
    /// The Orbit agent's observer session: `orchestration:read` and the observer subject.
    observer: String,
}

async fn serve() -> Server {
    let dir = TempDir::new();
    let root = dir.0.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "test"]);
    git(&root, &["config", "user.email", "test@example.com"]);
    std::fs::write(root.join("a.txt"), "one\n").unwrap();
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "init"]);
    serve_in(dir, root).await
}

/// Event and history tests need completed turns even without Git checkpoints.
async fn serve_folder() -> Server {
    let dir = TempDir::new();
    let root = dir.0.join("project");
    std::fs::create_dir(&root).unwrap();
    serve_in(dir, root).await
}

/// A server over `dir` whose one project is the folder at `root`.
async fn serve_in(dir: TempDir, root: PathBuf) -> Server {
    let projects = vec![ProjectConfig {
        title: "Project".into(),
        workspace_root: root.to_string_lossy().into_owned(),
    }];
    serve_with(dir, root, projects).await
}

/// [`serve_in`] with `projects` as the Conn Server's project rows: none for a rowless Conn Server.
async fn serve_with(dir: TempDir, root: PathBuf, projects: Vec<ProjectConfig>) -> Server {
    let mut config = EngineConfig::new(dir.0.join("engine.sqlite"));
    config.projects = projects;
    let fake = Arc::new(conn_engine::fake::FakeProvider::new("claudeAgent"));
    config.providers = vec![fake.clone()];
    // As `serve` sets it for every server but an inert copy.
    config.checkpoints = true;
    let engine = Arc::new(SqliteEngine::open(config).unwrap());
    let auth = auth::AuthStore::in_memory();
    let issue_as = |scopes: Vec<String>, subject: Option<&str>| {
        auth.issue_session(auth::SessionRequest {
            scopes,
            label: None,
            subject: subject.map(str::to_owned),
            ttl_ms: auth::SESSION_TTL_MS,
        })
        .unwrap()
        .token
    };
    let issue = |scopes: Vec<String>| issue_as(scopes, None);
    let observer = issue_as(
        vec!["orchestration:read".into()],
        Some("orbit-agent-conn-observe"),
    );
    let token = issue(
        auth::STANDARD_SCOPES
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
    );
    let narrow = issue(vec!["terminal:read".into()]);
    let state = AppState {
        table: Arc::new(MethodTable::new()),
        auth: auth.clone(),
        descriptor: crate::environment::fixed_descriptor(crate::environment::descriptor(
            "env-test", "Test", false, None,
        )),
        engine: Some(engine.clone()),
        deps: Default::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, crate::http::router(state)).await });
    Server {
        _dir: dir,
        root,
        addr,
        engine,
        fake,
        token,
        narrow,
        observer,
        auth,
    }
}

impl Server {
    fn project_id(&self) -> String {
        SqliteEngine::project_id_for(&self.root.to_string_lossy())
    }

    async fn create(&self, thread: &str) {
        let create = json!({
            "type": "thread.create", "commandId": format!("{thread}:create"), "threadId": thread,
            "projectId": self.project_id(), "title": "Secret title",
            "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "branch": null, "worktreePath": null, "createdBy": "user", "creationSource": "web",
        });
        self.engine
            .dispatch(from_json(create).unwrap())
            .await
            .ok()
            .unwrap();
    }

    async fn send(&self, thread: &str, n: u32, text: &str) {
        let message = json!({
            "type": "message.dispatch", "commandId": format!("{thread}:send:{n}"),
            "threadId": thread, "messageId": format!("message:{thread}:{n}"), "text": text,
            "attachments": [], "dispatchMode": {"type": "start_immediately"},
            "createdBy": "user", "creationSource": "web",
        });
        self.engine
            .dispatch(from_json(message).unwrap())
            .await
            .ok()
            .unwrap();
    }

    /// GET `path` with `token`: the status and the body as JSON (null when not JSON).
    async fn get(&self, path: &str, token: Option<&str>) -> (u16, Value) {
        let mut stream = tokio::net::TcpStream::connect(self.addr).await.unwrap();
        let auth = token.map_or(String::new(), |t| format!("authorization: Bearer {t}\r\n"));
        let request = format!("GET {path} HTTP/1.1\r\nhost: x\r\n{auth}connection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let status = text[9..12].parse().unwrap();
        let body = text.split_once("\r\n\r\n").map_or("", |(_, b)| b);
        (status, serde_json::from_str(body).unwrap_or(Value::Null))
    }

    /// Waits until `field` of the thread's latest shell row is `want`.
    async fn wait_shell(&self, thread: &str, field: &str, want: &str) {
        for _ in 0..500 {
            let shell = self.engine.shell_snapshot().await.ok().unwrap();
            if shell["threads"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["id"] == thread && t[field] == want)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("thread {thread} never had {field} {want}");
    }

    /// Waits until the thread's latest run settled and `turns` turns are captured.
    async fn wait_turns(&self, thread: &str, turns: u64) {
        for _ in 0..500 {
            let shell = self.engine.shell_snapshot().await.unwrap();
            let settled = shell["threads"].as_array().unwrap().iter().any(|t| {
                t["id"] == thread && matches!(t["status"].as_str(), Some("completed" | "failed"))
            });
            let diff = self.engine.thread_line_diff(thread).await.unwrap();
            if settled && diff.is_some_and(|d| d["turns"] == turns) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let shell = self.engine.shell_snapshot().await.unwrap();
        let row = shell["threads"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == thread)
            .cloned();
        let diff = self.engine.thread_line_diff(thread).await;
        panic!(
            "thread {thread} never reached {turns} captured turns: status {:?}, diff {diff:?}",
            row.map(|r| r["status"].clone())
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn every_route_needs_a_session_with_orchestration_read() {
    let server = serve().await;
    for path in [
        "/api/orbit/events",
        "/api/orbit/threads/t1/usage",
        "/api/orbit/threads/t1/line-diff",
        "/api/orbit/work",
        "/api/orbit/threads/t1/export",
        "/api/orbit/threads/t1/children",
    ] {
        let (status, body) = server.get(path, None).await;
        assert_eq!(status, 401, "{path}");
        assert_eq!(body["code"], "auth_invalid");
        let (status, body) = server.get(path, Some("not-a-token")).await;
        assert_eq!(status, 401, "{path}");
        assert_eq!(body["reason"], "invalid_credential");
        let (status, body) = server.get(path, Some(&server.narrow)).await;
        assert_eq!(status, 403, "{path}");
        assert_eq!(body["requiredPermission"], "orchestration:read");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn usage_and_line_diff_follow_a_threads_turns() {
    let server = serve().await;
    let (status, body) = server
        .get("/api/orbit/threads/nope/usage", Some(&server.token))
        .await;
    assert_eq!((status, &body["reason"]), (404, &json!("thread_not_found")));
    let (status, _) = server
        .get("/api/orbit/threads/nope/line-diff", Some(&server.token))
        .await;
    assert_eq!(status, 404);

    server.create("t1").await;
    server.send("t1", 1, "usage").await;
    server.wait_turns("t1", 1).await;
    // The second turn changes the checkout: one line changed, one added, one new file.
    std::fs::write(server.root.join("a.txt"), "ONE\ntwo\n").unwrap();
    std::fs::write(server.root.join("b.txt"), "b\n").unwrap();
    server.send("t1", 2, "usage").await;
    server.wait_turns("t1", 2).await;

    let (status, usage) = server
        .get("/api/orbit/threads/t1/usage", Some(&server.token))
        .await;
    assert_eq!(status, 200, "{usage}");
    assert_eq!(usage["threadId"], "t1");
    assert_eq!(usage["totals"]["inputTokens"], 2400);
    assert_eq!(usage["totals"]["cachedInputTokens"], 1600);
    assert_eq!(usage["totals"]["outputTokens"], 600);
    assert_eq!(usage["totals"]["turns"], 2);
    assert_eq!(usage["models"].as_array().unwrap().len(), 1);
    assert_eq!(usage["models"][0]["model"], "fake-model");
    assert_eq!(usage["models"][0]["provider"], "claudeAgent");
    assert_eq!(usage["costUsd"], Value::Null);
    assert_eq!(usage["costSource"], "unreported");

    let (status, diff) = server
        .get("/api/orbit/threads/t1/line-diff", Some(&server.token))
        .await;
    assert_eq!(status, 200, "{diff}");
    assert_eq!(
        diff,
        json!({"threadId": "t1", "turns": 2, "files": 2, "additions": 3, "deletions": 1})
    );
}

#[tokio::test(flavor = "current_thread")]
async fn work_lists_unpushed_commits_and_uncommitted_changes() {
    let server = serve().await;
    let (status, body) = server.get("/api/orbit/work", Some(&server.token)).await;
    assert_eq!(status, 200, "{body}");
    // No remote: the one commit is unpushed.
    assert_eq!(body["state"], "dirty");
    let checkout = &body["checkouts"][0];
    assert_eq!(checkout["path"], server.root.to_string_lossy().as_ref());
    assert_eq!(checkout["projectId"], server.project_id());
    assert_eq!(checkout["work"]["hasRemote"], false);
    assert_eq!(checkout["work"]["unpushed"]["count"], 1);
    assert_eq!(
        checkout["work"]["unpushed"]["commits"][0]["subject"],
        "init"
    );
    assert_eq!(checkout["work"]["uncommitted"]["files"], 0);
    assert_eq!(checkout["reason"], Value::Null);

    std::fs::write(server.root.join("c.txt"), "c\n").unwrap();
    let (_, body) = server.get("/api/orbit/work", Some(&server.token)).await;
    let work = &body["checkouts"][0]["work"];
    assert_eq!(work["uncommitted"]["files"], 1);
    assert_eq!(work["uncommitted"]["paths"], json!(["c.txt"]));
    assert_eq!(work["state"], "dirty");
    assert_eq!(work["uncommitted"]["exact"], true);

    // A merge stopped at a conflict is still work, and says that nobody resolved it.
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(&server.root)
            .output()
            .unwrap()
            .status
            .success()
    };
    assert!(git(&["add", "c.txt"]) && git(&["commit", "-qm", "ours"]));
    assert!(git(&["checkout", "-q", "-b", "theirs", "HEAD~1"]));
    std::fs::write(server.root.join("c.txt"), "other\n").unwrap();
    assert!(git(&["add", "c.txt"]) && git(&["commit", "-qm", "theirs"]));
    assert!(!git(&["merge", "-q", "@{-1}"]));
    let (_, body) = server.get("/api/orbit/work", Some(&server.token)).await;
    assert_eq!(body["state"], "dirty");
    let work = &body["checkouts"][0]["work"];
    assert_eq!(work["state"], "conflicted");
    assert_eq!(work["uncommitted"]["paths"], json!(["c.txt"]));
}

/// A repository whose one commit is pushed to a bare remote: clean.
fn clean_repo(dir: &std::path::Path) {
    let remote = dir.join("remote.git");
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(dir, &["init", "-q", "--bare", "remote.git"]);
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("a.txt"), "a\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    git(
        &repo,
        &["remote", "add", "origin", &remote.to_string_lossy()],
    );
    git(&repo, &["push", "-q", "-u", "origin", "main"]);
}

#[tokio::test(flavor = "current_thread")]
async fn work_past_the_limit_is_never_clean() {
    let dir = TempDir::new();
    for name in ["a", "b", "c"] {
        clean_repo(&dir.0.join(name));
    }
    let all = || {
        ["a", "b", "c"]
            .map(|name| {
                let repo = dir.0.join(name).join("repo");
                (
                    repo.to_string_lossy().into_owned(),
                    super::Checkout::default(),
                )
            })
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>()
    };

    let body = super::read_work(all(), 3).await;
    assert_eq!(body["state"], "clean", "{body}");
    assert_eq!(body["truncated"], false);

    // Two of three read: the third is unread, so the answer is unknown, not clean.
    let body = super::read_work(all(), 2).await;
    assert_eq!(body["state"], "unknown", "{body}");
    assert_eq!(body["truncated"], true);
    assert_eq!(body["checkouts"].as_array().unwrap().len(), 2);
    assert!(
        body["checkouts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["work"]["state"] == "clean")
    );

    // A dirty listed checkout still makes the answer dirty.
    std::fs::write(dir.0.join("a").join("repo").join("new.txt"), "n\n").unwrap();
    let body = super::read_work(all(), 2).await;
    assert_eq!(body["state"], "dirty", "{body}");
    assert_eq!(body["truncated"], true);
}

#[tokio::test(flavor = "current_thread")]
async fn work_reads_an_archived_threads_worktree() {
    let dir = TempDir::new();
    clean_repo(&dir.0.join("project"));
    clean_repo(&dir.0.join("worktree"));
    let worktree = dir.0.join("worktree").join("repo");
    let root = dir.0.join("project").join("repo");
    let server = serve_in(dir, root).await;

    let create = json!({
        "type": "thread.create", "commandId": "archived:create", "threadId": "archived",
        "projectId": server.project_id(), "title": "Archived",
        "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
        "runtimeMode": "full-access", "interactionMode": "default",
        "branch": "main", "worktreePath": worktree.to_string_lossy(),
        "createdBy": "user", "creationSource": "web",
    });
    let archive = json!({"type": "thread.archive", "commandId": "archived:archive",
        "threadId": "archived"});
    for command in [create, archive] {
        server
            .engine
            .dispatch(from_json(command).unwrap())
            .await
            .ok()
            .unwrap();
    }
    let shell = server.engine.shell_snapshot().await.unwrap();
    assert!(
        shell["threads"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["id"] != "archived"),
        "the thread is archived: {shell}"
    );

    let (status, body) = server.get("/api/orbit/work", Some(&server.token)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["state"], "clean", "{body}");

    // Uncommitted work in the archived thread's worktree, and nowhere else.
    std::fs::write(worktree.join("new.txt"), "n\n").unwrap();
    let (_, body) = server.get("/api/orbit/work", Some(&server.token)).await;
    assert_eq!(body["state"], "dirty", "{body}");
    assert_eq!(body["truncated"], false);
    let row = body["checkouts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["path"] == worktree.to_string_lossy().as_ref())
        .unwrap_or_else(|| panic!("the worktree is listed: {body}"));
    assert_eq!(row["threadIds"], json!(["archived"]));
    assert_eq!(row["projectId"], server.project_id());
    assert_eq!(row["work"]["uncommitted"]["paths"], json!(["new.txt"]));
}

/// The `/work` checkouts of a shell, as `(path, projectId, threadIds)`, sorted by path.
fn listed(shell: &Value) -> Vec<(String, Value, Vec<String>)> {
    super::checkouts(shell)
        .into_iter()
        .map(|(path, checkout)| (path, checkout.project_id, checkout.thread_ids))
        .collect()
}

fn ids(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

/// A Conn Server with no project rows names each rowless thread's bound folder, once per folder,
/// with no project and every thread bound there.
#[test]
fn work_checkouts_name_rowless_bound_folders() {
    let shell = json!({
        "projects": [],
        "threads": [
            {"id": "t1", "projectId": "project:derived", "worktreePath": null,
             "folderPath": "/srv/workspace"},
            {"id": "t2", "projectId": null, "worktreePath": null,
             "folderPath": "/srv/workspace"},
            {"id": "third", "projectId": null, "worktreePath": null, "folderPath": "/srv/other"},
            // The same thread twice (a live and an archived read) is listed once.
            {"id": "t1", "projectId": null, "worktreePath": null,
             "folderPath": "/srv/workspace"},
        ],
    });
    assert_eq!(
        listed(&shell),
        [
            ("/srv/other".into(), Value::Null, ids(&["third"])),
            ("/srv/workspace".into(), Value::Null, ids(&["t1", "t2"])),
        ]
    );
}

/// A bound folder that is a project's root joins that project's checkout: the project id
/// stays, the thread is added once, and no second checkout is made.
#[test]
fn work_checkouts_merge_a_bound_folder_into_its_project_root() {
    let shell = json!({
        "projects": [{"id": "p1", "workspaceRoot": "/srv/workspace"}],
        "threads": [
            {"id": "t1", "projectId": "p1", "worktreePath": null,
             "folderPath": "/srv/workspace"},
            {"id": "t2", "projectId": "other", "worktreePath": null,
             "folderPath": "/srv/workspace"},
            {"id": "t1", "projectId": "p1", "worktreePath": null,
             "folderPath": "/srv/workspace"},
        ],
    });
    assert_eq!(
        listed(&shell),
        [("/srv/workspace".into(), json!("p1"), ids(&["t1", "t2"]))]
    );
}

/// A thread that names a folder and a worktree is listed under each, so teardown reads both
/// the task checkout and the worktree. A project row keeps its id on the folder, and the
/// worktree takes the thread's project as before.
#[test]
fn work_checkouts_list_both_the_folder_and_the_worktree_of_a_thread() {
    let thread = json!({"id": "t1", "projectId": "p1", "worktreePath": "/srv/workspace/.worktrees/foo",
        "folderPath": "/srv/workspace"});
    let rowless = json!({"projects": [], "threads": [thread]});
    assert_eq!(
        listed(&rowless),
        [
            ("/srv/workspace".into(), Value::Null, ids(&["t1"])),
            (
                "/srv/workspace/.worktrees/foo".into(),
                json!("p1"),
                ids(&["t1"])
            ),
        ]
    );
    let with_row = json!({
        "projects": [{"id": "p1", "workspaceRoot": "/srv/workspace"}],
        "threads": [thread],
    });
    assert_eq!(
        listed(&with_row),
        [
            ("/srv/workspace".into(), json!("p1"), ids(&["t1"])),
            (
                "/srv/workspace/.worktrees/foo".into(),
                json!("p1"),
                ids(&["t1"])
            ),
        ]
    );
    // A worktree thread with no binding keeps its old listing: the root and the worktree.
    let unbound = json!({
        "projects": [{"id": "p1", "workspaceRoot": "/srv/workspace"}],
        "threads": [{"id": "t1", "projectId": "p1",
            "worktreePath": "/srv/workspace/.worktrees/foo"}],
    });
    assert_eq!(
        listed(&unbound),
        [
            ("/srv/workspace".into(), json!("p1"), vec![]),
            (
                "/srv/workspace/.worktrees/foo".into(),
                json!("p1"),
                ids(&["t1"])
            ),
        ]
    );
}

/// A legacy project root stored with a trailing separator and a folder bound without one are
/// one checkout, so teardown matches the task checkout by its one path. A worktree path is
/// keyed the same way; a relative stored path is kept as stored, not dropped.
#[test]
fn work_checkouts_merge_a_legacy_root_spelling_with_its_bound_folder() {
    let shell = json!({
        "projects": [
            {"id": "p1", "workspaceRoot": "/srv/workspace/"},
            {"id": "p2", "workspaceRoot": "legacy/root"},
            {"id": "p3", "workspaceRoot": ""},
        ],
        "threads": [
            {"id": "t1", "projectId": null, "worktreePath": null,
             "folderPath": "/srv/workspace"},
            {"id": "t2", "projectId": "p1", "worktreePath": "//srv/wt/./"},
            {"id": "third", "projectId": "p1", "worktreePath": "/srv/wt"},
        ],
    });
    assert_eq!(
        listed(&shell),
        [
            ("/srv/workspace".into(), json!("p1"), ids(&["t1"])),
            ("/srv/wt".into(), json!("p1"), ids(&["t2", "third"])),
            ("legacy/root".into(), json!("p2"), vec![]),
        ]
    );
}

/// A folder binding that is not a well-formed absolute path names no checkout.
#[test]
fn work_checkouts_skip_malformed_folder_bindings() {
    let bindings = [
        json!(""),
        json!("relative/path"),
        json!("/srv/workspace/"),
        json!("/srv/../workspace"),
        json!("/srv/./workspace"),
        json!("/srv//workspace"),
        json!("/srv/work\u{0}space"),
        json!(42),
        json!(true),
        json!(["/srv/workspace"]),
        json!({"path": "/srv/workspace"}),
        Value::Null,
    ];
    for binding in bindings {
        let shell = json!({
            "projects": [],
            "threads": [{"id": "t1", "projectId": null, "worktreePath": null,
                "folderPath": binding.clone()}],
        });
        assert_eq!(listed(&shell), [], "{binding}");
    }
}

/// A Conn Server with no project rows, as a task instance boots: each rowless thread's folder is
/// listed by `GET /api/orbit/work` with its threads and no project, archived threads still
/// count, and a deleted thread no longer does.
#[tokio::test(flavor = "current_thread")]
async fn work_lists_rowless_bound_folders_on_a_conn_server_with_no_projects() {
    let dir = TempDir::new();
    clean_repo(&dir.0.join("workspace"));
    clean_repo(&dir.0.join("other"));
    let workspace = dir.0.join("workspace").join("repo");
    let other = dir.0.join("other").join("repo");
    let server = serve_with(dir, workspace.clone(), vec![]).await;
    let launch = |id: &str, folder: &std::path::Path| {
        json!({
            "commandId": format!("launch-{id}"), "threadId": id, "projectId": "project:rowless",
            "title": id,
            "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "workspaceStrategy": {"type": "existing_folder", "folderPath": folder.to_string_lossy()},
        })
    };
    for (id, folder) in [("t1", &workspace), ("t2", &workspace), ("third", &other)] {
        if let Err(error) = server.engine.launch_thread(launch(id, folder)).await {
            panic!("the rowless launch of {id} was refused: {error:?}");
        }
    }
    assert_eq!(
        server.engine.projects_snapshot().await.unwrap(),
        Vec::<Value>::new(),
        "the Conn Server holds no project row"
    );
    let row = |body: &Value, path: &std::path::Path| {
        body["checkouts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["path"] == path.to_string_lossy().as_ref())
            .cloned()
    };

    let (status, body) = server.get("/api/orbit/work", Some(&server.token)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["state"], "clean", "{body}");
    assert_eq!(body["checkouts"].as_array().unwrap().len(), 2, "{body}");
    let listed = row(&body, &workspace).unwrap_or_else(|| panic!("workspace listed: {body}"));
    assert_eq!(listed["projectId"], Value::Null);
    assert_eq!(listed["threadIds"], json!(["t1", "t2"]));
    assert_eq!(listed["work"]["state"], "clean");
    let listed = row(&body, &other).unwrap_or_else(|| panic!("other listed: {body}"));
    assert_eq!(listed["threadIds"], json!(["third"]));

    // Work in an archived thread's folder still shows.
    for command in [
        json!({"type": "thread.archive", "commandId": "third:archive", "threadId": "third"}),
        json!({"type": "thread.delete", "commandId": "t2:delete", "threadId": "t2"}),
    ] {
        server
            .engine
            .dispatch(from_json(command).unwrap())
            .await
            .ok()
            .unwrap();
    }
    std::fs::write(other.join("new.txt"), "n\n").unwrap();
    let (_, body) = server.get("/api/orbit/work", Some(&server.token)).await;
    assert_eq!(body["state"], "dirty", "{body}");
    let listed = row(&body, &other).unwrap_or_else(|| panic!("archived listed: {body}"));
    assert_eq!(listed["threadIds"], json!(["third"]));
    assert_eq!(listed["work"]["uncommitted"]["paths"], json!(["new.txt"]));
    let listed = row(&body, &workspace).unwrap_or_else(|| panic!("workspace listed: {body}"));
    assert_eq!(listed["threadIds"], json!(["t1"]), "the deleted t2 is gone");

    // Once the last thread bound to a folder is deleted, the folder is not listed.
    let delete = json!({"type": "thread.delete", "commandId": "t1:delete", "threadId": "t1"});
    server
        .engine
        .dispatch(from_json(delete).unwrap())
        .await
        .ok()
        .unwrap();
    let (_, body) = server.get("/api/orbit/work", Some(&server.token)).await;
    assert!(row(&body, &workspace).is_none(), "{body}");
    assert!(row(&body, &other).is_some(), "{body}");
}

/// A bound folder replaced by a link to a clean repository is not read through: its row has no
/// work and says why, and the answer is `unknown`, never `clean`. The real folder read clean.
#[tokio::test(flavor = "current_thread")]
async fn work_does_not_read_through_a_bound_folder_replaced_by_a_link() {
    let dir = TempDir::new();
    clean_repo(&dir.0.join("workspace"));
    clean_repo(&dir.0.join("decoy"));
    let workspace = dir.0.join("workspace").join("repo");
    let decoy = dir.0.join("decoy").join("repo");
    let server = serve_with(dir, workspace.clone(), vec![]).await;
    let launch = json!({
        "commandId": "launch-t1", "threadId": "t1", "projectId": "project:rowless", "title": "t1",
        "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
        "runtimeMode": "full-access", "interactionMode": "default",
        "workspaceStrategy": {"type": "existing_folder", "folderPath": workspace.to_string_lossy()},
    });
    if let Err(error) = server.engine.launch_thread(launch).await {
        panic!("the rowless launch was refused: {error:?}");
    }
    let (_, body) = server.get("/api/orbit/work", Some(&server.token)).await;
    assert_eq!(body["state"], "clean", "{body}");
    assert_eq!(body["checkouts"][0]["reason"], Value::Null, "{body}");

    // The folder holds work, and is then moved away and replaced by a link to a clean repo.
    std::fs::write(workspace.join("new.txt"), "n\n").unwrap();
    std::fs::rename(&workspace, workspace.with_file_name("moved")).unwrap();
    std::os::unix::fs::symlink(&decoy, &workspace).unwrap();
    let (status, body) = server.get("/api/orbit/work", Some(&server.token)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["state"], "unknown", "{body}");
    let row = &body["checkouts"][0];
    assert_eq!(row["path"], workspace.to_string_lossy().as_ref(), "{body}");
    assert_eq!(row["threadIds"], json!(["t1"]));
    assert_eq!(row["work"], Value::Null);
    assert_eq!(row["reason"], "folder_unavailable");
}

/// Reads server-sent events from `stream` until `done` holds for the events so far.
async fn read_events(
    stream: &mut tokio::net::TcpStream,
    seen: &mut String,
    done: impl Fn(&[Value]) -> bool,
) -> Vec<Value> {
    let mut buf = [0u8; 4096];
    loop {
        let events: Vec<Value> = seen
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|d| serde_json::from_str(d).ok())
            .collect();
        if done(&events) {
            return events;
        }
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut buf))
            .await
            .expect("an event in time")
            .unwrap();
        assert!(n > 0, "the stream ended: {seen}");
        seen.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
}

fn has(events: &[Value], kind: &str, thread: &str) -> bool {
    events
        .iter()
        .any(|e| e["type"] == kind && e["threadId"] == thread)
}

#[tokio::test(flavor = "current_thread")]
async fn events_give_the_current_state_then_live_turns() {
    let server = serve_folder().await;
    server.create("t1").await;
    server.send("t1", 1, "hello").await;
    server.wait_shell("t1", "status", "completed").await;

    let mut stream = tokio::net::TcpStream::connect(server.addr).await.unwrap();
    let request = format!(
        "GET /api/orbit/events HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {}\r\n\r\n",
        server.token
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut seen = String::new();
    let events = read_events(&mut stream, &mut seen, |e| {
        e.iter().any(|e| e["type"] == "synchronized")
    })
    .await;
    assert!(seen.starts_with("HTTP/1.1 200"), "{seen}");
    assert!(
        seen.to_ascii_lowercase()
            .contains("content-type: text/event-stream")
    );
    let finished = events
        .iter()
        .find(|e| e["type"] == "turn_finished")
        .expect("the finished turn is the initial state");
    assert_eq!(finished["threadId"], "t1");
    assert_eq!(finished["initial"], true);
    assert_eq!(finished["projectId"], server.project_id());

    server.create("t2").await;
    server.send("t2", 1, "question").await;
    let events = read_events(&mut stream, &mut seen, |e| {
        has(e, "waiting_for_input", "t2")
    })
    .await;
    assert!(has(&events, "turn_started", "t2"), "{seen}");
    let asking = events
        .iter()
        .find(|e| e["type"] == "waiting_for_input")
        .unwrap();
    assert_eq!(asking["kind"], "input");
    assert_eq!(asking["initial"], false);
    assert!(asking["requestId"].is_string());
    assert!(!seen.contains("Secret title"), "no titles on the wire");
}

/// `turn_failure_roundtrip`: the failure event and the state of that exact run carry the same typed reason, also
/// once a later run is the thread's latest, and neither carries the provider's message.
#[tokio::test(flavor = "current_thread")]
async fn turn_failure_roundtrip_covers_the_event_and_the_exact_run() {
    let server = serve_folder().await;
    server.create("t1").await;
    server.send("t1", 1, "fail-overloaded").await;
    server.wait_shell("t1", "status", "failed").await;

    let mut stream = tokio::net::TcpStream::connect(server.addr).await.unwrap();
    let request = format!(
        "GET /api/orbit/events HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {}\r\n\r\n",
        server.token
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut seen = String::new();
    let events = read_events(&mut stream, &mut seen, |e| has(e, "turn_failed", "t1")).await;
    let failed = events.iter().find(|e| e["type"] == "turn_failed").unwrap();
    assert_eq!(failed["errorReason"], "server_error");
    assert_eq!(failed["errorCode"], "api_error_529");
    let run = failed["runId"].as_str().unwrap().to_owned();

    let path = format!("/api/orbit/threads/t1/runs/{run}");
    let (status, state) = server.get(&path, Some(&server.token)).await;
    assert_eq!(status, 200);
    assert_eq!(state["runId"], run.as_str());
    assert_eq!(state["status"], "failed");
    assert_eq!(state["errorClass"], failed["errorClass"]);
    assert_eq!(state["errorCode"], failed["errorCode"]);
    assert_eq!(state["errorReason"], failed["errorReason"]);
    assert!(!seen.contains("synthetic-secret") && !state.to_string().contains("synthetic-secret"));

    // The next run says nothing about the failed one, and the failed one keeps its own state.
    server.send("t1", 2, "hello").await;
    server.wait_shell("t1", "status", "completed").await;
    assert_eq!(server.get(&path, Some(&server.token)).await.1, state);
    let shell = server.engine.shell_snapshot().await.unwrap();
    let latest = shell["threads"][0]["latestRunId"].as_str().unwrap();
    assert_ne!(latest, run);
    let next = format!("/api/orbit/threads/t1/runs/{latest}");
    let (_, next) = server.get(&next, Some(&server.token)).await;
    assert_eq!(next["status"], "completed");
    assert!(next.get("errorReason").is_none());

    let missing = "/api/orbit/threads/t1/runs/run:none";
    let (status, body) = server.get(missing, Some(&server.token)).await;
    assert_eq!(
        (status, body["reason"].as_str()),
        (404, Some("run_not_found"))
    );
    assert_eq!(server.get(&path, Some(&server.narrow)).await.0, 403);
}

#[path = "open_requests.rs"]
mod open_requests;

/// Every page of `/export` for `thread`, following cursors with `limit`.
async fn export_pages(server: &Server, thread: &str, limit: usize) -> (Vec<Value>, Vec<String>) {
    let (mut items, mut bodies) = (vec![], vec![]);
    let mut cursor: Option<String> = None;
    for _ in 0..200 {
        let query = cursor
            .as_ref()
            .map_or(String::new(), |c| format!("&cursor={c}"));
        let path = format!("/api/orbit/threads/{thread}/export?limit={limit}{query}");
        let (status, page) = server.get(&path, Some(&server.observer)).await;
        assert_eq!(status, 200, "{page}");
        items.extend(page["items"].as_array().unwrap().iter().cloned());
        bodies.push(page.to_string());
        if page["hasMore"] == false {
            return (items, bodies);
        }
        cursor = Some(page["nextCursor"].as_str().unwrap().to_owned());
    }
    panic!("paging never ended");
}

/// Only the observer session reads the export and children: a session with every scope, or
/// read-scoped under another subject, is refused.
#[tokio::test(flavor = "current_thread")]
async fn orbit_task_history_needs_the_observer_session() {
    let server = serve().await;
    server.create("t1").await;
    let auth = server.auth.clone();
    let other_reader = auth
        .issue_session(auth::SessionRequest {
            scopes: vec!["orchestration:read".into()],
            label: None,
            subject: Some("orbit-agent-conn-prompt".into()),
            ttl_ms: auth::SESSION_TTL_MS,
        })
        .unwrap()
        .token;
    let observer_without_scope = auth
        .issue_session(auth::SessionRequest {
            scopes: vec!["terminal:read".into()],
            label: None,
            subject: Some("orbit-agent-conn-observe".into()),
            ttl_ms: auth::SESSION_TTL_MS,
        })
        .unwrap()
        .token;
    for path in [
        "/api/orbit/threads/t1/export",
        "/api/orbit/threads/t1/children",
    ] {
        for token in [&server.token, &other_reader] {
            let (status, body) = server.get(path, Some(token)).await;
            assert_eq!(status, 403, "{path}: {body}");
            assert_eq!(body["reason"], "observer_required");
            assert!(body.get("items").is_none() && body.get("children").is_none());
        }
        let (status, body) = server.get(path, Some(&observer_without_scope)).await;
        assert_eq!(status, 403, "{path}");
        assert_eq!(body["requiredPermission"], "orchestration:read");
        let (status, body) = server.get(path, Some(&server.observer)).await;
        assert_eq!(status, 200, "{path}: {body}");
    }
    // The observer still reads the other routes; they keep their generic read rule.
    let (status, _) = server
        .get("/api/orbit/threads/t1/usage", Some(&server.observer))
        .await;
    assert_eq!(status, 200);
    let (status, _) = server
        .get("/api/orbit/threads/t1/usage", Some(&other_reader))
        .await;
    assert_eq!(status, 200);
}

/// The export over HTTP: the thread's own messages in order, redacted, paged; errors for an
/// unknown thread, a bad limit and a bad cursor.
#[tokio::test(flavor = "current_thread")]
async fn orbit_task_history_exports_redacted_pages() {
    let server = serve_folder().await;
    server.create("t1").await;
    server.send("t1", 1, "first prompt").await;
    server.wait_shell("t1", "status", "completed").await;
    server.send("t1", 2, "second prompt").await;
    server.wait_shell("t1", "status", "completed").await;

    let (items, bodies) = export_pages(&server, "t1", 1).await;
    let (all, _) = export_pages(&server, "t1", 500).await;
    assert_eq!(items, all);
    assert!(bodies.len() >= 4, "{bodies:?}");
    let users: Vec<&str> = items
        .iter()
        .filter(|e| e["role"] == "user")
        .map(|e| e["text"].as_str().unwrap())
        .collect();
    assert_eq!(users, ["first prompt", "second prompt"]);
    assert!(items.iter().any(|e| e["type"] == "assistant_message"));
    let allowed = [
        "itemId",
        "runId",
        "type",
        "role",
        "status",
        "startedAt",
        "completedAt",
        "updatedAt",
        "text",
        "textOmitted",
        "createdBy",
        "inputIntent",
        "phase",
        "attachmentCount",
        "streaming",
    ];
    for entry in &items {
        for key in entry.as_object().unwrap().keys() {
            assert!(allowed.contains(&key.as_str()), "{key} in {entry}");
        }
    }
    for body in &bodies {
        assert!(!body.contains("Secret title"), "{body}");
    }
    let (_, page) = server
        .get("/api/orbit/threads/t1/export", Some(&server.observer))
        .await;
    assert_eq!(page["version"], 1);
    assert_eq!(page["threadId"], "t1");
    assert_eq!(page["delegatedFrom"], Value::Null);
    assert_eq!(page["hasMore"], false);

    for (path, status, reason) in [
        ("/api/orbit/threads/nope/export", 404, "thread_not_found"),
        ("/api/orbit/threads/nope/children", 404, "thread_not_found"),
        ("/api/orbit/threads/t1/export?limit=0", 400, "invalid_limit"),
        (
            "/api/orbit/threads/t1/export?limit=501",
            400,
            "invalid_limit",
        ),
        ("/api/orbit/threads/t1/export?limit=x", 400, "invalid_limit"),
        (
            "/api/orbit/threads/t1/export?cursor=",
            400,
            "invalid_cursor",
        ),
        (
            "/api/orbit/threads/t1/export?cursor=bogus",
            400,
            "invalid_cursor",
        ),
        (
            "/api/orbit/threads/t1/children?cursor=bogus",
            400,
            "invalid_cursor",
        ),
    ] {
        let (got, body) = server.get(path, Some(&server.observer)).await;
        assert_eq!(
            (got, &body["reason"]),
            (status, &json!(reason)),
            "{path}: {body}"
        );
    }
}

/// `/children` lists the threads delegated from this environment's thread, paged by id.
#[tokio::test(flavor = "current_thread")]
async fn orbit_delegated_children_are_listed_by_parent() {
    let server = serve().await;
    server.create("parent").await;
    for (id, environment) in [
        ("child-2", "env-test"),
        ("child-1", "env-test"),
        ("foreign", "env-other"),
    ] {
        let input = json!({
            "commandId": id, "threadId": id, "projectId": server.project_id(),
            "title": "Child", "runtimeMode": "full-access", "interactionMode": "default",
            "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
            "workspaceStrategy": {"type": "root"},
            "delegatedFrom": {"environmentId": environment, "threadId": "parent",
                "title": "Secret title"},
        });
        server.engine.launch_thread(input).await.unwrap();
    }
    let (status, page) = server
        .get(
            "/api/orbit/threads/parent/children?limit=1",
            Some(&server.observer),
        )
        .await;
    assert_eq!(status, 200, "{page}");
    assert!(!page.to_string().contains("Secret"), "{page}");
    assert_eq!(page["environmentId"], "env-test");
    assert_eq!(page["children"][0]["threadId"], "child-1");
    assert_eq!(
        page["children"][0]["delegatedFrom"],
        json!({"environmentId": "env-test", "threadId": "parent"})
    );
    assert_eq!(page["hasMore"], true);
    let cursor = page["nextCursor"].as_str().unwrap();
    let (_, rest) = server
        .get(
            &format!("/api/orbit/threads/parent/children?limit=1&cursor={cursor}"),
            Some(&server.observer),
        )
        .await;
    assert_eq!(rest["children"].as_array().unwrap().len(), 1, "{rest}");
    assert_eq!(rest["children"][0]["threadId"], "child-2");
    assert_eq!(rest["hasMore"], false);
    // A child's export names its parent; a child has no children.
    let (_, child) = server
        .get("/api/orbit/threads/child-1/export", Some(&server.observer))
        .await;
    assert_eq!(
        child["delegatedFrom"],
        json!({"environmentId": "env-test", "threadId": "parent"})
    );
    let (_, none) = server
        .get(
            "/api/orbit/threads/child-1/children",
            Some(&server.observer),
        )
        .await;
    assert_eq!(none["children"], json!([]));
}

#[path = "orbit_delivery_tests.rs"]
mod delivery;

/// A server over `deps` with the methods in `table`, and its auth store.
async fn serve_methods(
    table: MethodTable,
    deps: crate::methods::Deps,
) -> (std::net::SocketAddr, Arc<auth::AuthStore>) {
    let auth = auth::AuthStore::in_memory();
    let state = AppState {
        table: Arc::new(table),
        auth: auth.clone(),
        descriptor: crate::environment::fixed_descriptor(crate::environment::descriptor(
            "env-test", "Test", false, None,
        )),
        engine: None,
        deps,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, crate::http::router(state)).await });
    (addr, auth)
}

fn session(auth: &auth::AuthStore, scope: &str, subject: &str) -> String {
    auth.issue_session(auth::SessionRequest {
        scopes: vec![scope.into()],
        label: None,
        subject: Some(subject.into()),
        ttl_ms: auth::SESSION_TTL_MS,
    })
    .unwrap()
    .token
}

/// One request, with the header the orchestration routes need: the status and the body as JSON.
async fn request(
    addr: std::net::SocketAddr,
    route: &str,
    token: Option<&str>,
    body: &str,
) -> (u16, Value) {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let auth = token.map_or(String::new(), |t| format!("authorization: Bearer {t}\r\n"));
    let request = format!(
        "{route} HTTP/1.1\r\nhost: x\r\n{auth}x-conn-orchestration-protocol: 2\r\n\
         connection: close\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut text = String::new();
    stream.read_to_string(&mut text).await.unwrap();
    let body = text.split_once("\r\n\r\n").map_or("", |(_, b)| b);
    (
        text[9..12].parse().unwrap(),
        serde_json::from_str(body).unwrap_or(Value::Null),
    )
}

const CONFIG: &str = "GET /api/orbit/config";
const REFRESH: &str = "POST /api/orbit/providers/refresh";

/// Any session with `orchestration:read` gets the config and the refresh, whatever its subject:
/// the Orbit Agent calls them with held, observer and rollout sessions.
#[tokio::test(flavor = "current_thread")]
async fn config_and_provider_refresh_need_only_orchestration_read() {
    let dir = TempDir::new();
    let environment = Arc::new(
        crate::environment::Environment::load(
            &dir.0,
            Some("Sidecar".into()),
            dir.0.clone(),
            Default::default(),
        )
        .unwrap(),
    );
    let deps = crate::methods::Deps {
        environment: Some(environment.clone()),
        ..Default::default()
    };
    let (addr, auth) = serve_methods(crate::method_table(&deps), deps).await;
    for subject in ["orbit-held-7", "orbit-agent-conn-observe", "orbit-rollout"] {
        let token = session(&auth, "orchestration:read", subject);
        let (status, config) = request(addr, CONFIG, Some(&token), "").await;
        assert_eq!(status, 200, "{subject}: {config}");
        assert_eq!(
            config["environment"]["environmentId"],
            environment.environment_id()
        );
        assert!(config["settings"].is_object(), "{config}");
        let refreshed = request(addr, REFRESH, Some(&token), "").await;
        assert_eq!(refreshed, (200, json!({"providers": []})), "{subject}");
    }
    let narrow = session(&auth, "terminal:read", "orbit-held-7");
    for route in [CONFIG, REFRESH] {
        let (status, body) = request(addr, route, None, "").await;
        assert_eq!((status, &body["code"]), (401, &json!("auth_invalid")));
        let (status, body) = request(addr, route, Some("not-a-token"), "").await;
        assert_eq!(
            (status, &body["reason"]),
            (401, &json!("invalid_credential"))
        );
        let (status, body) = request(addr, route, Some(&narrow), "").await;
        assert_eq!(status, 403, "{route}");
        assert_eq!(body["requiredPermission"], "orchestration:read");
    }
}

/// The refresh body is the method's input as sent, an empty one is `{}`, and the method's typed
/// failure comes back whole.
#[tokio::test(flavor = "current_thread")]
async fn provider_refresh_passes_its_body_to_the_method() {
    let mut table = MethodTable::new();
    table.unary("server.refreshProviders", |_, input: Value| async move {
        if input["instanceId"] == "broken" {
            let error = json!({"_tag": "ProviderSetupError", "operation": "refresh-models"});
            return Err(crate::table::Failure::Fail(error));
        }
        Ok(json!({"input": input}))
    });
    let (addr, auth) = serve_methods(table, Default::default()).await;
    let token = session(&auth, "orchestration:read", "orbit-held-7");
    let refresh = async |body: &str| request(addr, REFRESH, Some(&token), body).await;

    assert_eq!(refresh("").await, (200, json!({"input": {}})));
    let input = json!({"instanceId": "codex", "refreshModels": true, "omitProviders": true});
    assert_eq!(
        refresh(&input.to_string()).await,
        (200, json!({"input": input}))
    );
    for body in ["{", "[]", "null"] {
        let (status, error) = refresh(body).await;
        assert_eq!((status, &error["reason"]), (400, &json!("invalid_body")));
    }
    let (status, error) = refresh(r#"{"instanceId":"broken"}"#).await;
    assert_eq!(
        (status, &error["_tag"]),
        (502, &json!("ProviderSetupError"))
    );
}

/// `?bounded=1` answers what a new `acceptBoundedSnapshot` stream opens with: the newest window,
/// yet every provider session and all unfinished work, however old. Without it the route still
/// answers the whole projection.
#[tokio::test(flavor = "current_thread")]
async fn a_bounded_thread_read_is_the_streams_bounded_snapshot() {
    let server = serve_folder().await;
    server.create("t1").await;
    server.send("t1", 1, "usage").await;
    server.wait_shell("t1", "status", "completed").await;
    // Old unfinished work under 600 later items, each row a copy of the real turn's.
    let subagent = |id: &str, status: &str| {
        json!({
            "id": id, "threadId": "t1", "runId": "run:done", "parentNodeId": "node:gone",
            "origin": "provider_native", "createdBy": "agent", "driver": "claudeAgent",
            "providerInstanceId": "claudeAgent", "providerThreadId": null,
            "childThreadId": null, "nativeTaskRef": null, "prompt": "Look", "title": null,
            "model": null, "status": status, "result": null, "startedAt": null,
            "completedAt": null, "updatedAt": "2026-01-01T00:00:00Z",
        })
        .to_string()
    };
    let db = rusqlite::Connection::open(server._dir.0.join("engine.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(10)).unwrap();
    for (n, id, status) in [
        (2, "run:live", "running"),
        (3, "run:done", "completed"),
        (4, "run:latest", "completed"),
    ] {
        db.execute(
            "INSERT INTO entities (thread_id,kind,id,first_seq,seq,ordinal,body)
             SELECT thread_id, kind, ?1, 1000+?2, seq, ?2,
                    json_set(body, '$.id', ?1, '$.ordinal', ?2, '$.status', ?3)
             FROM entities WHERE thread_id='t1' AND kind='runs' LIMIT 1",
            rusqlite::params![id, n, status],
        )
        .unwrap();
    }
    for (n, id, status) in [(1, "sub:live", "running"), (2, "sub:done", "completed")] {
        db.execute(
            "INSERT INTO entities (thread_id,kind,id,first_seq,seq,ordinal,body)
             VALUES ('t1','subagents',?1,1100+?2,1,NULL,?3)",
            rusqlite::params![id, n, subagent(id, status)],
        )
        .unwrap();
    }
    db.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<600),
              item AS (SELECT * FROM entities WHERE thread_id='t1' AND kind='turnItems'
                       AND body ->> '$.type'='user_message' LIMIT 1)
         INSERT INTO entities (thread_id,kind,id,first_seq,seq,ordinal,body)
         SELECT thread_id, kind, 'item:'||i, 2000+i, seq, 1000000+i,
                json_set(body, '$.id', 'item:'||i, '$.ordinal', 1000000+i, '$.runId',
                         iif(i<300, 'run:done', 'run:latest')) FROM item, n",
        [],
    )
    .unwrap();
    drop(db);
    let get = async |path: &str| {
        let route = format!("GET /api/orchestration/threads/{path}");
        request(server.addr, &route, Some(&server.observer), "").await
    };
    let ids = |rows: &Value| -> Vec<String> {
        let rows = rows.as_array().unwrap().iter();
        rows.map(|row| row["id"].as_str().unwrap().to_owned())
            .collect()
    };

    let (status, bounded) = get("t1?bounded=1").await;
    assert_eq!(status, 200, "{bounded}");
    let input = json!({"threadId": "t1", "acceptBoundedSnapshot": true});
    let mut stream = server
        .engine
        .subscribe_thread(from_json(input).unwrap())
        .await
        .unwrap();
    let first = stream.recv().await.unwrap().unwrap();
    assert_eq!(bounded, conn_contract::to_json(&first));
    assert_eq!(bounded["hasMoreHistory"], true);

    let (status, full) = get("t1").await;
    assert_eq!(status, 200);
    assert_eq!(full.get("hasMoreHistory"), None);
    assert_eq!(get("t1?bounded=0").await, (200, full.clone()));
    let (window, whole) = (&bounded["projection"], &full["projection"]);
    let items = |projection: &Value| projection["visibleTurnItems"].as_array().unwrap().len();
    assert!(items(whole) > 600 && items(window) < 600);
    assert_eq!(window["providerSessions"], whole["providerSessions"]);
    assert!(!ids(&window["providerSessions"]).is_empty());
    assert_eq!(ids(&whole["runs"]).len(), 4);
    assert_eq!(ids(&window["runs"]), ["run:live", "run:latest"]);
    assert_eq!(ids(&whole["subagents"]), ["sub:live", "sub:done"]);
    assert_eq!(ids(&window["subagents"]), ["sub:live"]);

    assert_eq!(get("nope?bounded=1").await, (404, Value::Null));
}

impl Server {
    /// Starts a turn on `thread` that runs until the test ends it, and returns its provider turn
    /// row as the provider would send it again.
    async fn running_turn(&self, thread: &str, n: u32) -> Value {
        self.send(thread, n, "hang").await;
        self.wait_shell(thread, "status", "running").await;
        for _ in 0..500 {
            let projection = self
                .engine
                .get_thread_projection(thread.into())
                .await
                .unwrap();
            let turns = projection["providerTurns"].as_array().unwrap();
            if let Some(turn) = turns.iter().find(|turn| turn["status"] == "running") {
                return turn.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("thread {thread} never had a running provider turn");
    }

    /// Sends `event` as the thread's live provider session.
    async fn provide(&self, event: Value) {
        let events = conn_support::lock(&self.fake.last_events)
            .as_ref()
            .and_then(tokio::sync::mpsc::WeakSender::upgrade)
            .expect("the thread's session");
        events.send(from_json(event).unwrap()).await.unwrap();
    }

    /// The usage answer once `done` holds for it.
    async fn usage_when(&self, thread: &str, done: impl Fn(&Value) -> bool) -> Value {
        let path = format!("/api/orbit/threads/{thread}/usage");
        let mut last = Value::Null;
        for _ in 0..500 {
            let (status, usage) = self.get(&path, Some(&self.token)).await;
            assert_eq!(status, 200, "{usage}");
            if done(&usage) {
                return usage;
            }
            last = usage;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the usage never got there: {last}");
    }
}

/// A turn counts while it runs, once however often its provider reports, and its final usage
/// replaces what it reported before. Without a report it changes no count of the turns before it.
#[tokio::test(flavor = "current_thread")]
async fn usage_follows_a_running_turn_and_ends_exact() {
    let server = serve_folder().await;
    server.create("t1").await;
    server.send("t1", 1, "usage").await;
    server.wait_shell("t1", "status", "completed").await;
    let completed = server
        .usage_when("t1", |usage| usage["totals"]["turns"] == 1)
        .await;
    assert_eq!(completed["totals"]["inputTokens"], 1200);

    let mut turn = server.running_turn("t1", 2).await;
    let waiting = server
        .usage_when("t1", |usage| usage["turnsWithoutUsage"] == 1)
        .await;
    assert_eq!(waiting["totals"], completed["totals"]);
    assert_eq!(waiting["models"], completed["models"]);

    turn["model"] = json!("fake-model");
    let report = |turn: &Value, status: &str, input: u64, output: u64| {
        let mut turn = turn.clone();
        turn["turnTokenUsage"] = json!({"usageScope": "main_agent", "hasSubagents": false,
            "usageStatus": status, "inputTokens": input, "outputTokens": output});
        json!({"type": "provider_turn.updated", "threadId": "t1", "providerTurn": turn})
    };
    for (input, output) in [(100, 10), (100, 10), (250, 40)] {
        server
            .provide(report(&turn, "partial", input, output))
            .await;
        let live = server
            .usage_when("t1", |u| u["totals"]["inputTokens"] == 1200 + input)
            .await;
        assert_eq!(live["totals"]["outputTokens"], 300 + output);
        assert_eq!(live["totals"]["turns"], 2);
        assert_eq!(live["turnsWithoutUsage"], 0);
        assert_eq!(live["models"].as_array().unwrap().len(), 1);
    }

    turn["status"] = json!("completed");
    turn["completedAt"] = turn["startedAt"].clone();
    server.provide(report(&turn, "complete", 240, 41)).await;
    let ended = server
        .usage_when("t1", |usage| usage["totals"]["inputTokens"] == 1440)
        .await;
    assert_eq!(ended["totals"]["outputTokens"], 341);
    assert_eq!(ended["totals"]["turns"], 2);
}

/// With `?base=` the line diff is the checkout as it is now, from the first turn on, and `turns`
/// stays the completed turns. Without it the answer is as before.
#[tokio::test(flavor = "current_thread")]
async fn line_diff_against_a_base_is_live_and_net() {
    let server = serve().await;
    let root = &server.root;
    let read = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let base = read(&["rev-parse", "HEAD"]).trim().to_owned();
    let plain = "/api/orbit/threads/t1/line-diff";
    let live = format!("{plain}?base={base}");
    let answer = |turns: u64, files: u64, additions: u64, deletions: u64| {
        json!({"threadId": "t1", "turns": turns, "files": files, "additions": additions,
            "deletions": deletions})
    };
    let (status, body) = server.get(&live, Some(&server.token)).await;
    assert_eq!((status, &body["reason"]), (404, &json!("thread_not_found")));

    server.create("t1").await;
    server.running_turn("t1", 1).await;
    // `a.txt` changes in a commit, in the index and on disk; `b.txt` is untracked.
    std::fs::write(root.join("a.txt"), "ONE\n").unwrap();
    std::fs::write(root.join(".gitignore"), "*.log\n").unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "work"]);
    std::fs::write(root.join("a.txt"), "ONE\ntwo\n").unwrap();
    git(root, &["add", "a.txt"]);
    std::fs::write(root.join("a.txt"), "ONE\nTWO\nthree\n").unwrap();
    std::fs::write(root.join("b.txt"), "b\n").unwrap();
    std::fs::write(root.join("c.log"), "ignored\n").unwrap();
    let before = read(&["status", "--porcelain=v2"]);
    let index = std::fs::read(root.join(".git/index")).unwrap();
    let got = server.get(&live, Some(&server.token)).await;
    assert_eq!(got, (200, answer(0, 3, 5, 1)));
    assert_eq!(std::fs::read(root.join(".git/index")).unwrap(), index);
    assert_eq!(read(&["status", "--porcelain=v2"]), before);
    let got = server.get(plain, Some(&server.token)).await;
    assert_eq!(got, (200, answer(0, 0, 0, 0)));

    // Edits that cancel out, the staged one still in the index.
    std::fs::write(root.join("a.txt"), "one\n").unwrap();
    std::fs::remove_file(root.join("b.txt")).unwrap();
    let got = server.get(&live, Some(&server.token)).await;
    assert_eq!(got, (200, answer(0, 1, 1, 0)));

    let get = async |base: &str| {
        let path = format!("{plain}?base={base}");
        let (status, body) = server.get(&path, Some(&server.token)).await;
        (status, body["reason"].clone())
    };
    for invalid in ["", "HEAD", "--output=x", "-p", "main", &base[..10]] {
        assert_eq!(
            get(invalid).await,
            (400, json!("invalid_base")),
            "{invalid}"
        );
    }
    let unknown = "1".repeat(40);
    assert_eq!(get(&unknown).await, (404, json!("base_not_found")));
    // Git that cannot read the checkout is a failure, not an empty diff.
    std::fs::rename(root.join(".git"), root.join("moved")).unwrap();
    let failed = (500, json!("orbit_line_diff_failed"));
    assert_eq!(get(&base).await, failed);
    std::fs::rename(root.join("moved"), root.join(".git")).unwrap();
}

/// After completed turns `turns` counts them with and without a base, and only the live diff
/// shows what changed since the last one.
#[tokio::test(flavor = "current_thread")]
async fn line_diff_against_a_base_keeps_the_completed_turns() {
    let server = serve().await;
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&server.root)
        .output()
        .unwrap();
    let base = String::from_utf8(head.stdout).unwrap().trim().to_owned();
    server.create("t1").await;
    server.send("t1", 1, "usage").await;
    server.wait_turns("t1", 1).await;
    std::fs::write(server.root.join("b.txt"), "b\n").unwrap();
    for (query, files) in [(String::new(), 0), (format!("?base={base}"), 1)] {
        let path = format!("/api/orbit/threads/t1/line-diff{query}");
        let (status, diff) = server.get(&path, Some(&server.token)).await;
        assert_eq!(status, 200, "{diff}");
        assert_eq!((&diff["turns"], &diff["files"]), (&json!(1), &json!(files)));
    }
}
