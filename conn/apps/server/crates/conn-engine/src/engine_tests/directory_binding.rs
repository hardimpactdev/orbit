//! A thread bound to its own folder (`folderPath`, Phase 2G): saved records resume in that
//! exact folder after a restart, warm turns stay there, and a binding that no longer holds
//! stops the turn before any provider session or folder exists. Legacy project and managed
//! worktree threads keep their directories.
//!
//! The records are seeded through the store's JSON event API (`thread.metadata-updated`), as
//! a saved record from an earlier server would read, so this module needs no new Rust field.

use super::*;

/// A canonical temp folder for one test, removed at the end.
struct Dirs(PathBuf);

impl Dirs {
    fn new(name: &str) -> Self {
        let base =
            std::env::temp_dir().join(format!("conn-engine-binding-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        Self(std::fs::canonicalize(base).unwrap())
    }
    /// `rel` made as a directory under this test's folder.
    fn dir(&self, rel: &str) -> String {
        let path = self.0.join(rel);
        std::fs::create_dir_all(&path).unwrap();
        path.to_str().unwrap().to_owned()
    }
    /// `rel` under this test's folder, not made.
    fn path(&self, rel: &str) -> String {
        self.0.join(rel).to_str().unwrap().to_owned()
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = make_accessible(&self.0);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn make_accessible(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    for entry in std::fs::read_dir(path)?.flatten() {
        let p = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755));
            let _ = make_accessible(&p);
        }
    }
    Ok(())
}

/// A minimal Git repository layout at `dir` (what `git` discovers), made without running git.
fn git_init(dir: &str) {
    let git = Path::new(dir).join(".git");
    for sub in ["objects", "refs/heads"] {
        std::fs::create_dir_all(git.join(sub)).unwrap();
    }
    std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
}

/// Writes `fields` into the stored thread row, as a saved record of an earlier run would hold.
async fn seed(engine: &SqliteEngine, thread: &str, fields: Value) {
    let tid = thread.to_owned();
    engine
        .inner()
        .write(move |tx| {
            let mut row = tx.thread(&tid)?.expect("thread");
            for (key, value) in fields.as_object().unwrap() {
                row[key.as_str()] = value.clone();
            }
            tx.append(crate::store::Draft::new(
                &tid,
                "thread.metadata-updated",
                row,
            ))
        })
        .await
        .unwrap();
}

fn opened_cwds(provider: &FakeProvider) -> Vec<Value> {
    crate::lock(&provider.opened_policies)
        .iter()
        .map(|p| p["cwd"].clone())
        .collect()
}

fn sessions(provider: &FakeProvider) -> usize {
    provider.sessions.load(std::sync::atomic::Ordering::SeqCst)
}

fn run_of<'a>(p: &'a Value, run: &str) -> &'a Value {
    p["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == run)
        .unwrap_or(&Value::Null)
}

async fn shell_thread(engine: &SqliteEngine, thread: &str) -> Value {
    let shell = engine.shell_snapshot().await.unwrap();
    shell["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == thread)
        .cloned()
        .unwrap_or(Value::Null)
}

/// Creates `thread`, binds it with `fields`, restarts the engine on the same store, and runs
/// one turn. Returns the reopened engine, its provider and the turn's projection.
async fn reopen_and_run(
    db: &TempDb,
    thread: &str,
    fields: Value,
) -> (SqliteEngine, Arc<FakeProvider>, Value) {
    {
        let (engine, _) = open(db);
        dispatch(&engine, create(thread, &format!("{thread}:c1"))).await;
        seed(&engine, thread, fields).await;
        engine.shutdown().await;
    }
    let (engine, provider) = open(db);
    dispatch(&engine, message(thread, &format!("{thread}:c2"), "hello")).await;
    let p = run_to_end(&engine, thread, &format!("run:{thread}:1")).await;
    (engine, provider, p)
}

/// A saved thread in its own folder, nested inside another Git checkout (both a folder with
/// its own repository and one without), resumes after a restart in exactly that folder: the
/// provider's cwd, the stored record and the shell all name it, and the parent checkout is
/// never the cwd.
#[tokio::test(flavor = "current_thread")]
async fn a_saved_folder_resumes_in_its_exact_folder_after_restart() {
    let dirs = Dirs::new("resume");
    let outer = dirs.dir("outer");
    git_init(&outer);
    let nested_git = dirs.dir("outer/nested-git");
    git_init(&nested_git);
    let nested_plain = dirs.dir("outer/plain/inner");
    for (name, folder) in [("git", &nested_git), ("plain", &nested_plain)] {
        let db = TempDb::new(&format!("binding-resume-{name}"));
        let (engine, provider, p) = reopen_and_run(&db, "t1", json!({"folderPath": folder})).await;
        assert_eq!(
            opened_cwds(&provider),
            [json!(folder)],
            "{name}: the provider starts in the bound folder, not the project root"
        );
        assert_ne!(opened_cwds(&provider), [json!(outer)]);
        assert_eq!(run_statuses(&p), [("run:t1:1".into(), "completed".into())]);
        assert_eq!(
            p["thread"]["folderPath"],
            json!(folder),
            "{name}: stored binding"
        );
        assert!(p["thread"]["worktreePath"].is_null());
        let shell = shell_thread(&engine, "t1").await;
        assert_eq!(shell["folderPath"], json!(folder), "{name}: shell binding");
        assert!(
            shell["worktreePath"].is_null(),
            "{name}: no managed checkout"
        );
        // The parent checkout gained no worktree and no file.
        assert!(!Path::new(&outer).join(".git/worktrees").exists());
    }
}

/// A warm session keeps the folder; each turn checks it again. A folder replaced by a link to
/// another folder stops the next turn, without a new session and without touching either
/// folder.
#[tokio::test(flavor = "current_thread")]
async fn warm_turns_stay_in_the_folder_and_a_retargeted_folder_stops_the_turn() {
    let dirs = Dirs::new("warm");
    let folder = dirs.dir("work");
    let elsewhere = dirs.dir("elsewhere");
    let db = TempDb::new("binding-warm");
    let (engine, provider, _) = reopen_and_run(&db, "t1", json!({"folderPath": folder})).await;
    assert_eq!(opened_cwds(&provider), [json!(folder)]);

    dispatch(&engine, message("t1", "c3", "again")).await;
    let p = run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!(run_of(&p, "run:t1:2")["status"], "completed");
    assert_eq!(sessions(&provider), 1, "the warm session served the turn");
    assert_eq!(opened_cwds(&provider), [json!(folder)]);

    std::fs::rename(&folder, dirs.path("moved")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &folder).unwrap();
    dispatch(&engine, message("t1", "c4", "third")).await;
    let p = run_to_end(&engine, "t1", "run:t1:3").await;
    assert_eq!(
        run_of(&p, "run:t1:3")["status"],
        "failed",
        "a link in the folder's place stops the turn"
    );
    assert_eq!(sessions(&provider), 1);
    assert_eq!(opened_cwds(&provider), [json!(folder)]);
    assert!(
        std::fs::symlink_metadata(&folder)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    assert_eq!(
        p["thread"]["folderPath"],
        json!(folder),
        "the binding stays"
    );
}

/// Every binding that does not hold stops the turn before a provider session starts or a
/// folder is made, and never falls back to the project root.
#[tokio::test(flavor = "current_thread")]
async fn a_binding_that_does_not_hold_stops_the_turn_before_any_work() {
    use std::os::unix::fs::PermissionsExt;
    let dirs = Dirs::new("refuse");
    let file = dirs.path("a-file");
    std::fs::write(&file, "x").unwrap();
    let locked_parent = dirs.dir("locked");
    let locked = dirs.dir("locked/inner");
    let target = dirs.dir("target");
    let link = dirs.path("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let checkout = dirs.dir("managed-checkout");
    let missing = dirs.path("missing/deeper");
    let cases = [
        ("missing", json!({"folderPath": missing})),
        ("file", json!({"folderPath": file})),
        ("link", json!({"folderPath": link})),
        ("relative", json!({"folderPath": "relative/folder"})),
        (
            "traversal",
            json!({"folderPath": format!("{target}/../target")}),
        ),
        ("empty", json!({"folderPath": ""})),
        (
            "type",
            json!({"folderPath": {"kind": "folder", "path": target}}),
        ),
        ("number", json!({"folderPath": 7})),
        (
            "conflict",
            json!({"folderPath": target, "worktreePath": checkout, "branch": "b"}),
        ),
        ("inaccessible", json!({"folderPath": locked})),
    ];
    std::fs::set_permissions(&locked_parent, std::fs::Permissions::from_mode(0o000)).unwrap();
    for (name, fields) in cases {
        let db = TempDb::new(&format!("binding-refuse-{name}"));
        let (engine, provider, p) = reopen_and_run(&db, "t1", fields).await;
        assert_eq!(
            run_statuses(&p),
            [("run:t1:1".into(), "failed".into())],
            "{name}: the turn stops"
        );
        assert_eq!(sessions(&provider), 0, "{name}: no provider session");
        assert!(opened_cwds(&provider).is_empty(), "{name}: no cwd");
        assert!(!Path::new(&missing).exists(), "{name}: nothing made");
        assert!(!Path::new(ROOT).join(".git").exists());
        let shell = shell_thread(&engine, "t1").await;
        assert!(
            !shell["folderPath"].is_null(),
            "{name}: the shell keeps the binding visible: {shell}"
        );
    }
    std::fs::set_permissions(&locked_parent, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A runtime policy override cannot move a bound thread out of its folder; one that names
/// the folder itself is fine.
#[tokio::test(flavor = "current_thread")]
async fn a_policy_override_never_escapes_the_folder() {
    let dirs = Dirs::new("override");
    let folder = dirs.dir("work");
    let other = dirs.dir("other");
    for (name, cwd, status) in [
        ("escape", other.clone(), "failed"),
        ("same", folder.clone(), "completed"),
    ] {
        let db = TempDb::new(&format!("binding-override-{name}"));
        {
            let (engine, _) = open(&db);
            dispatch(&engine, create("t1", "c1")).await;
            seed(&engine, "t1", json!({"folderPath": folder})).await;
            engine.shutdown().await;
        }
        let provider = Arc::new(FakeProvider::new("claudeAgent"));
        let mut config = EngineConfig::new(db.path());
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: ROOT.into(),
        }];
        config.providers = vec![provider.clone()];
        config.runtime_policy_override = Some(crate::RuntimePolicyOverride {
            cwd: Some(cwd),
            approval_policy: None,
            sandbox_policy: None,
        });
        let engine = SqliteEngine::open(config).unwrap();
        dispatch(&engine, message("t1", "c2", "hello")).await;
        let p = run_to_end(&engine, "t1", "run:t1:1").await;
        assert_eq!(run_of(&p, "run:t1:1")["status"], status, "{name}");
        match status {
            "failed" => assert!(opened_cwds(&provider).is_empty(), "{name}"),
            _ => assert_eq!(opened_cwds(&provider), [json!(folder)], "{name}"),
        }
    }
}

/// Legacy records keep their directories: no binding runs in the project root, a managed
/// worktree in its checkout, and a null binding is the legacy record.
#[tokio::test(flavor = "current_thread")]
async fn legacy_project_and_worktree_records_keep_their_directories() {
    let dirs = Dirs::new("legacy");
    let checkout = dirs.dir("checkout");
    for (name, fields, cwd) in [
        ("root", json!({}), json!(ROOT)),
        ("null", json!({"folderPath": null}), json!(ROOT)),
        (
            "worktree",
            json!({"worktreePath": checkout, "branch": "feature"}),
            json!(checkout),
        ),
    ] {
        let db = TempDb::new(&format!("binding-legacy-{name}"));
        let (engine, provider, p) = reopen_and_run(&db, "t1", fields).await;
        assert_eq!(run_statuses(&p), [("run:t1:1".into(), "completed".into())]);
        assert_eq!(opened_cwds(&provider), [cwd], "{name}");
        assert!(shell_thread(&engine, "t1").await["folderPath"].is_null());
    }
}

/// The binding outlives later writes of the thread row, a managed checkout cannot join it,
/// and no client can create one yet.
#[tokio::test(flavor = "current_thread")]
async fn the_binding_survives_updates_and_cannot_be_created_or_joined() {
    let dirs = Dirs::new("updates");
    let folder = dirs.dir("work");
    let checkout = dirs.dir("checkout");
    let db = TempDb::new("binding-updates");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "c1")).await;
    seed(&engine, "t1", json!({"folderPath": folder})).await;
    dispatch(
        &engine,
        json!({"type": "thread.metadata.update", "commandId": "c2", "threadId": "t1", "title": "Renamed"}),
    )
    .await;
    assert_eq!(
        projection(&engine, "t1").await["thread"]["folderPath"],
        json!(folder)
    );
    assert_eq!(
        shell_thread(&engine, "t1").await["folderPath"],
        json!(folder)
    );

    let moved = engine
        .dispatch(
            from_json(json!({
                "type": "thread.metadata.update", "commandId": "c3", "threadId": "t1",
                "worktreePath": checkout, "branch": "feature",
            }))
            .unwrap(),
        )
        .await;
    assert!(
        matches!(moved, Err(EngineError::Rejected(_))),
        "a managed checkout cannot join a bound thread"
    );
    assert!(projection(&engine, "t1").await["thread"]["worktreePath"].is_null());

    let mut bound_create = create("t2", "c4");
    bound_create["folderPath"] = json!(folder);
    let created = engine.dispatch(from_json(bound_create).unwrap()).await;
    assert!(
        matches!(created, Err(EngineError::Rejected(_))),
        "creating a bound thread is not offered: {:?}",
        created.as_ref().map(to_json).err().map(|e| match e {
            EngineError::Rejected(e) => to_json(e),
            EngineError::Internal(e) => json!(e),
        })
    );
}

/// The project id no engine here has a row for (7D-8b).
const ROWLESS: &str = "project:rowless";

fn branch_sync(command: &str, thread: &str, folder: Option<&str>) -> Value {
    let mut expected = json!({"workspaceRoot": ROOT, "branch": null, "worktreePath": null,
        "linkedPullRequest": null, "branchPullRequest": null});
    if let Some(folder) = folder {
        expected["folderPath"] = json!(folder);
    }
    json!({"type": "thread.pull-request.sync", "commandId": command, "threadId": thread,
        "projectId": project_id(), "snapshotSequence": 0, "expected": expected,
        "branchPullRequest": {"projectId": project_id(), "repository": "a/b", "number": 7,
            "url": "https://github.com/a/b/pull/7"}})
}

/// A branch lookup's write for a bound thread names the folder it read. A write that names
/// another folder, or none (a lookup that took the thread for one in the project's checkout),
/// is refused as a change of the thread and writes nothing; the right folder is accepted.
#[tokio::test(flavor = "current_thread")]
async fn rowless_pr_links_a_branch_write_for_another_folder_is_refused() {
    let dirs = Dirs::new("pr-folder");
    let folder = dirs.dir("work");
    let other = dirs.dir("other");
    let db = TempDb::new("binding-pr-folder");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "c1")).await;
    seed(&engine, "t1", json!({"folderPath": folder})).await;
    for (command, named) in [("c2", Some(other.as_str())), ("c3", None)] {
        let refused = engine
            .dispatch(from_json(branch_sync(command, "t1", named)).unwrap())
            .await;
        let Err(EngineError::Rejected(error)) = refused else {
            panic!("{named:?} is refused: {refused:?}")
        };
        assert!(
            to_json(&error)
                .to_string()
                .contains("changed before pull request discovery"),
            "{}",
            to_json(&error)
        );
        assert!(projection(&engine, "t1").await["thread"]["branchPullRequest"].is_null());
    }
    dispatch(&engine, branch_sync("c4", "t1", Some(&folder))).await;
    assert_eq!(
        projection(&engine, "t1").await["thread"]["branchPullRequest"]["number"],
        7
    );
    // A legacy thread's write names no folder, as before.
    dispatch(&engine, create("t2", "c5")).await;
    dispatch(&engine, branch_sync("c6", "t2", None)).await;
    assert_eq!(
        projection(&engine, "t2").await["thread"]["branchPullRequest"]["number"],
        7
    );
}

fn ids(result: &Value, key: &str) -> Vec<String> {
    result[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap().to_owned())
        .collect()
}

/// Threads bound to two folders of a project with no row, with the same title and branch and
/// a linked pull request, stay readable without any project row: older settled pages, counts
/// and search keep them, an explicit `projectIds` filter keeps or drops them by their stored
/// project id, and an archived one is read from the archived shell with its folder.
#[tokio::test(flavor = "current_thread")]
async fn rowless_pr_links_page_and_search_without_a_project_row() {
    let dirs = Dirs::new("pr-reads");
    let one = dirs.dir("one");
    let two = dirs.dir("two");
    let db = TempDb::new("binding-pr-reads");
    let (engine, _) = open(&db);
    let link = json!([{"host": "github.com", "repository": "a/b", "number": 7,
        "url": "https://github.com/a/b/pull/7", "source": "manual",
        "linkedAt": "2026-01-01T00:00:00.000Z", "snapshot": null, "stack": null}]);
    for (n, (thread, folder)) in [("r1", Some(&one)), ("r2", Some(&two)), ("p1", None)]
        .into_iter()
        .enumerate()
    {
        dispatch(&engine, create(thread, &format!("{thread}:c"))).await;
        let mut fields = json!({"title": "Osprey branch", "branch": "feature",
            "pullRequests": link});
        if let Some(folder) = folder {
            fields["projectId"] = json!(ROWLESS);
            fields["folderPath"] = json!(folder);
        }
        seed(&engine, thread, fields).await;
        dispatch(
            &engine,
            json!({"type": "thread.settle", "commandId": format!("{thread}:s"), "threadId": thread,
                   "settledAt": format!("2026-01-01T00:00:0{n}.000Z")}),
        )
        .await;
    }
    let before = json!({"settledAt": "2030-01-01T00:00:00.000Z"});
    for (projects, expected) in [
        (Some(json!([ROWLESS])), vec!["r2", "r1"]),
        (Some(json!([project_id()])), vec!["p1"]),
        (Some(json!(["elsewhere"])), vec![]),
        (None, vec!["p1", "r2", "r1"]),
    ] {
        let mut input = json!({"before": before, "limit": 10});
        if let Some(projects) = &projects {
            input["projectIds"] = projects.clone();
        }
        let page = call(
            &engine,
            "orchestration.getOlderSettledThreads",
            input.clone(),
        )
        .await
        .unwrap_or_else(|e| panic!("{input}: {e}"));
        assert_eq!(ids(&page, "threads"), expected, "{input}");
        for row in page["threads"].as_array().unwrap() {
            assert_eq!(row["pullRequests"][0]["number"], 7, "{row}");
        }
        let mut search =
            json!({"query": "osprey", "olderSettledBefore": "2030-01-01T00:00:00.000Z"});
        if let Some(projects) = projects {
            search["projectIds"] = projects;
        }
        let found = call(&engine, "orchestration.searchThreads", search.clone())
            .await
            .unwrap_or_else(|e| panic!("{search}: {e}"));
        let mut found = ids(&found, "threads");
        found.sort();
        let mut want: Vec<String> = expected.iter().map(|s| (*s).to_owned()).collect();
        want.sort();
        assert_eq!(found, want, "{search}");
    }
    // Paged one at a time from a cursor, the second folder's thread follows the first.
    let first = call(
        &engine,
        "orchestration.getOlderSettledThreads",
        json!({"before": before, "projectIds": [ROWLESS], "limit": 1}),
    )
    .await
    .unwrap();
    assert_eq!(ids(&first, "threads"), ["r2"]);
    let cursor = &first["threads"][0];
    let next = call(
        &engine,
        "orchestration.getOlderSettledThreads",
        json!({"before": {"settledAt": cursor["settledAt"], "threadId": "r2"},
            "projectIds": [ROWLESS], "limit": 1}),
    )
    .await
    .unwrap();
    assert_eq!(ids(&next, "threads"), ["r1"]);
    let counts = call(
        &engine,
        "orchestration.getOlderSettledThreads",
        json!({"before": before, "limit": 0}),
    )
    .await
    .unwrap();
    assert!(
        counts["counts"]
            .as_array()
            .unwrap()
            .contains(&json!({"projectId": ROWLESS, "count": 2})),
        "{counts}"
    );
    dispatch(
        &engine,
        json!({"type": "thread.archive", "commandId": "r2:a", "threadId": "r2"}),
    )
    .await;
    let archived = call(&engine, "orchestration.getArchivedShellSnapshot", json!({}))
        .await
        .unwrap();
    let [row] = archived["threads"].as_array().unwrap().as_slice() else {
        panic!("one archived thread: {archived}")
    };
    assert_eq!(row["id"], "r2");
    assert_eq!(row["folderPath"], json!(two));
    assert_eq!(row["projectId"], ROWLESS);
}
