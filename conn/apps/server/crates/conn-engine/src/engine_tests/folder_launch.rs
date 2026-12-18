//! Launching a thread in an existing folder (Phase 2G-3): `orchestration.launchThread` with
//! `{"type": "existing_folder", "folderPath": ...}`. The thread stores the canonical folder, the
//! provider runs there on the first turn, on a retried launch, on a follow-up (warm session) and
//! after a restart (cold resume), and a shared child inherits it. A removed or retargeted folder
//! stops the turn and keeps the binding. A refusal makes no thread, run, folder or project.
//!
//! Everything goes through JSON commands and projections. The switch is on by default since
//! activation (2G-8); `Rig::open(false)` sets it off to prove the opt-out still refuses.

use std::sync::atomic::Ordering;

use super::*;

/// Two registered projects (each a git repository), a host and a fake provider, in one temp
/// folder. `open` makes an engine on the same store, so a second call is a restart.
struct Rig {
    db: TempDb,
    base: PathBuf,
    root: PathBuf,
    other: PathBuf,
    project: String,
    host: Arc<LaunchHost>,
}

impl Rig {
    fn new(name: &str) -> Self {
        let db = TempDb::new(&format!("folder-launch-{name}"));
        let base = std::fs::canonicalize(&db.0).unwrap();
        let root = git_repo(&base.join("project"));
        let other = git_repo(&base.join("other"));
        Self {
            project: SqliteEngine::project_id_for(&root.to_string_lossy()),
            db,
            base,
            root,
            other,
            host: Arc::new(LaunchHost::default()),
        }
    }

    /// An engine on this rig's store with the switch `on` or off, and its provider.
    fn open(&self, on: bool) -> (SqliteEngine, Arc<FakeProvider>) {
        self.open_with(Some(on))
    }

    /// An engine on this rig's store, and its provider. `None` leaves the switch as
    /// [`EngineConfig::new`] sets it.
    fn open_with(&self, on: Option<bool>) -> (SqliteEngine, Arc<FakeProvider>) {
        let provider = Arc::new(FakeProvider::new("claudeAgent"));
        let mut config = EngineConfig::new(self.db.path());
        config.home = Some(self.base.join("home"));
        config.projects = [("Project", &self.root), ("Other", &self.other)]
            .into_iter()
            .map(|(title, root)| ProjectConfig {
                title: title.into(),
                workspace_root: root.to_string_lossy().into_owned(),
            })
            .collect();
        config.providers = vec![provider.clone()];
        config.host = Some(self.host.clone());
        if let Some(on) = on {
            config.folder_launch = on;
        }
        (SqliteEngine::open(config).unwrap(), provider)
    }

    /// `rel` made as a directory under the rig's `folders`.
    fn dir(&self, rel: &str) -> String {
        let path = self.base.join("folders").join(rel);
        std::fs::create_dir_all(&path).unwrap();
        path.to_str().unwrap().to_owned()
    }

    /// `rel` under the rig's `folders`, not made.
    fn path(&self, rel: &str) -> String {
        self.base
            .join("folders")
            .join(rel)
            .to_str()
            .unwrap()
            .to_owned()
    }

    /// A launch of thread `id` (also its command id) into `folder`, as a client sends it.
    fn launch_with(&self, id: &str, text: &str, folder: &str) -> Value {
        let mut input = launch_input(id, id, text);
        input["projectId"] = json!(self.project);
        input["workspaceStrategy"] = json!({"type": "existing_folder", "folderPath": folder});
        input
    }

    fn launch(&self, id: &str, folder: &str) -> Value {
        self.launch_with(id, "hi", folder)
    }

    /// A launch with no strategy change: the project root, as before 2G-3.
    fn root_launch(&self, id: &str) -> Value {
        let mut input = launch_input(id, id, "hi");
        input["projectId"] = json!(self.project);
        input
    }
}

/// The folder every provider session was opened in, in order.
fn cwds(provider: &FakeProvider) -> Vec<Value> {
    crate::lock(&provider.opened_policies)
        .iter()
        .map(|p| p["cwd"].clone())
        .collect()
}

fn session_count(provider: &FakeProvider) -> usize {
    provider.sessions.load(Ordering::SeqCst)
}

/// A launch that must be accepted, with the engine's refusal in the failure text.
async fn accepted(engine: &SqliteEngine, input: Value) -> Value {
    match engine.launch_thread(input).await {
        Ok(launched) => launched,
        Err(EngineError::Rejected(e)) => panic!("the launch was refused: {}", e["message"]),
        Err(EngineError::Internal(e)) => panic!("the launch failed: {e}"),
    }
}

async fn shell_of(engine: &SqliteEngine) -> Value {
    to_json(&engine.shell_snapshot().await.unwrap())
}

async fn thread_count(engine: &SqliteEngine) -> usize {
    shell_of(engine).await["threads"].as_array().unwrap().len()
}

/// What a refusal must leave as it was: the project list and the threads.
async fn world(engine: &SqliteEngine) -> Value {
    let shell = shell_of(engine).await;
    json!({"projects": shell["projects"], "threads": shell["threads"]})
}

/// The stored thread is bound to exactly `folder`: no managed checkout, no branch.
fn assert_bound(p: &Value, folder: &str, project: &str) {
    assert_eq!(p["thread"]["folderPath"], json!(folder), "stored folder");
    assert!(p["thread"]["worktreePath"].is_null(), "no worktree path");
    assert!(p["thread"]["branch"].is_null(), "no branch");
    assert_eq!(p["thread"]["projectId"], json!(project), "launch project");
}

/// Waits until the thread's run is running and its provider session is open.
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

/// The whole life of one launch into `folder`: first turn, retry with the same command id,
/// follow-up on the warm session, and a cold resume after a restart. The provider is in
/// `folder` every time and the stored thread keeps it.
async fn lifecycle(rig: &Rig, id: &str, folder: &str) {
    let want = vec![json!(folder)];
    let (engine, provider) = rig.open(true);
    let input = rig.launch(id, folder);
    let launched = accepted(&engine, input.clone()).await;
    assert_eq!(launched["threadId"], id);
    let (run1, run2, run3) = (
        format!("run:{id}:1"),
        format!("run:{id}:2"),
        format!("run:{id}:3"),
    );
    let p = run_to_end(&engine, id, &run1).await;
    assert_eq!(run_statuses(&p), [(run1.clone(), "completed".to_owned())]);
    assert_bound(&p, folder, &rig.project);
    assert_eq!(cwds(&provider), want, "first turn runs in the folder");
    let threads = thread_count(&engine).await;
    assert!(threads >= 1);

    // The same command id again replays: no second thread, run or session.
    let again = accepted(&engine, input).await;
    assert_eq!(again["threadId"], id);
    let p = projection(&engine, id).await;
    assert_eq!(run_statuses(&p).len(), 1, "a retry makes no second run");
    assert_eq!(
        thread_count(&engine).await,
        threads,
        "a retry makes no thread"
    );
    assert_eq!(session_count(&provider), 1, "a retry opens no session");
    assert_bound(&p, folder, &rig.project);

    // A follow-up on the same thread uses the warm session, still in the folder.
    dispatch(&engine, message(id, &format!("{id}:follow"), "again")).await;
    let p = run_to_end(&engine, id, &run2).await;
    assert_eq!(
        run_statuses(&p),
        [
            (run1.clone(), "completed".to_owned()),
            (run2.clone(), "completed".to_owned())
        ]
    );
    assert_eq!(
        session_count(&provider),
        1,
        "the warm session served the turn"
    );
    assert_eq!(
        cwds(&provider),
        want,
        "the warm session stays in the folder"
    );
    engine.shutdown().await;
    drop(engine);

    // A restart on the same store resumes in the folder.
    let (engine, provider) = rig.open(true);
    dispatch(&engine, message(id, &format!("{id}:cold"), "after restart")).await;
    let p = run_to_end(&engine, id, &run3).await;
    assert_eq!(run_statuses(&p).len(), 3);
    assert_eq!(run_statuses(&p)[2], (run3, "completed".to_owned()));
    assert_eq!(session_count(&provider), 1, "the restart opens one session");
    assert_eq!(cwds(&provider), want, "a cold resume starts in the folder");
    assert_bound(&p, folder, &rig.project);
    engine.shutdown().await;
    drop(engine);
}

/// Activation (2G-8): an engine made by an untouched [`EngineConfig::new`] launches into an
/// existing folder, and a missing folder is still refused with no thread and no fallback to
/// the project root.
#[tokio::test(flavor = "current_thread")]
async fn the_default_config_launches_into_a_folder_and_refuses_a_missing_one() {
    assert!(
        EngineConfig::new("unused.sqlite").folder_launch,
        "on by default"
    );
    let rig = Rig::new("default-on");
    let folder = rig.dir("default");
    let (engine, provider) = rig.open_with(None);
    let launched = accepted(&engine, rig.launch("d-ok", &folder)).await;
    assert_eq!(launched["threadId"], "d-ok");
    let p = run_to_end(&engine, "d-ok", "run:d-ok:1").await;
    assert_bound(&p, &folder, &rig.project);
    assert_eq!(
        cwds(&provider),
        [json!(folder)],
        "the turn runs in the folder"
    );
    engine.shutdown().await;
    drop(engine);

    let (engine, provider) = rig.open_with(None);
    let missing = rig.path("never/made");
    refused_launch(
        &engine,
        &provider,
        "default-missing",
        rig.launch("d-missing", &missing),
        "does not exist",
    )
    .await;
    assert!(!Path::new(&missing).exists(), "the refusal made no folder");
}

/// Two different plain folders: each launch stays in its own folder through every phase, and
/// neither binding changes the other.
#[tokio::test(flavor = "current_thread")]
async fn two_distinct_plain_folders_each_run_in_their_own_folder() {
    let rig = Rig::new("two-plain");
    let (a, b) = (rig.dir("plain/a"), rig.dir("plain/b"));
    assert_ne!(a, b);
    lifecycle(&rig, "l-a", &a).await;
    lifecycle(&rig, "l-b", &b).await;
    let (engine, _) = rig.open(true);
    for (id, folder) in [("l-a", &a), ("l-b", &b)] {
        assert_bound(&projection(&engine, id).await, folder, &rig.project);
    }
    // The project root gained nothing from either launch.
    assert_eq!(
        git_in(&rig.root, &["status", "--porcelain", "--ignored"]),
        ""
    );
}

/// A folder with no Git repository above it runs there, not in the project root.
#[tokio::test(flavor = "current_thread")]
async fn a_non_git_folder_runs_in_that_folder() {
    let rig = Rig::new("non-git");
    let folder = rig.dir("nogit/deeper/still");
    lifecycle(&rig, "l-plain", &folder).await;
    assert!(!Path::new(&folder).join(".git").exists());
}

/// A folder nested inside a Git repository runs there, not in the repository, and the
/// repository gains no worktree.
#[tokio::test(flavor = "current_thread")]
async fn a_folder_nested_in_a_git_repository_runs_in_that_folder() {
    let rig = Rig::new("nested-git");
    let outer = git_repo(Path::new(&rig.dir("outer")));
    let nested = rig.dir("outer/sub/inner");
    let before = git_in(&outer, &["worktree", "list", "--porcelain"]);
    lifecycle(&rig, "l-nested", &nested).await;
    assert_ne!(nested, outer.to_str().unwrap());
    assert_eq!(git_in(&outer, &["worktree", "list", "--porcelain"]), before);
    assert!(!outer.join(".git/worktrees").exists());
}

/// An existing git worktree of the project binds as a folder: the thread records its
/// `folderPath` and no `worktreePath`, and the project gains nothing.
#[tokio::test(flavor = "current_thread")]
async fn an_existing_worktree_binds_as_a_folder_not_as_a_worktree() {
    let rig = Rig::new("worktree-folder");
    let linked = worktree_add(&rig.root, &rig.base.join("project-linked"));
    let before = git_in(&rig.root, &["worktree", "list", "--porcelain"]);
    lifecycle(&rig, "l-linked", linked.to_str().unwrap()).await;
    assert_eq!(
        git_in(&rig.root, &["worktree", "list", "--porcelain"]),
        before
    );
    assert_eq!(
        rig.host.branches.lock().unwrap().len(),
        0,
        "no worktree made"
    );
}

/// A trailing separator is dropped and a link resolves to its target: the thread stores and
/// runs in the canonical folder, never the spelling the caller used.
#[tokio::test(flavor = "current_thread")]
async fn a_trailing_separator_and_a_symlink_store_the_canonical_folder() {
    let rig = Rig::new("canonical");
    let real = rig.dir("real");
    let link = rig.path("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let (engine, provider) = rig.open(true);

    let slash = format!("{real}/");
    accepted(&engine, rig.launch("l-slash", &slash)).await;
    let p = run_to_end(&engine, "l-slash", "run:l-slash:1").await;
    assert_bound(&p, &real, &rig.project);

    accepted(&engine, rig.launch("l-link", &link)).await;
    let p = run_to_end(&engine, "l-link", "run:l-link:1").await;
    assert_bound(&p, &real, &rig.project);
    assert_ne!(
        p["thread"]["folderPath"],
        json!(link),
        "the link is not stored"
    );

    assert_eq!(cwds(&provider), [json!(real), json!(real)]);
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

/// A shared child of a running bound thread inherits the folder and runs in it. A child that
/// asks for its own worktree is refused and makes no thread and no checkout.
#[tokio::test(flavor = "current_thread")]
async fn a_shared_child_inherits_the_folder_and_a_worktree_child_is_refused() {
    let rig = Rig::new("child");
    let folder = rig.dir("work");
    let (engine, provider) = rig.open(true);
    accepted(&engine, rig.launch_with("t1", "hang", &folder)).await;
    until_running(&engine, &provider, "t1").await;
    assert_eq!(cwds(&provider), [json!(folder)]);

    dispatch(&engine, delegate("d1", "do it", None)).await;
    let child = "thread:delegated-task:d1";
    let c = run_to_end(&engine, child, &format!("run:{child}:1")).await;
    assert_bound(&c, &folder, &rig.project);
    assert_eq!(
        cwds(&provider),
        [json!(folder), json!(folder)],
        "the child's session starts in the folder"
    );
    let parent = projection(&engine, "t1").await;
    assert_bound(&parent, &folder, &rig.project);
    assert_eq!(parent["subagents"].as_array().unwrap().len(), 1);

    let threads = thread_count(&engine).await;
    let worktrees = git_in(&rig.root, &["worktree", "list", "--porcelain"]);
    let entries = std::fs::read_dir(&folder).unwrap().count();
    let mut isolated = delegate("d2", "do it", None);
    isolated["workspaceStrategy"] = json!({"type": "worktree", "baseRef": "main"});
    match engine.dispatch(from_json(isolated).unwrap()).await {
        Err(EngineError::Rejected(e)) => {
            let text = to_json(&e).to_string();
            assert!(
                text.contains("cannot delegate into a new worktree"),
                "{text}"
            );
        }
        Err(EngineError::Internal(e)) => panic!("expected a refusal, got {e}"),
        Ok(done) => panic!("expected a refusal, got {}", to_json(&done)),
    }
    let refused = "thread:delegated-task:d2";
    assert!(engine.get_thread_projection(refused.into()).await.is_err());
    assert_eq!(thread_count(&engine).await, threads, "no child thread");
    assert_eq!(
        rig.host.branches.lock().unwrap().len(),
        0,
        "no worktree made"
    );
    assert!(!Path::new(&format!("/tmp/worktrees/{refused}")).exists());
    assert_eq!(
        git_in(&rig.root, &["worktree", "list", "--porcelain"]),
        worktrees
    );
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), entries);
    assert_eq!(
        projection(&engine, "t1").await["subagents"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(cwds(&provider).len(), 2, "no session for the refused child");
}

/// A folder removed after a valid launch stops the next turn on the warm session and after a
/// restart. The saved binding stays, no provider session starts and the folder is not made
/// again.
#[tokio::test(flavor = "current_thread")]
async fn a_removed_folder_stops_warm_and_cold_turns_and_keeps_the_binding() {
    let rig = Rig::new("removed");
    let folder = rig.dir("work");
    let (engine, provider) = rig.open(true);
    accepted(&engine, rig.launch("l1", &folder)).await;
    let p = run_to_end(&engine, "l1", "run:l1:1").await;
    assert_eq!(
        run_statuses(&p),
        [("run:l1:1".to_owned(), "completed".to_owned())]
    );
    assert_eq!(cwds(&provider), [json!(folder)]);

    std::fs::remove_dir_all(&folder).unwrap();
    dispatch(&engine, message("l1", "l1:warm", "again")).await;
    let p = run_to_end(&engine, "l1", "run:l1:2").await;
    assert_eq!(
        run_statuses(&p),
        [
            ("run:l1:1".to_owned(), "completed".to_owned()),
            ("run:l1:2".to_owned(), "failed".to_owned())
        ]
    );
    assert_bound(&p, &folder, &rig.project);
    assert_eq!(
        session_count(&provider),
        1,
        "no new session in a removed folder"
    );
    assert!(
        !Path::new(&folder).exists(),
        "the warm turn did not recreate the folder"
    );
    assert_eq!(
        shell_of(&engine).await["threads"][0]["folderPath"],
        json!(folder)
    );
    engine.shutdown().await;
    drop(engine);

    let (engine, provider) = rig.open(true);
    dispatch(&engine, message("l1", "l1:cold", "after restart")).await;
    let p = run_to_end(&engine, "l1", "run:l1:3").await;
    assert_eq!(
        run_statuses(&p)[2],
        ("run:l1:3".to_owned(), "failed".to_owned())
    );
    assert_bound(&p, &folder, &rig.project);
    assert_eq!(
        session_count(&provider),
        0,
        "a cold resume opens no session"
    );
    assert!(cwds(&provider).is_empty());
    assert!(
        !Path::new(&folder).exists(),
        "the cold turn did not recreate the folder"
    );
    assert_eq!(
        shell_of(&engine).await["threads"][0]["folderPath"],
        json!(folder)
    );
}

/// Restores a folder's mode when the test ends, so the temp folder can be removed.
struct Unlock(String);

impl Drop for Unlock {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

/// Checks one refusal: the text names the reason, and no thread, run, session or project
/// change is left.
async fn refused_launch(
    engine: &SqliteEngine,
    provider: &FakeProvider,
    name: &str,
    input: Value,
    needle: &str,
) {
    let id = input["threadId"].as_str().unwrap().to_owned();
    let before = world(engine).await;
    assert!(!before["projects"].as_array().unwrap().is_empty(), "{name}");
    let text = refusal(engine, input).await;
    assert!(text.contains(needle), "{name}: {text}");
    assert!(
        engine
            .get_thread_projection(id.clone().into())
            .await
            .is_err(),
        "{name}: a refused launch made thread {id}"
    );
    assert_eq!(
        world(engine).await,
        before,
        "{name}: threads or projects changed"
    );
    assert_eq!(
        engine.working_threads().await.unwrap(),
        [],
        "{name}: a run started"
    );
    assert_eq!(
        session_count(provider),
        0,
        "{name}: a provider session started"
    );
    assert!(cwds(provider).is_empty(), "{name}");
}

/// Every refusal makes no thread, run, folder or project, and says why.
#[tokio::test(flavor = "current_thread")]
async fn refusals_create_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let rig = Rig::new("refusals");
    let ok = rig.dir("ok");
    let file = rig.path("a-file");
    std::fs::write(&file, "x").unwrap();
    let missing = rig.path("not/there/yet");
    let locked = rig.dir("locked");
    let _unlock = Unlock(locked.clone());
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let can_lock = std::fs::read_dir(&locked).is_err();
    let other_root = rig.other.to_str().unwrap().to_owned();

    let strategy = |folder: &str, extra: Value| {
        let mut s = json!({"type": "existing_folder", "folderPath": folder});
        for (key, value) in extra.as_object().unwrap() {
            s[key.as_str()] = value.clone();
        }
        s
    };
    let mut cases = vec![
        (
            "missing",
            strategy(&missing, json!({})),
            false,
            "does not exist",
        ),
        (
            "file",
            strategy(&file, json!({})),
            false,
            "is not a directory",
        ),
        (
            "relative",
            strategy("relative/folder", json!({})),
            false,
            "must be an absolute path",
        ),
        (
            "empty",
            strategy("", json!({})),
            false,
            "must be an absolute path",
        ),
        (
            "worktree-path",
            strategy(&ok, json!({"worktreePath": ok})),
            false,
            "cannot also name",
        ),
        (
            "branch",
            strategy(&ok, json!({"branch": "main"})),
            false,
            "cannot also name",
        ),
        (
            "base-ref",
            strategy(&ok, json!({"baseRef": "main"})),
            false,
            "cannot also name",
        ),
        ("reuse", strategy(&ok, json!({})), true, "cannot reuse"),
        (
            "other-project",
            strategy(&other_root, json!({})),
            false,
            "is the folder of project",
        ),
    ];
    if can_lock {
        cases.push((
            "locked",
            strategy(&locked, json!({})),
            false,
            "is not accessible",
        ));
    }

    let (engine, provider) = rig.open(true);
    for (name, workspace, reuse, needle) in cases {
        let mut input = rig.launch(&format!("r-{name}"), &ok);
        input["workspaceStrategy"] = workspace;
        let input = if reuse { reused(input) } else { input };
        refused_launch(&engine, &provider, name, input, needle).await;
    }
    assert!(
        !Path::new(&missing).exists(),
        "the missing target stays missing"
    );
    assert!(
        !Path::new(&rig.path("not")).exists(),
        "no parent of it was made"
    );
    assert_eq!(std::fs::read_dir(&ok).unwrap().count(), 0);
    engine.shutdown().await;
    drop(engine);

    // With the switch off, even a valid folder is refused.
    let (engine, provider) = rig.open(false);
    let input = rig.launch("r-off", &ok);
    let off = "Launching a thread in an existing folder is turned off on this server.";
    refused_launch(&engine, &provider, "off", input, off).await;
}

/// With the switch on, the older launches are unchanged: a root launch runs in the project
/// root, an `existing_worktree` launch binds its worktree path, and a thread made before
/// 2G-3 carries no folder.
#[tokio::test(flavor = "current_thread")]
async fn root_worktree_and_legacy_threads_are_unchanged_with_the_switch_on() {
    let rig = Rig::new("controls");
    let linked = worktree_add(&rig.root, &rig.base.join("project-linked"));
    let root = rig.root.to_str().unwrap().to_owned();
    let (engine, provider) = rig.open(true);

    accepted(&engine, rig.root_launch("c-root")).await;
    let p = run_to_end(&engine, "c-root", "run:c-root:1").await;
    assert!(
        p["thread"]["folderPath"].is_null(),
        "a root launch has no folder"
    );
    assert!(p["thread"]["worktreePath"].is_null());
    assert_eq!(p["thread"]["projectId"], json!(rig.project));

    let mut input = launch_input("c-tree", "c-tree", "hi");
    input["projectId"] = json!(rig.project);
    input["workspaceStrategy"] = json!({"type": "existing_worktree",
        "worktreePath": linked.to_string_lossy(), "branch": "main"});
    accepted(&engine, input).await;
    let p = run_to_end(&engine, "c-tree", "run:c-tree:1").await;
    assert_eq!(p["thread"]["worktreePath"], json!(linked.to_string_lossy()));
    assert_eq!(p["thread"]["branch"], "main");
    assert!(
        p["thread"]["folderPath"].is_null(),
        "a worktree launch has no folder"
    );

    let mut legacy = create("c-legacy", "c-legacy:create");
    legacy["projectId"] = json!(rig.project);
    dispatch(&engine, legacy).await;
    dispatch(&engine, message("c-legacy", "c-legacy:m", "hi")).await;
    let p = run_to_end(&engine, "c-legacy", "run:c-legacy:1").await;
    assert!(p["thread"]["folderPath"].is_null());
    assert!(p["thread"]["worktreePath"].is_null());

    assert_eq!(
        cwds(&provider),
        [json!(root), json!(linked.to_string_lossy()), json!(root)]
    );
    engine.shutdown().await;
    drop(engine);

    // The same records read unchanged after a restart.
    let (engine, _) = rig.open(true);
    let shell = shell_of(&engine).await;
    let threads = shell["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 3);
    for t in threads {
        assert!(t["folderPath"].is_null(), "{t}");
    }
}

/// A delegated request the engine must refuse, with the refusal text.
async fn refused_dispatch(engine: &SqliteEngine, command: Value) -> String {
    match engine.dispatch(from_json(command).unwrap()).await {
        Err(EngineError::Rejected(e)) => to_json(&e).to_string(),
        Err(EngineError::Internal(e)) => panic!("expected a refusal, got {e}"),
        Ok(done) => panic!("expected a refusal, got {}", to_json(&done)),
    }
}

/// A shared child is a new directory-bound thread: with the switch off, or with the parent's
/// folder gone during its turn, the request is refused and leaves no child thread or run.
#[tokio::test(flavor = "current_thread")]
async fn a_shared_child_needs_the_switch_and_the_parents_folder() {
    let rig = Rig::new("child-admission");
    let folder = rig.dir("work");

    // Switch off: a parent bound by a saved record (2G-2) makes no child.
    let (engine, _provider) = rig.open(false);
    accepted(&engine, {
        let mut input = rig.root_launch("t1");
        input["initialMessage"]["text"] = json!("hang");
        input
    })
    .await;
    engine
        .seed_thread_fields("t1", json!({"folderPath": folder}))
        .await
        .unwrap();
    let threads = thread_count(&engine).await;
    let text = refused_dispatch(&engine, delegate("d-off", "do it", None)).await;
    assert!(
        text.contains("Launching a thread in an existing folder is turned off on this server."),
        "{text}"
    );
    assert!(
        engine
            .get_thread_projection("thread:delegated-task:d-off".into())
            .await
            .is_err()
    );
    assert_eq!(thread_count(&engine).await, threads, "no child thread");
    engine.shutdown().await;
    drop(engine);

    // Switch on, folder removed during the parent's turn: no child either.
    let rig = Rig::new("child-admission-gone");
    let folder = rig.dir("work");
    let (engine, provider) = rig.open(true);
    accepted(&engine, rig.launch_with("t1", "hang", &folder)).await;
    until_running(&engine, &provider, "t1").await;
    std::fs::remove_dir_all(&folder).unwrap();
    let threads = thread_count(&engine).await;
    let text = refused_dispatch(&engine, delegate("d-gone", "do it", None)).await;
    assert!(text.contains("no longer exists"), "{text}");
    assert!(
        engine
            .get_thread_projection("thread:delegated-task:d-gone".into())
            .await
            .is_err()
    );
    assert_eq!(thread_count(&engine).await, threads, "no child thread");
    assert_eq!(cwds(&provider).len(), 1, "no session for the refused child");
    assert!(
        !Path::new(&folder).exists(),
        "the folder was not made again"
    );
    engine.shutdown().await;
}

/// A folder beside any other strategy is refused, never ignored.
#[tokio::test(flavor = "current_thread")]
async fn a_folder_beside_another_strategy_is_refused() {
    let rig = Rig::new("folder-elsewhere");
    let folder = rig.dir("work");
    let (engine, provider) = rig.open(true);
    for (name, strategy) in [
        ("root", json!({"type": "root", "folderPath": folder})),
        (
            "worktree",
            json!({"type": "worktree", "baseRef": "main", "folderPath": folder}),
        ),
        (
            "existing-worktree",
            json!({"type": "existing_worktree", "worktreePath": rig.root, "folderPath": folder}),
        ),
    ] {
        let mut input = rig.root_launch(&format!("e-{name}"));
        input["workspaceStrategy"] = strategy;
        refused_launch(&engine, &provider, name, input, "folderPath belongs to").await;
    }
    assert_eq!(
        rig.host.branches.lock().unwrap().len(),
        0,
        "no worktree made"
    );
}

/// A retry replays the thread it made: once its link points elsewhere, the retry is refused
/// and its first message runs nowhere.
#[tokio::test(flavor = "current_thread")]
async fn a_retry_through_a_retargeted_link_is_refused() {
    let rig = Rig::new("retry-retarget");
    let (a, b) = (rig.dir("a"), rig.dir("b"));
    let link = rig.path("link");
    std::os::unix::fs::symlink(&a, &link).unwrap();
    let (engine, provider) = rig.open(true);
    let idle = without_message(rig.launch("l-idle", &link));
    accepted(&engine, idle).await;
    assert_bound(&projection(&engine, "l-idle").await, &a, &rig.project);

    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&b, &link).unwrap();
    let text = refusal(&engine, rig.launch("l-idle", &link)).await;
    assert!(text.contains("is not bound to the folder"), "{text}");
    let p = projection(&engine, "l-idle").await;
    assert_bound(&p, &a, &rig.project);
    assert!(run_statuses(&p).is_empty(), "the retry started no run");
    assert_eq!(session_count(&provider), 0);
    assert_eq!(std::fs::read_dir(&b).unwrap().count(), 0);
}

/// A project registered through a link still owns the folder the link resolves to.
#[tokio::test(flavor = "current_thread")]
async fn another_projects_folder_is_found_through_its_link() {
    let rig = Rig::new("linked-project");
    let real = rig.dir("real");
    let link = rig.path("project-link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let provider = Arc::new(FakeProvider::new("claudeAgent"));
    let mut config = EngineConfig::new(rig.db.path());
    config.home = Some(rig.base.join("home"));
    config.projects = vec![
        ProjectConfig {
            title: "Project".into(),
            workspace_root: rig.root.to_string_lossy().into_owned(),
        },
        ProjectConfig {
            title: "Linked".into(),
            workspace_root: link.clone(),
        },
    ];
    config.providers = vec![provider.clone()];
    config.host = Some(rig.host.clone());
    config.folder_launch = true;
    let engine = SqliteEngine::open(config).unwrap();
    let projects = world(&engine).await["projects"].as_array().unwrap().len();
    assert_eq!(projects, 2);
    refused_launch(
        &engine,
        &provider,
        "linked",
        rig.launch("l-linked", &real),
        "is the folder of project",
    )
    .await;
}

/// A retry or reuse of a bound thread with any other strategy is refused: its first message
/// never runs anywhere but the thread's folder.
#[tokio::test(flavor = "current_thread")]
async fn a_bound_thread_is_not_continued_by_another_strategy() {
    let rig = Rig::new("retry-other-strategy");
    let folder = rig.dir("work");
    let (engine, provider) = rig.open(true);
    accepted(&engine, without_message(rig.launch("l-idle", &folder))).await;
    for (name, input) in [
        ("root-retry", rig.root_launch("l-idle")),
        ("root-reuse", reused(rig.root_launch("l-idle"))),
    ] {
        let text = refusal(&engine, input).await;
        assert!(
            text.contains("is bound to its own folder"),
            "{name}: {text}"
        );
    }
    let p = projection(&engine, "l-idle").await;
    assert_bound(&p, &folder, &rig.project);
    assert!(run_statuses(&p).is_empty(), "no run started");
    assert_eq!(session_count(&provider), 0);
}

/// A bound parent delegates only into its folder: a request that names a checkout is refused
/// and makes no child.
#[tokio::test(flavor = "current_thread")]
async fn a_bound_parent_refuses_a_delegation_that_names_a_checkout() {
    let rig = Rig::new("child-checkout");
    let folder = rig.dir("work");
    let linked = worktree_add(&rig.root, &rig.base.join("project-linked"));
    let (engine, provider) = rig.open(true);
    accepted(&engine, rig.launch_with("t1", "hang", &folder)).await;
    until_running(&engine, &provider, "t1").await;
    let threads = thread_count(&engine).await;
    for (id, strategy) in [
        (
            "d-tree",
            json!({"type": "existing_worktree", "worktreePath": linked.to_string_lossy()}),
        ),
        ("d-root", json!({"type": "root"})),
    ] {
        let mut request = delegate(id, "do it", None);
        request["workspaceStrategy"] = strategy;
        let text = refused_dispatch(&engine, request).await;
        assert!(
            text.contains("delegates only into that folder"),
            "{id}: {text}"
        );
        assert!(
            engine
                .get_thread_projection(format!("thread:delegated-task:{id}").into())
                .await
                .is_err()
        );
    }
    assert_eq!(thread_count(&engine).await, threads, "no child thread");
    assert_eq!(cwds(&provider).len(), 1);
}

/// A fork of a bound thread is a new directory-bound thread: it keeps the folder with the
/// switch on, and is refused with the switch off or with the folder gone.
#[tokio::test(flavor = "current_thread")]
async fn a_fork_of_a_bound_thread_needs_the_switch_and_its_folder() {
    let rig = Rig::new("fork");
    let folder = rig.dir("work");
    let fork = |id: &str, target: &str| {
        json!({"type": "thread.fork", "commandId": id, "sourceThreadId": "l1",
            "targetThreadId": target, "sourcePoint": {"type": "run", "runId": "run:l1:1"},
            "createdBy": "user", "creationSource": "web"})
    };
    let (engine, _provider) = rig.open(true);
    accepted(&engine, rig.launch("l1", &folder)).await;
    run_to_end(&engine, "l1", "run:l1:1").await;
    dispatch(&engine, fork("f-on", "t-on")).await;
    assert_bound(&projection(&engine, "t-on").await, &folder, &rig.project);
    engine.shutdown().await;
    drop(engine);

    let (engine, _provider) = rig.open(false);
    let threads = thread_count(&engine).await;
    let text = refused_dispatch(&engine, fork("f-off", "t-off")).await;
    assert!(
        text.contains("Launching a thread in an existing folder is turned off on this server."),
        "{text}"
    );
    assert!(engine.get_thread_projection("t-off".into()).await.is_err());
    assert_eq!(thread_count(&engine).await, threads);
    engine.shutdown().await;
    drop(engine);

    let (engine, _provider) = rig.open(true);
    std::fs::remove_dir_all(&folder).unwrap();
    let text = refused_dispatch(&engine, fork("f-gone", "t-gone")).await;
    assert!(text.contains("no longer exists"), "{text}");
    assert!(engine.get_thread_projection("t-gone".into()).await.is_err());
    assert_eq!(thread_count(&engine).await, threads);
    assert!(!Path::new(&folder).exists());
}

/// A bound folder renamed away and made again at its path is another directory: the warm
/// session ends and the next turn opens a new one there.
#[tokio::test(flavor = "current_thread")]
async fn a_replaced_folder_does_not_reuse_the_warm_session() {
    let rig = Rig::new("replaced");
    let folder = rig.dir("work");
    let (engine, provider) = rig.open(true);
    accepted(&engine, rig.launch("l1", &folder)).await;
    run_to_end(&engine, "l1", "run:l1:1").await;
    assert_eq!(session_count(&provider), 1);

    // Same folder: the warm session serves the next turn.
    dispatch(&engine, message("l1", "l1:same", "again")).await;
    run_to_end(&engine, "l1", "run:l1:2").await;
    assert_eq!(
        session_count(&provider),
        1,
        "the warm session served the turn"
    );

    std::fs::rename(&folder, rig.path("moved")).unwrap();
    std::fs::create_dir(&folder).unwrap();
    dispatch(&engine, message("l1", "l1:new", "after replace")).await;
    let p = run_to_end(&engine, "l1", "run:l1:3").await;
    assert_eq!(
        run_statuses(&p)[2],
        ("run:l1:3".to_owned(), "completed".to_owned())
    );
    assert_eq!(
        session_count(&provider),
        2,
        "a new session for the new directory"
    );
    assert_eq!(cwds(&provider), [json!(folder), json!(folder)]);
    assert_bound(&p, &folder, &rig.project);
}

/// A shared child or a fork keeps the parent's exact saved path: once that path is a link to
/// another folder, or another project registers the folder, the request is refused before
/// any thread, run or session is made.
#[tokio::test(flavor = "current_thread")]
async fn children_keep_the_exact_folder_and_its_project() {
    let rig = Rig::new("child-exact");
    let folder = rig.dir("work");
    let elsewhere = rig.dir("elsewhere");
    let fork = |id: &str, target: &str| {
        json!({"type": "thread.fork", "commandId": id, "sourceThreadId": "t1",
            "targetThreadId": target, "sourcePoint": {"type": "run", "runId": "run:t1:1"},
            "createdBy": "user", "creationSource": "web"})
    };
    let (engine, provider) = rig.open(true);
    accepted(&engine, rig.launch_with("t1", "hang", &folder)).await;
    until_running(&engine, &provider, "t1").await;
    let threads = thread_count(&engine).await;

    // Another project registers the folder: neither a shared child nor a fork starts there.
    engine
        .call(
            "projects.mutate",
            json!({"type": "project.create", "commandId": "p-new", "projectId": "project:new",
                "title": "New", "workspaceRoot": folder}),
        )
        .await
        .unwrap();
    let text = refused_dispatch(&engine, delegate("d-owned", "do it", None)).await;
    assert!(text.contains("is the folder of project"), "{text}");
    let text = refused_dispatch(&engine, fork("f-owned", "t-owned")).await;
    assert!(text.contains("is the folder of project"), "{text}");
    engine
        .call(
            "projects.mutate",
            json!({"type": "project.delete", "commandId": "p-del", "projectId": "project:new"}),
        )
        .await
        .unwrap();

    // The saved path becomes a link to another folder: refused, never followed.
    std::fs::rename(&folder, rig.path("moved")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &folder).unwrap();
    let text = refused_dispatch(&engine, delegate("d-link", "do it", None)).await;
    assert!(text.contains("another path"), "{text}");
    let text = refused_dispatch(&engine, fork("f-link", "t-link")).await;
    assert!(text.contains("another path"), "{text}");

    for id in [
        "thread:delegated-task:d-owned",
        "t-owned",
        "thread:delegated-task:d-link",
        "t-link",
    ] {
        assert!(
            engine.get_thread_projection(id.into()).await.is_err(),
            "{id}"
        );
    }
    assert_eq!(
        thread_count(&engine).await,
        threads,
        "no child or fork thread"
    );
    assert_eq!(cwds(&provider).len(), 1, "no session for a refused child");
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    assert_bound(&projection(&engine, "t1").await, &folder, &rig.project);
}

/// Two launches with the same ids overlap: a root launch prepares, a folder launch commits the
/// idle bound thread meanwhile, then the root launch replays that thread's receipt. Its first
/// message is not sent into the folder.
#[tokio::test(flavor = "current_thread")]
async fn an_overlapping_root_launch_does_not_run_in_a_folder() {
    let rig = Rig::new("overlap");
    let folder = rig.dir("work");
    let (engine, provider) = rig.open(true);
    let pause = engine.test_pause_at("launch.prepared");
    let root = engine.launch_thread(rig.root_launch("x"));
    tokio::pin!(root);
    tokio::select! {
        _ = &mut root => panic!("the root launch is held"),
        () = pause.reached.notified() => {}
    }
    accepted(&engine, without_message(rig.launch("x", &folder))).await;
    pause.resume.notify_one();
    let text = match root.await {
        Err(EngineError::Rejected(e)) => e["message"].as_str().unwrap().to_owned(),
        Ok(done) => panic!("expected a refusal, got {done}"),
        Err(EngineError::Internal(e)) => panic!("expected a refusal, got {e}"),
    };
    assert!(text.contains("bound to another folder"), "{text}");
    let p = projection(&engine, "x").await;
    assert_bound(&p, &folder, &rig.project);
    assert!(run_statuses(&p).is_empty(), "no run in the folder");
    assert_eq!(session_count(&provider), 0, "no provider session");
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
    assert_eq!(thread_count(&engine).await, 1);

    // The other order: a folder launch prepares while a root launch commits the thread.
    let pause = engine.test_pause_at("launch.prepared");
    let bound = engine.launch_thread(rig.launch("y", &folder));
    tokio::pin!(bound);
    tokio::select! {
        _ = &mut bound => panic!("the folder launch is held"),
        () = pause.reached.notified() => {}
    }
    accepted(&engine, without_message(rig.root_launch("y"))).await;
    pause.resume.notify_one();
    let text = match bound.await {
        Err(EngineError::Rejected(e)) => e["message"].as_str().unwrap().to_owned(),
        Ok(done) => panic!("expected a refusal, got {done}"),
        Err(EngineError::Internal(e)) => panic!("expected a refusal, got {e}"),
    };
    assert!(text.contains("bound to another folder"), "{text}");
    let p = projection(&engine, "y").await;
    assert!(
        p["thread"]["folderPath"].is_null(),
        "the root thread stays unbound"
    );
    assert!(run_statuses(&p).is_empty(), "no run");
    assert_eq!(session_count(&provider), 0);
}
