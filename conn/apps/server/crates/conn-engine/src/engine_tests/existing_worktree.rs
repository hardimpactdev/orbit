//! `existing_worktree` launches through the app dispatch (`orchestration.launchThread`, which
//! desktop and iPhone send and which calls `Engine::launch_thread`). Every client gets the rule
//! MCP applies (TS `assertProjectWorktree`): the thread binds the project's root or one of its
//! git worktrees, and nothing else. A refusal makes no thread, opens no provider session,
//! rebinds no thread and leaves every checkout as it was.

use std::sync::atomic::Ordering;

use super::*;

/// The refusal every client gets for a path that is not one of the project's git worktrees.
const REFUSED: &str = "worktreePath must be one of the project's git worktrees.";

/// Two projects, each a git repository with one linked worktree, an unmanaged checkout and
/// a missing folder, on an engine with a host and a fake provider.
struct Fixture {
    _db: TempDb,
    engine: SqliteEngine,
    provider: Arc<FakeProvider>,
    host: Arc<LaunchHost>,
    project: String,
    root: PathBuf,
    linked: PathBuf,
    other_root: PathBuf,
    other_linked: PathBuf,
    unmanaged: PathBuf,
    plain: PathBuf,
    missing: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let db = TempDb::new(name);
        let root = git_repo(&db.0.join("project"));
        let linked = worktree_add(&root, &db.0.join("project-linked"));
        let other_root = git_repo(&db.0.join("other"));
        let other_linked = worktree_add(&other_root, &db.0.join("other-linked"));
        let unmanaged = git_repo(&db.0.join("unmanaged"));
        let plain = db.0.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let plain = std::fs::canonicalize(plain).unwrap();
        let missing = db.0.join("missing");
        let host = Arc::new(LaunchHost::default());
        let provider = Arc::new(FakeProvider::new("claudeAgent"));
        let mut config = EngineConfig::new(db.path());
        config.home = Some(db.0.join("home"));
        config.projects = [("Project", &root), ("Other", &other_root)]
            .into_iter()
            .map(|(title, root)| ProjectConfig {
                title: title.into(),
                workspace_root: root.to_string_lossy().into_owned(),
            })
            .collect();
        config.providers = vec![provider.clone()];
        config.host = Some(host.clone());
        let engine = SqliteEngine::open(config).unwrap();
        Self {
            project: SqliteEngine::project_id_for(&root.to_string_lossy()),
            _db: db,
            engine,
            provider,
            host,
            root,
            linked,
            other_root,
            other_linked,
            unmanaged,
            plain,
            missing,
        }
    }

    /// A launch as the desktop and iPhone send it, binding `path`.
    fn launch(&self, id: &str, path: &Path) -> Value {
        let mut input = launch_input(id, id, "hi");
        input["projectId"] = json!(self.project);
        input["workspaceStrategy"] = json!({"type": "existing_worktree",
            "worktreePath": path.to_string_lossy(), "branch": "main"});
        input
    }

    /// What a refusal must not change: every checkout's worktrees, head, branch and status,
    /// the threads, the provider sessions and the worktrees the host made.
    async fn state(&self) -> Value {
        let mut checkouts = serde_json::Map::new();
        for dir in [&self.root, &self.other_root, &self.unmanaged] {
            checkouts.insert(
                dir.to_string_lossy().into_owned(),
                json!({
                    "worktrees": git_in(dir, &["worktree", "list", "--porcelain"]),
                    "head": git_in(dir, &["rev-parse", "HEAD"]),
                    "branches": git_in(dir, &["branch", "--format=%(refname:short)"]),
                    "status": git_in(dir, &["status", "--porcelain", "--ignored"]),
                }),
            );
        }
        let shell = to_json(&self.engine.shell_snapshot().await.unwrap());
        json!({
            "checkouts": checkouts,
            "plain": std::fs::read_dir(&self.plain).unwrap().count(),
            "missing": self.missing.exists(),
            "threads": shell["threads"],
            "sessions": self.provider.sessions.load(Ordering::SeqCst),
            "provisioned": self.host.branches.lock().unwrap().len(),
        })
    }

    async fn no_thread(&self, id: &str) {
        assert!(
            self.engine.get_thread_projection(id.into()).await.is_err(),
            "a refused launch made thread {id}"
        );
    }
}

/// The project's root and its registered linked worktree are accepted. Each thread binds
/// exactly that checkout and its provider runs there.
#[tokio::test(flavor = "current_thread")]
async fn the_root_and_a_registered_worktree_are_accepted() {
    let f = Fixture::new("existing-worktree-accepted");
    for (id, path) in [("l-root", &f.root), ("l-linked", &f.linked)] {
        let launched = f.engine.launch_thread(f.launch(id, path)).await.unwrap();
        assert_eq!(launched["threadId"], id);
        let mut stream = f
            .engine
            .subscribe_thread(from_json(json!({"threadId": id})).unwrap())
            .await
            .unwrap();
        next(&mut stream).await;
        let p = projection(&f.engine, id).await;
        if p["runs"][0]["status"] != "completed" {
            until_run_ends(&mut stream).await;
        }
        let p = projection(&f.engine, id).await;
        let want = json!(path.to_string_lossy());
        assert_eq!(p["thread"]["projectId"], json!(f.project), "{id}");
        assert_eq!(p["thread"]["worktreePath"], want, "{id}");
        assert_eq!(p["thread"]["branch"], "main", "{id}");
        assert_eq!(p["providerSessions"][0]["cwd"], want, "{id}");
    }
    assert_eq!(f.host.branches.lock().unwrap().len(), 0);
}

/// A missing folder, a plain folder, an unmanaged checkout and a worktree of another project
/// are refused before the thread exists: no thread, no provider, no checkout change.
#[tokio::test(flavor = "current_thread")]
async fn an_unknown_or_unmanaged_target_is_refused_without_side_effects() {
    let f = Fixture::new("existing-worktree-refused");
    let before = f.state().await;
    let targets = [
        ("l-missing", f.missing.clone()),
        ("l-plain", f.plain.clone()),
        ("l-unmanaged", f.unmanaged.clone()),
        ("l-other-root", f.other_root.clone()),
        ("l-other-linked", f.other_linked.clone()),
        ("l-escape", f.root.join("../unmanaged")),
        ("l-inside", f.root.join(".git")),
        ("l-empty", PathBuf::new()),
    ];
    for (id, path) in &targets {
        assert_eq!(
            refusal(&f.engine, f.launch(id, path)).await,
            REFUSED,
            "{path:?}"
        );
        f.no_thread(id).await;
    }
    assert_eq!(f.state().await, before);
}

/// A reused empty thread is not rebound to an unmanaged checkout: the refusal comes before
/// the claim, so the thread keeps its checkout and gets no message.
#[tokio::test(flavor = "current_thread")]
async fn a_reused_thread_is_not_rebound_to_an_unmanaged_checkout() {
    let f = Fixture::new("existing-worktree-reuse");
    let mut thread = create("t-reuse", "c-reuse");
    thread["projectId"] = json!(f.project);
    thread["worktreePath"] = json!(f.linked.to_string_lossy());
    dispatch(&f.engine, thread).await;
    let before = f.state().await;
    for (id, path) in [("l-reuse-a", &f.unmanaged), ("l-reuse-b", &f.other_linked)] {
        let mut input = reused(f.launch(id, path));
        input["threadId"] = json!("t-reuse");
        assert_eq!(refusal(&f.engine, input).await, REFUSED, "{path:?}");
    }
    let p = projection(&f.engine, "t-reuse").await;
    assert_eq!(
        p["thread"]["worktreePath"],
        json!(f.linked.to_string_lossy())
    );
    assert_eq!(user_messages(&p), 0);
    assert_eq!(f.state().await, before);
    // The project's root is one of its checkouts: the same reuse binds it.
    let mut input = reused(without_message(f.launch("l-reuse-root", &f.root)));
    input["threadId"] = json!("t-reuse");
    f.engine.launch_thread(input).await.unwrap();
    let p = projection(&f.engine, "t-reuse").await;
    assert_eq!(p["thread"]["worktreePath"], json!(f.root.to_string_lossy()));
}

/// A retry of an accepted launch is checked again: the same id with an unmanaged path is
/// refused and the accepted thread keeps its checkout.
#[tokio::test(flavor = "current_thread")]
async fn a_retry_with_an_unmanaged_path_is_refused() {
    let f = Fixture::new("existing-worktree-retry");
    f.engine
        .launch_thread(f.launch("l-retry", &f.linked))
        .await
        .unwrap();
    assert_eq!(
        refusal(&f.engine, f.launch("l-retry", &f.unmanaged)).await,
        REFUSED
    );
    let p = projection(&f.engine, "l-retry").await;
    assert_eq!(
        p["thread"]["worktreePath"],
        json!(f.linked.to_string_lossy())
    );
    // The identical retry still replays.
    let again = f
        .engine
        .launch_thread(f.launch("l-retry", &f.linked))
        .await
        .unwrap();
    assert_eq!(again["threadId"], "l-retry");
}

/// Controls: a default root launch and a new worktree launch still work after refusals.
#[tokio::test(flavor = "current_thread")]
async fn root_and_new_worktree_launches_still_work() {
    let f = Fixture::new("existing-worktree-controls");
    refusal(&f.engine, f.launch("l-bad", &f.unmanaged)).await;
    let mut root = launch_input("l-default", "l-default", "hi");
    root["projectId"] = json!(f.project);
    let launched = f.engine.launch_thread(root).await.unwrap();
    assert!(launched["projection"]["thread"]["worktreePath"].is_null());
    assert_eq!(
        launched["projection"]["thread"]["projectId"],
        json!(f.project)
    );
    let mut fresh = in_worktree(launch_input("l-fresh", "l-fresh", "hi"));
    fresh["projectId"] = json!(f.project);
    let launched = f.engine.launch_thread(fresh).await.unwrap();
    assert_eq!(
        launched["projection"]["thread"]["worktreePath"],
        "/tmp/worktrees/l-fresh"
    );
    assert_eq!(launched["projection"]["thread"]["branch"], "conn/l-fresh");
    assert_eq!(
        *f.host.branches.lock().unwrap(),
        std::collections::HashSet::from(["conn/l-fresh".to_owned()])
    );
}
