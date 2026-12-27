//! A thread bound to its own folder with no matching Conn Server project row (7D-8a). The launch
//! names a project id this server has no row for and an `existing_folder` strategy. The thread
//! then works end to end in that folder: its launch, a retry, its first turn, its title, a
//! follow-up on the warm session, a shared child, a cold resume after a restart, and the
//! rollback isolation of another thread's managed worktree.
//!
//! Every test checks that no project row is made for the launch, and that nothing runs in a
//! fallback: a scratch folder, `$HOME`, another project's root or the process's own folder.
//! An unbound launch that names an unknown project is still refused.
//!
//! Every test name starts with `rowless_bound_folder_`, so
//! `cargo test -p conn-engine rowless_bound_folder_` runs the suite.

use std::sync::atomic::Ordering;

use super::checkpoint_tests::{Repo, create_in, git_at, open_repo, turn};
use super::*;

/// The project id every launch here names. No engine in this module registers it.
const ROWLESS: &str = "project:rowless";

/// What one title request saw.
#[derive(Clone, Debug, PartialEq)]
struct SeenTitle {
    thread_id: String,
    project_id: Option<String>,
    cwd: Option<String>,
    project_title: Option<String>,
}

/// Answers every title request and records where it would run.
#[derive(Default)]
struct RecordingTitles(Mutex<Vec<SeenTitle>>);

impl crate::TitleGenerator for RecordingTitles {
    fn generate(
        &self,
        request: crate::TitleRequest,
    ) -> crate::BoxFuture<'_, Result<String, String>> {
        crate::lock(&self.0).push(SeenTitle {
            thread_id: request.thread_id.clone(),
            project_id: request.project_id.clone(),
            cwd: request.cwd.clone(),
            project_title: request.project_title,
        });
        Box::pin(async { Ok("\"Rowless title\"".to_owned()) })
    }
}

/// One registered project (a git repository), a host, a title generator and a fake provider in
/// one temp folder. `open` makes an engine on the same store, so a second call is a restart.
struct Rig {
    db: TempDb,
    base: PathBuf,
    root: PathBuf,
    host: Arc<LaunchHost>,
    titles: Arc<RecordingTitles>,
}

impl Rig {
    fn new(name: &str) -> Self {
        let db = TempDb::new(&format!("rowless-{name}"));
        let base = std::fs::canonicalize(&db.0).unwrap();
        let root = git_repo(&base.join("project"));
        std::fs::create_dir_all(base.join("home")).unwrap();
        Self {
            db,
            base,
            root,
            host: Arc::new(LaunchHost::default()),
            titles: Arc::new(RecordingTitles::default()),
        }
    }

    fn open(&self) -> (SqliteEngine, Arc<FakeProvider>) {
        let provider = Arc::new(FakeProvider::new("claudeAgent"));
        let mut config = EngineConfig::new(self.db.path());
        config.home = Some(self.home());
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: self.root.to_string_lossy().into_owned(),
        }];
        config.providers = vec![provider.clone()];
        config.host = Some(self.host.clone());
        config.title_generator = Some(self.titles.clone());
        (SqliteEngine::open(config).unwrap(), provider)
    }

    fn home(&self) -> PathBuf {
        self.base.join("home")
    }

    /// `rel` made as a plain directory under the rig's `folders`.
    fn dir(&self, rel: &str) -> String {
        let path = self.base.join("folders").join(rel);
        std::fs::create_dir_all(&path).unwrap();
        path.to_str().unwrap().to_owned()
    }

    /// The registered project's id.
    fn project(&self) -> String {
        SqliteEngine::project_id_for(&self.root.to_string_lossy())
    }

    /// Every folder a turn must never fall back to.
    fn fallbacks(&self) -> Vec<String> {
        let mut out = vec![
            self.root.to_string_lossy().into_owned(),
            self.home().to_string_lossy().into_owned(),
            self.base.to_string_lossy().into_owned(),
            std::env::temp_dir().to_string_lossy().into_owned(),
            "/".to_owned(),
        ];
        if let Ok(cwd) = std::env::current_dir() {
            out.push(cwd.to_string_lossy().into_owned());
        }
        out
    }
}

/// A launch of thread `id` (also its command id) into `folder`, naming the rowless project.
fn rowless_launch(id: &str, text: &str, folder: &str) -> Value {
    let mut input = launch_input(id, id, text);
    input["projectId"] = json!(ROWLESS);
    input["workspaceStrategy"] = json!({"type": "existing_folder", "folderPath": folder});
    input
}

async fn accepted(engine: &SqliteEngine, input: Value) -> Value {
    match engine.launch_thread(input).await {
        Ok(launched) => launched,
        Err(EngineError::Rejected(e)) => panic!("the launch was refused: {}", e["message"]),
        Err(EngineError::Internal(e)) => panic!("the launch failed: {e}"),
    }
}

/// The folder every provider session was opened in, in order.
fn cwds(provider: &FakeProvider) -> Vec<Value> {
    crate::lock(&provider.opened_policies)
        .iter()
        .map(|p| p["cwd"].clone())
        .collect()
}

/// The project rows a client sees.
async fn projects(engine: &SqliteEngine) -> Value {
    to_json(&engine.shell_snapshot().await.unwrap())["projects"].clone()
}

/// The registered projects are exactly the rig's one, unchanged: no row for the rowless id
/// and none for the folder.
async fn assert_no_project_made(engine: &SqliteEngine, rig: &Rig, folder: &str) {
    let projects = projects(engine).await;
    let rows = projects.as_array().unwrap();
    assert_eq!(rows.len(), 1, "no project row was made: {projects}");
    assert_eq!(rows[0]["id"], json!(rig.project()), "{projects}");
    assert!(
        rows.iter()
            .all(|p| p["id"] != ROWLESS && p["workspaceRoot"] != folder),
        "{projects}"
    );
    let any = stored_row(engine).await;
    assert!(any.is_none(), "no stored row, live or deleted: {any:?}");
}

/// The stored project row of the rowless id, deleted or not.
async fn stored_row(engine: &SqliteEngine) -> Option<Value> {
    engine
        .inner()
        .db(|store| -> Result<Option<Value>, String> {
            let tx = store.tx()?;
            let row = tx.project_any(ROWLESS);
            tx.rollback();
            row
        })
        .await
        .unwrap()
}

/// The stored thread is bound to exactly `folder` under the rowless project.
fn assert_bound(p: &Value, folder: &str) {
    assert_eq!(p["thread"]["folderPath"], json!(folder), "stored folder");
    assert!(p["thread"]["worktreePath"].is_null(), "no worktree path");
    assert!(p["thread"]["branch"].is_null(), "no branch");
    assert_eq!(p["thread"]["projectId"], json!(ROWLESS), "launch project");
}

/// Every session opened in `folder` and none in a fallback.
fn assert_only_in(provider: &FakeProvider, rig: &Rig, folder: &str, sessions: usize) {
    let seen = cwds(provider);
    assert_eq!(seen, vec![json!(folder); sessions], "sessions: {seen:?}");
    for fallback in rig.fallbacks() {
        assert!(
            !seen.contains(&json!(fallback)),
            "a session fell back to {fallback}"
        );
    }
}

async fn until_running(engine: &SqliteEngine, provider: &FakeProvider, thread: &str) {
    for _ in 0..500 {
        let p = projection(engine, thread).await;
        if p["runs"][0]["status"] == "running" && !cwds(provider).is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the run of {thread} never started");
}

async fn until_titled(rig: &Rig, thread: &str) -> SeenTitle {
    for _ in 0..500 {
        if let Some(seen) = crate::lock(&rig.titles.0)
            .iter()
            .find(|t| t.thread_id == thread)
            .cloned()
        {
            return seen;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no title was asked for {thread}");
}

/// Launch, retry, first turn, title, warm follow-up and a cold resume after a restart, all in
/// the folder and with no project row.
#[tokio::test(flavor = "current_thread")]
async fn rowless_bound_folder_runs_end_to_end_in_its_folder() {
    let rig = Rig::new("lifecycle");
    let folder = rig.dir("work");
    let (engine, provider) = rig.open();
    assert_no_project_made(&engine, &rig, &folder).await;

    let mut input = rowless_launch("t1", "hi", &folder);
    input["generateTitle"] = json!(true);
    let launched = accepted(&engine, input.clone()).await;
    assert_eq!(launched["threadId"], "t1");
    let p = run_to_end(&engine, "t1", "run:t1:1").await;
    assert_eq!(run_statuses(&p), [("run:t1:1".into(), "completed".into())]);
    assert_bound(&p, &folder);
    assert_only_in(&provider, &rig, &folder, 1);

    // The title runs in the folder, under the rowless project, with no project title.
    let title = until_titled(&rig, "t1").await;
    assert_eq!(
        title,
        SeenTitle {
            thread_id: "t1".into(),
            project_id: Some(ROWLESS.into()),
            cwd: Some(folder.clone()),
            project_title: None,
        }
    );

    // A retry with the same command id replays: no second thread, run or session.
    let again = accepted(&engine, input).await;
    assert_eq!(again["threadId"], "t1");
    let p = projection(&engine, "t1").await;
    assert_eq!(run_statuses(&p).len(), 1, "a retry makes no second run");
    assert_eq!(provider.sessions.load(Ordering::SeqCst), 1);

    // A follow-up uses the warm session, still in the folder.
    dispatch(&engine, message("t1", "t1:follow", "again")).await;
    let p = run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!(run_statuses(&p)[1], ("run:t1:2".into(), "completed".into()));
    assert_eq!(provider.sessions.load(Ordering::SeqCst), 1, "warm session");
    assert_only_in(&provider, &rig, &folder, 1);
    assert_no_project_made(&engine, &rig, &folder).await;
    engine.shutdown().await;
    drop(engine);

    // After a restart the thread resumes cold in the folder.
    let (engine, provider) = rig.open();
    dispatch(&engine, message("t1", "t1:cold", "after restart")).await;
    let p = run_to_end(&engine, "t1", "run:t1:3").await;
    assert_eq!(run_statuses(&p)[2], ("run:t1:3".into(), "completed".into()));
    assert_bound(&p, &folder);
    assert_only_in(&provider, &rig, &folder, 1);
    assert_no_project_made(&engine, &rig, &folder).await;

    // The folder gained nothing, and neither did the registered project's checkout.
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
    assert_eq!(
        git_in(&rig.root, &["status", "--porcelain", "--ignored"]),
        ""
    );
    engine.shutdown().await;
}

/// Without a folder, the same unknown project is still refused, and so is a folder launch
/// whose folder fails its checks: neither makes a thread or a project row.
#[tokio::test(flavor = "current_thread")]
async fn rowless_bound_folder_needs_a_valid_folder_and_unbound_launches_stay_refused() {
    let rig = Rig::new("refusals");
    let folder = rig.dir("work");
    let (engine, provider) = rig.open();
    let not_found = format!(
        "Project {ROWLESS} was not found. conn_project_list lists this environment's projects."
    );

    let mut root = launch_input("u-root", "u-root", "hi");
    root["projectId"] = json!(ROWLESS);
    assert_eq!(refusal(&engine, root).await, not_found);
    let mut worktree = launch_input("u-wt", "u-wt", "hi");
    worktree["projectId"] = json!(ROWLESS);
    worktree["workspaceStrategy"] = json!({"type": "worktree", "baseRef": "main"});
    assert_eq!(refusal(&engine, worktree).await, not_found);
    let mut existing = launch_input("u-ex", "u-ex", "hi");
    existing["projectId"] = json!(ROWLESS);
    existing["workspaceStrategy"] =
        json!({"type": "existing_worktree", "worktreePath": rig.root, "branch": "main"});
    assert_eq!(refusal(&engine, existing).await, not_found);
    // A folder launch that also names a checkout is not an explicit folder binding.
    let mut mixed = rowless_launch("u-mixed", "hi", &folder);
    mixed["workspaceStrategy"]["baseRef"] = json!("main");
    assert_eq!(refusal(&engine, mixed).await, not_found);

    // A folder that does not exist, or that another project owns, is refused.
    let missing = rig
        .base
        .join("folders/never")
        .to_string_lossy()
        .into_owned();
    let text = refusal(&engine, rowless_launch("u-missing", "hi", &missing)).await;
    assert!(text.contains("does not exist"), "{text}");
    assert!(!Path::new(&missing).exists(), "no folder made");
    let owned = rig.root.to_string_lossy().into_owned();
    let text = refusal(&engine, rowless_launch("u-owned", "hi", &owned)).await;
    assert!(text.contains("is the folder of project"), "{text}");

    for id in ["u-root", "u-wt", "u-ex", "u-mixed", "u-missing", "u-owned"] {
        assert!(
            engine.get_thread_projection(id.into()).await.is_err(),
            "{id}"
        );
    }
    assert!(cwds(&provider).is_empty(), "no session started");
    assert_eq!(rig.host.branches.lock().unwrap().len(), 0, "no worktree");
    assert_no_project_made(&engine, &rig, &folder).await;
}

/// A shared child of a running rowless bound thread inherits its folder and project id and
/// runs there; a child that asks for a managed worktree is refused and makes nothing.
#[tokio::test(flavor = "current_thread")]
async fn rowless_bound_folder_child_inherits_the_folder() {
    let rig = Rig::new("child");
    let folder = rig.dir("work");
    let (engine, provider) = rig.open();
    accepted(&engine, rowless_launch("t1", "hang", &folder)).await;
    until_running(&engine, &provider, "t1").await;

    dispatch(&engine, delegate("d1", "do it", None)).await;
    let child = "thread:delegated-task:d1";
    let c = run_to_end(&engine, child, &format!("run:{child}:1")).await;
    assert_bound(&c, &folder);
    assert_only_in(&provider, &rig, &folder, 2);

    let mut isolated = delegate("d2", "do it", None);
    isolated["workspaceStrategy"] = json!({"type": "worktree", "baseRef": "main"});
    let refused = engine.dispatch(from_json(isolated).unwrap()).await;
    let Err(EngineError::Rejected(e)) = refused else {
        panic!("expected a refusal");
    };
    let text = to_json(&e).to_string();
    assert!(
        text.contains("cannot delegate into a new worktree"),
        "{text}"
    );
    assert!(
        engine
            .get_thread_projection("thread:delegated-task:d2".into())
            .await
            .is_err()
    );
    assert_eq!(rig.host.branches.lock().unwrap().len(), 0, "no worktree");
    assert_only_in(&provider, &rig, &folder, 2);
    assert_bound(&projection(&engine, "t1").await, &folder);
    assert_no_project_made(&engine, &rig, &folder).await;
    engine.shutdown().await;
}

fn rollback_of(thread: &str, command: &str, checkpoint: &Value) -> Value {
    json!({
        "type": "checkpoint.rollback", "commandId": command, "threadId": thread,
        "scopeId": checkpoint["scopeId"], "checkpointId": checkpoint["id"],
    })
}

fn checkpoint_at(p: &Value, ordinal: u64) -> Value {
    p["checkpoints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["ordinalWithinScope"] == ordinal)
        .cloned()
        .unwrap_or_else(|| panic!("checkpoint {ordinal}: {}", p["checkpoints"]))
}

fn refused_text<T, E: serde::Serialize>(result: Result<T, EngineError<E>>) -> String {
    let Err(EngineError::Rejected(error)) = result else {
        panic!("expected a refusal")
    };
    to_json(&error)["message"].as_str().unwrap().to_owned()
}

async fn until_rolled_back(engine: &SqliteEngine, run: usize) -> Value {
    for _ in 0..250 {
        let p = projection(engine, "t1").await;
        if p["runs"][run]["status"] == "rolled_back" {
            return p;
        }
        assert!(p["thread"]["rollbackFailure"].is_null(), "{}", p["thread"]);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "the rollback never ended: {}",
        projection(engine, "t1").await
    )
}

/// Thread t1 works in its isolated managed worktree. A rowless bound thread in an unrelated
/// folder does not block t1's file restore, before or after a restart. One bound to a folder
/// inside the worktree does, and the rowless thread never restores files into its own folder.
#[tokio::test(flavor = "current_thread")]
async fn rowless_bound_folder_does_not_block_an_unrelated_isolated_rollback() {
    let db = TempDb::new("rowless-rollback");
    let repo = Repo::new("rowless-rollback");
    let outside = Repo::plain("rowless-rollback-outside");
    let (engine, _provider) = open_repo(&db, &repo);
    let mut owner = create_in(&repo, "t1", "c1");
    owner["worktreePath"] = json!(repo.root());
    owner["branch"] = json!("main");
    dispatch(&engine, owner).await;
    let mut stream = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut stream).await;
    for (i, text) in ["write a.txt one", "write b.txt two", "write c.txt three"]
        .iter()
        .enumerate()
    {
        turn(&engine, &mut stream, &format!("turn-{i}"), text).await;
    }

    // An unrelated rowless bound thread, which has run a turn of its own.
    accepted(&engine, rowless_launch("t2", "hi", &outside.root())).await;
    let p2 = run_to_end(&engine, "t2", "run:t2:1").await;
    assert_eq!(p2["thread"]["folderPath"], json!(outside.root()));
    assert_eq!(p2["thread"]["projectId"], json!(ROWLESS));

    // Its own folder is never restored.
    if let Some(own) = p2["checkpoints"].as_array().and_then(|c| c.first()) {
        let refused = engine
            .dispatch(from_json(rollback_of("t2", "rb-own", own)).unwrap())
            .await;
        assert_eq!(
            refused_text(refused),
            crate::rollback::BOUND_FOLDER_RESTORE_MESSAGE
        );
    }

    // t1's restore goes ahead.
    let p = projection(&engine, "t1").await;
    let target = checkpoint_at(&p, 2);
    dispatch(&engine, rollback_of("t1", "rb-1", &target)).await;
    let p = until_rolled_back(&engine, 2).await;
    assert_eq!(p["thread"]["rollbackRequestId"], "rb-1");
    assert_eq!(repo.read("b.txt").as_deref(), Some("two\n"), "kept");
    assert_eq!(repo.read("c.txt"), None, "restored");
    engine.shutdown().await;
    drop(stream);
    drop(engine);

    // After a restart: still isolated with the unrelated rowless thread, refused once a
    // rowless thread is bound inside the worktree.
    let (engine, _provider) = open_repo(&db, &repo);
    let p = projection(&engine, "t1").await;
    let target = checkpoint_at(&p, 1);
    let inside = PathBuf::from(repo.root()).join("sub");
    std::fs::create_dir_all(&inside).unwrap();
    git_at(Path::new(&repo.root()), &["status", "--porcelain"]);
    accepted(
        &engine,
        rowless_launch("third", "hi", inside.to_str().unwrap()),
    )
    .await;
    run_to_end(&engine, "third", "run:third:1").await;
    let refused = engine
        .dispatch(from_json(rollback_of("t1", "rb-2", &target)).unwrap())
        .await;
    assert_eq!(
        refused_text(refused),
        crate::rollback::SHARED_WORKSPACE_RESTORE_MESSAGE
    );
    assert_eq!(repo.read("b.txt").as_deref(), Some("two\n"), "untouched");

    // With that thread deleted its binding still protects the folder; the unrelated one
    // alone never blocked anything.
    dispatch(
        &engine,
        json!({"type": "thread.delete", "commandId": "del-third", "threadId": "third"}),
    )
    .await;
    let refused = engine
        .dispatch(from_json(rollback_of("t1", "rb-3", &target)).unwrap())
        .await;
    assert_eq!(
        refused_text(refused),
        crate::rollback::SHARED_WORKSPACE_RESTORE_MESSAGE
    );
    let projects = projects(&engine).await;
    assert_eq!(projects.as_array().unwrap().len(), 1, "{projects}");
    assert!(stored_row(&engine).await.is_none());
    engine.shutdown().await;
}

/// A branch pull request sync for a rowless bound thread is refused for what it is, not as a
/// change of the thread; a sync that saw another branch still reports the change, and nothing
/// is written either way.
#[tokio::test(flavor = "current_thread")]
async fn rowless_bound_folder_pull_request_sync_is_refused_without_a_false_change() {
    let rig = Rig::new("pr-sync");
    let folder = rig.dir("work");
    let (engine, _provider) = rig.open();
    accepted(&engine, rowless_launch("t1", "hi", &folder)).await;
    run_to_end(&engine, "t1", "run:t1:1").await;
    let before = projection(&engine, "t1").await["thread"].clone();
    let sequence = to_json(&engine.shell_snapshot().await.unwrap())["snapshotSequence"].clone();
    let sync = |id: &str, branch: Value| {
        json!({"type": "thread.pull-request.sync", "commandId": id, "threadId": "t1",
            "projectId": ROWLESS, "snapshotSequence": sequence,
            // A bound thread's write names its folder (7D-8b), as the link sweep sends it.
            "expected": {"workspaceRoot": folder, "branch": branch, "worktreePath": null,
                "linkedPullRequest": null, "branchPullRequest": null, "folderPath": folder},
            "branchPullRequest": {"projectId": ROWLESS, "repository": "o/r", "number": 1,
                "url": "https://github.com/o/r/pull/1"}})
    };
    let text = refused_text(
        engine
            .dispatch(from_json(sync("s-stale", json!("other"))).unwrap())
            .await,
    );
    assert!(
        text.contains("changed before pull request discovery"),
        "{text}"
    );
    let text = refused_text(
        engine
            .dispatch(from_json(sync("s-rowless", Value::Null)).unwrap())
            .await,
    );
    assert!(
        text.contains("works in its own folder") && !text.contains("changed"),
        "{text}"
    );
    assert_eq!(projection(&engine, "t1").await["thread"], before);
    assert_no_project_made(&engine, &rig, &folder).await;
}

/// Worktree cleanup sees every thread: a rowless bound thread among the live ones, and a
/// deleted worktree thread whose project has no row, with a `null` root instead of being
/// left out.
#[tokio::test(flavor = "current_thread")]
async fn rowless_bound_folder_cleanup_sees_rowless_threads() {
    let rig = Rig::new("cleanup");
    let folder = rig.dir("work");
    let (engine, _provider) = rig.open();
    accepted(&engine, rowless_launch("t1", "hi", &folder)).await;
    run_to_end(&engine, "t1", "run:t1:1").await;
    let mut gone = create("t-gone", "c-gone");
    gone["projectId"] = json!(ROWLESS);
    gone["worktreePath"] = json!(rig.dir("wt-gone"));
    gone["branch"] = json!("gone");
    dispatch(&engine, gone).await;
    dispatch(
        &engine,
        json!({"type": "thread.delete", "commandId": "del-gone", "threadId": "t-gone"}),
    )
    .await;

    let found = engine.cleanup_threads().await.unwrap();
    let live = found
        .threads
        .iter()
        .find(|t| t["id"] == "t1")
        .expect("the rowless bound thread is weighed");
    assert_eq!(live["folderPath"], json!(folder));
    assert_eq!(live["projectId"], json!(ROWLESS));
    let deleted = found
        .deleted
        .iter()
        .find(|t| t["id"] == "t-gone")
        .expect("the rowless deleted thread is weighed");
    assert!(deleted["workspaceRoot"].is_null(), "{deleted}");
    assert_eq!(deleted["branch"], "gone");
    assert_no_project_made(&engine, &rig, &folder).await;
}
