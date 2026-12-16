//! The sidecar routes over real HTTP, on an engine with the scripted fake provider and a
//! project that is a throwaway git repository.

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
    fake: Arc<conn_engine::fake::FakeProvider>,
    /// A session with every standard scope.
    token: String,
    /// A session without `orchestration:read`.
    narrow: String,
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

/// A server over `dir` whose one project is the repository at `root`.
async fn serve_in(dir: TempDir, root: PathBuf) -> Server {
    let mut config = EngineConfig::new(dir.0.join("engine.sqlite"));
    config.projects = vec![ProjectConfig {
        title: "Project".into(),
        workspace_root: root.to_string_lossy().into_owned(),
    }];
    let fake = Arc::new(conn_engine::fake::FakeProvider::new("claudeAgent"));
    config.providers = vec![fake.clone()];
    // As `serve` sets it for every server but an inert copy.
    config.checkpoints = true;
    let engine = Arc::new(SqliteEngine::open(config).unwrap());
    let auth = auth::AuthStore::in_memory();
    let issue = |scopes: Vec<String>| {
        auth.issue_session(auth::SessionRequest {
            scopes,
            label: None,
            subject: None,
            ttl_ms: auth::SESSION_TTL_MS,
        })
        .unwrap()
        .token
    };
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
    let server = serve().await;
    server.create("t1").await;
    server.send("t1", 1, "hello").await;
    server.wait_turns("t1", 1).await;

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

/// Opens `GET /api/orbit/events` and reads it to `synchronized`.
async fn open_events(server: &Server) -> (tokio::net::TcpStream, String, Vec<Value>) {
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
    (stream, seen, events)
}

/// The events of `kind` for `thread`.
fn of<'a>(events: &'a [Value], kind: &str, thread: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|e| e["type"] == kind && e["threadId"] == thread)
        .collect()
}

/// The position of the first event of `kind` for `thread` with `run`.
fn position(events: &[Value], kind: &str, thread: &str, run: &Value) -> usize {
    events
        .iter()
        .position(|e| e["type"] == kind && e["threadId"] == thread && &e["runId"] == run)
        .unwrap_or_else(|| panic!("no {kind} for {thread} run {run}"))
}

/// Runs a plain turn on a fresh `marker` thread and reads the stream to its `work_settled`:
/// every row committed before it has been through the stream.
async fn drain(
    server: &Server,
    stream: &mut tokio::net::TcpStream,
    seen: &mut String,
    marker: &str,
) -> Vec<Value> {
    server.create(marker).await;
    server.send(marker, 1, "hello").await;
    read_events(stream, seen, |e| has(e, "work_settled", marker)).await
}

/// A turn whose work is done: `turn_finished`, then one `work_settled` for the same run with
/// the same envelope. A reconnecting reader gets both again with `initial: true` and the same
/// event IDs, so it drops them as repeats.
#[tokio::test(flavor = "current_thread")]
async fn a_plain_turn_finishes_then_settles_once() {
    let server = serve().await;
    let (mut stream, mut seen, _) = open_events(&server).await;
    server.create("t1").await;
    server.send("t1", 1, "hello").await;
    read_events(&mut stream, &mut seen, |e| has(e, "work_settled", "t1")).await;
    let events = drain(&server, &mut stream, &mut seen, "marker").await;
    let finished = of(&events, "turn_finished", "t1");
    let settled = of(&events, "work_settled", "t1");
    assert_eq!((finished.len(), settled.len()), (1, 1), "{seen}");
    let run = &finished[0]["runId"];
    assert_eq!(&settled[0]["runId"], run);
    assert!(
        position(&events, "turn_finished", "t1", run)
            < position(&events, "work_settled", "t1", run)
    );
    let event = settled[0];
    assert_eq!(
        event["eventId"],
        format!("t1:work_settled:{}", run.as_str().unwrap())
    );
    assert_eq!(event["version"], 1);
    assert_eq!(event["projectId"], server.project_id());
    assert_eq!(event["delegated"], false);
    assert_eq!(event["initial"], false);

    let (_again, _, initial) = open_events(&server).await;
    let replayed = of(&initial, "work_settled", "t1");
    assert_eq!(replayed.len(), 1, "{initial:?}");
    assert_eq!(replayed[0]["eventId"], event["eventId"]);
    assert_eq!(replayed[0]["initial"], true);
    assert!(
        position(&initial, "turn_finished", "t1", run)
            < position(&initial, "work_settled", "t1", run)
    );
}

/// The checks shared by the background cases: the first run finishes while its work goes on,
/// so `turn_finished` comes and `work_settled` does not. When the work ends and its wake's run
/// finishes, exactly one `work_settled` follows, for the wake's run.
async fn settles_once_after_the_wake(script: &str) {
    let server = serve().await;
    let (mut stream, mut seen, _) = open_events(&server).await;
    server.create("t1").await;
    server.send("t1", 1, script).await;
    read_events(&mut stream, &mut seen, |e| has(e, "turn_finished", "t1")).await;
    let events = drain(&server, &mut stream, &mut seen, "marker-1").await;
    let first = of(&events, "turn_finished", "t1")[0]["runId"].clone();
    assert!(
        of(&events, "work_settled", "t1").is_empty(),
        "{script}: {seen}"
    );

    server.fake.finish_background.notify_one();
    read_events(&mut stream, &mut seen, |e| has(e, "work_settled", "t1")).await;
    let events = drain(&server, &mut stream, &mut seen, "marker-2").await;
    let finished = of(&events, "turn_finished", "t1");
    assert_eq!(
        finished.len(),
        2,
        "{script}: the wake's run finished too: {seen}"
    );
    let wake = finished[1]["runId"].clone();
    assert_ne!(wake, first);
    let settled = of(&events, "work_settled", "t1");
    assert_eq!(settled.len(), 1, "{script}: {seen}");
    assert_eq!(settled[0]["runId"], wake, "{script}");
    assert!(
        position(&events, "turn_finished", "t1", &wake)
            < position(&events, "work_settled", "t1", &wake)
    );
}

/// A run ends while a command the agent waits on still runs.
#[tokio::test(flavor = "current_thread")]
async fn an_awaited_command_holds_work_settled_until_its_wake_finishes() {
    settles_once_after_the_wake("background-awaited").await;
}

/// A run ends while its subagent still works.
#[tokio::test(flavor = "current_thread")]
async fn a_running_subagent_holds_work_settled_until_its_wake_finishes() {
    settles_once_after_the_wake("subagent-running").await;
}

/// A pending approval: the run waits, so neither `turn_finished` nor `work_settled` comes.
/// Once approved, the run finishes and the work settles once.
#[tokio::test(flavor = "current_thread")]
async fn a_pending_approval_holds_work_settled() {
    let server = serve().await;
    let (mut stream, mut seen, _) = open_events(&server).await;
    server.create("t1").await;
    server.send("t1", 1, "ask").await;
    read_events(&mut stream, &mut seen, |e| {
        has(e, "waiting_for_input", "t1")
    })
    .await;
    let events = drain(&server, &mut stream, &mut seen, "marker-1").await;
    assert!(of(&events, "turn_finished", "t1").is_empty(), "{seen}");
    assert!(of(&events, "work_settled", "t1").is_empty(), "{seen}");

    let respond = json!({"type": "runtime-request.respond", "commandId": "approve-1",
        "threadId": "t1", "requestId": "request:1", "decision": "accept"});
    server
        .engine
        .dispatch(from_json(respond).unwrap())
        .await
        .ok()
        .unwrap();
    read_events(&mut stream, &mut seen, |e| has(e, "work_settled", "t1")).await;
    let events = drain(&server, &mut stream, &mut seen, "marker-2").await;
    assert_eq!(of(&events, "turn_finished", "t1").len(), 1, "{seen}");
    assert_eq!(of(&events, "work_settled", "t1").len(), 1, "{seen}");
}
