//! A thread bound to its own folder (`folderPath`) never has that folder, or the Git checkout
//! around it, checkpointed, restored or cleaned by the server.
//!
//! - A bound thread's turns take no checkpoint capture and leave no ref.
//! - `checkpoint.rollback` with file restore is refused for a bound thread
//!   (`BOUND_FOLDER_RESTORE_MESSAGE`), also for a record another server version saved, which
//!   holds checkpoints from before the binding.
//! - A conversation-only rewind (`restoreFiles: false`) still works, and deletes no ref.
//! - A thread in an isolated managed worktree cannot restore files while another thread is
//!   bound to a folder inside that worktree.
//! - All of this holds after a restart, with several threads bound to the same folder.
//!
//! Every test compares the bytes of each seeded file, the `(dev, inode)` of each folder and
//! the refs of each repository before and after each step.
//!
//! Bindings are seeded through `seed_thread_fields`, as a saved record from another server
//! version would read; no client can create a bound thread yet.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;

use super::checkpoint_tests::{Repo, create_in, open_repo, turn};
use super::*;

// ---------------------------------------------------------------------------------------
// Fixtures

/// Runs `git` in `dir` with fixed author data, as `Repo::git` does for its own folder.
fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn commit_all(dir: &Path, message: &str) {
    git_in(dir, &["add", "-A"]);
    git_in(dir, &["commit", "-qm", message]);
}

fn write_file(dir: &Path, rel: &str, text: &str) {
    let file = dir.join(rel);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

/// What the checkpoint code of this server leaves in a repository: its refs.
fn checkpoint_refs(repo: &Path) -> String {
    git_in(repo, &["for-each-ref", conn_vcs::checkpoint::REFS_PREFIX])
}

/// Everything in `dirs` and `repos` that a checkpoint, a restore or a clean could change.
#[derive(Debug, PartialEq, Eq)]
struct State {
    /// Every file (its bytes) and directory (`None`) under the watched folders, `.git` apart.
    entries: BTreeMap<PathBuf, Option<Vec<u8>>>,
    /// The `(dev, inode)` of each watched folder.
    ids: Vec<(u64, u64)>,
    /// Each repository's refs and `HEAD`.
    git: Vec<String>,
}

fn collect(dir: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => {
                out.insert(path.clone(), None);
                collect(&path, out);
            }
            Ok(kind) if kind.is_file() => {
                let bytes = std::fs::read(&path).unwrap();
                out.insert(path, Some(bytes));
            }
            _ => {}
        }
    }
}

/// The folders and repositories one test watches.
struct Watch {
    dirs: Vec<PathBuf>,
    repos: Vec<PathBuf>,
}

impl Watch {
    fn state(&self) -> State {
        let mut entries = BTreeMap::new();
        for dir in &self.dirs {
            entries.insert(dir.clone(), None);
            collect(dir, &mut entries);
        }
        let ids = self
            .dirs
            .iter()
            .map(|dir| {
                let meta = std::fs::metadata(dir).unwrap();
                (meta.dev(), meta.ino())
            })
            .collect();
        let git = self
            .repos
            .iter()
            .map(|repo| {
                format!(
                    "{}\n{}",
                    git_in(repo, &["for-each-ref"]),
                    git_in(repo, &["rev-parse", "HEAD"])
                )
            })
            .collect();
        State { entries, ids, git }
    }
}

/// A canonical folder path under `repo`.
fn under(repo: &Repo, rel: &str) -> PathBuf {
    PathBuf::from(repo.root()).join(rel)
}

fn str_of(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// The repository's tracked file is edited and an untracked draft is added: work that a
/// restore or a clean would destroy.
fn dirty_root(repo: &Repo) {
    repo.write("README.md", "hello\nlocal edit, not committed\n");
    repo.write("draft.txt", "an unsaved draft\n");
}

/// A tracked file with an uncommitted edit, an untracked draft and a deep file under `dir`.
fn dirty_folder(dir: &Path) {
    write_file(dir, "tracked.txt", "tracked\nedited, not committed\n");
    write_file(dir, "draft.txt", "an unsaved draft in the folder\n");
    write_file(dir, "deep/er/file.bin", "bytes\u{0}in\u{1}a deep file\n");
}

fn bind(folder: &Path) -> Value {
    json!({"folderPath": str_of(folder)})
}

/// A bound turn's fixture: the project's Git repository `repo`, the folder `folder` to bind
/// and what to watch.
struct Case {
    repo: Repo,
    folder: PathBuf,
    watch: Watch,
    /// Keeps a folder outside the repository alive.
    _outside: Option<Repo>,
}

/// F = R/nested/sub, a plain subdirectory of the repository R.
fn plain_subfolder(name: &str) -> Case {
    let repo = Repo::new(name);
    let folder = under(&repo, "nested/sub");
    write_file(&folder, "tracked.txt", "tracked\n");
    commit_all(Path::new(&repo.root()), "nested");
    dirty_root(&repo);
    dirty_folder(&folder);
    let watch = Watch {
        dirs: vec![PathBuf::from(repo.root()), folder.clone()],
        repos: vec![PathBuf::from(repo.root())],
    };
    Case {
        repo,
        folder,
        watch,
        _outside: None,
    }
}

/// F is a folder with no repository, outside the project's repository R.
fn outside_folder(name: &str) -> Case {
    let repo = Repo::new(name);
    dirty_root(&repo);
    let outside = Repo::plain(&format!("{name}-outside"));
    let folder = PathBuf::from(outside.root());
    dirty_folder(&folder);
    let watch = Watch {
        dirs: vec![PathBuf::from(repo.root()), folder.clone()],
        repos: vec![PathBuf::from(repo.root())],
    };
    Case {
        repo,
        folder,
        watch,
        _outside: Some(outside),
    }
}

/// F = R/nested-git, a Git repository of its own inside the repository R.
fn nested_repository(name: &str) -> Case {
    let repo = Repo::new(name);
    dirty_root(&repo);
    let folder = under(&repo, "nested-git");
    std::fs::create_dir_all(&folder).unwrap();
    git_in(&folder, &["init", "-q", "-b", "main"]);
    write_file(&folder, "tracked.txt", "tracked\n");
    commit_all(&folder, "inner");
    dirty_folder(&folder);
    let watch = Watch {
        dirs: vec![PathBuf::from(repo.root()), folder.clone()],
        repos: vec![PathBuf::from(repo.root()), folder.clone()],
    };
    Case {
        repo,
        folder,
        watch,
        _outside: None,
    }
}

fn opened_cwds(provider: &FakeProvider) -> Vec<Value> {
    crate::lock(&provider.opened_policies)
        .iter()
        .map(|p| p["cwd"].clone())
        .collect()
}

/// Lets a late capture, if the server wrongly took one, finish before the checks.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(300)).await;
}

// ---------------------------------------------------------------------------------------
// The first turn of a bound thread

/// A new thread bound to `case.folder` runs two turns (a first one and a warm one) to the end
/// on the fake provider, which writes a file into its folder. No checkpoint is captured: no
/// ref in any repository, no ready checkpoint, no changed byte, the same folder.
async fn bound_turns_take_no_checkpoint(name: &str, case: Case) {
    let before = case.watch.state();
    let db = TempDb::new(name);
    let (engine, provider) = open_repo(&db, &case.repo);
    dispatch(&engine, create_in(&case.repo, "t1", "c1")).await;
    engine
        .seed_thread_fields("t1", bind(&case.folder))
        .await
        .unwrap();
    let mut stream = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut stream).await;
    turn(
        &engine,
        &mut stream,
        "c2",
        "write fresh.txt made by the first turn",
    )
    .await;
    assert_eq!(
        state_without(&case, &["fresh.txt"]),
        before,
        "after the first turn"
    );
    turn(
        &engine,
        &mut stream,
        "c3",
        "write second.txt made by a warm turn",
    )
    .await;
    settle().await;

    assert_eq!(
        opened_cwds(&provider),
        [json!(str_of(&case.folder))],
        "the provider ran in the bound folder"
    );
    assert_eq!(
        std::fs::read_to_string(case.folder.join("fresh.txt")).unwrap(),
        "made by the first turn\n",
        "the turn really ran there"
    );
    assert_eq!(
        state_without(&case, &["fresh.txt", "second.txt"]),
        before,
        "after both turns"
    );
    for repo in &case.watch.repos {
        assert_eq!(
            checkpoint_refs(repo).trim(),
            "",
            "no checkpoint ref in {}",
            repo.display()
        );
    }
    let p = projection(&engine, "t1").await;
    assert_eq!(
        run_statuses(&p),
        [
            ("run:t1:1".into(), "completed".into()),
            ("run:t1:2".into(), "completed".into())
        ]
    );
    assert!(
        p["checkpoints"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|checkpoint| checkpoint["status"] != "ready"),
        "no ready checkpoint: {}",
        p["checkpoints"]
    );
    assert_eq!(p["thread"]["folderPath"], json!(str_of(&case.folder)));
}

/// The state with the files the fake provider wrote (`names` in the bound folder) taken out.
fn state_without(case: &Case, names: &[&str]) -> State {
    let mut state = case.watch.state();
    for name in names {
        state.entries.remove(&case.folder.join(name));
    }
    state
}

#[tokio::test(flavor = "current_thread")]
async fn bound_folder_first_turn_takes_no_checkpoint_in_a_plain_subfolder() {
    bound_turns_take_no_checkpoint("bound-cp-plain", plain_subfolder("bound-cp-plain")).await;
}

#[tokio::test(flavor = "current_thread")]
async fn bound_folder_first_turn_takes_no_checkpoint_outside_any_repository() {
    bound_turns_take_no_checkpoint("bound-cp-outside", outside_folder("bound-cp-outside")).await;
}

#[tokio::test(flavor = "current_thread")]
async fn bound_folder_first_turn_takes_no_checkpoint_in_a_nested_repository() {
    bound_turns_take_no_checkpoint("bound-cp-nested", nested_repository("bound-cp-nested")).await;
}

// ---------------------------------------------------------------------------------------
// Rollback

/// A thread whose worktree is `repo`, so its files may be restored.
fn create_worktree_thread(repo: &Repo) -> Value {
    let mut command = create_in(repo, "t1", "c1");
    command["worktreePath"] = json!(repo.root());
    command["branch"] = json!("main");
    command
}

fn rollback(command: &str, checkpoint: &Value, restore_files: Option<bool>) -> Value {
    let mut command = json!({
        "type": "checkpoint.rollback", "commandId": command, "threadId": "t1",
        "scopeId": checkpoint["scopeId"], "checkpointId": checkpoint["id"],
    });
    if let Some(restore) = restore_files {
        command["restoreFiles"] = json!(restore);
    }
    command
}

fn checkpoint_at(p: &Value, ordinal: u64) -> Value {
    p["checkpoints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["ordinalWithinScope"] == ordinal)
        .cloned()
        .unwrap_or_else(|| panic!("checkpoint {ordinal}"))
}

/// Waits until `done` holds for thread `t1`'s projection.
async fn until(engine: &SqliteEngine, done: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..250 {
        let p = projection(engine, "t1").await;
        if done(&p) {
            return p;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "the thread never got there: {}",
        projection(engine, "t1").await
    )
}

fn refused_message<T, E: serde::Serialize>(result: Result<T, EngineError<E>>) -> String {
    let Err(EngineError::Rejected(error)) = result else {
        panic!("the command is refused")
    };
    to_json(&error)["message"].as_str().unwrap().to_owned()
}

fn run_state(p: &Value) -> Vec<String> {
    p["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|run| run["status"].as_str().unwrap().to_owned())
        .collect()
}

/// An unbound thread `t1` with its own worktree (the repository itself) that ran three
/// turns, so it holds checkpoints. `bind` then saves a folder binding on it, as a record
/// that another server version saved: the checkpoints stay, the worktree is cleared.
struct Rewind {
    db: TempDb,
    repo: Repo,
    folder: PathBuf,
    watch: Watch,
    engine: SqliteEngine,
    provider: Arc<FakeProvider>,
}

impl Rewind {
    async fn new(name: &str) -> Self {
        let db = TempDb::new(name);
        let repo = Repo::new(name);
        let folder = under(&repo, "nested/sub");
        write_file(&folder, "tracked.txt", "tracked\n");
        commit_all(Path::new(&repo.root()), "nested");
        dirty_root(&repo);
        dirty_folder(&folder);
        let (engine, provider) = open_repo(&db, &repo);
        dispatch(&engine, create_worktree_thread(&repo)).await;
        let mut stream = engine
            .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
            .await
            .unwrap();
        next(&mut stream).await;
        for (i, text) in [
            "write a.txt one",
            "write b.txt two",
            "write nested/sub/c.txt three",
        ]
        .iter()
        .enumerate()
        {
            turn(&engine, &mut stream, &format!("turn-{i}"), text).await;
        }
        drop(stream);
        let watch = Watch {
            dirs: vec![PathBuf::from(repo.root()), folder.clone()],
            repos: vec![PathBuf::from(repo.root())],
        };
        let rewind = Self {
            db,
            repo,
            folder,
            watch,
            engine,
            provider,
        };
        let refs = checkpoint_refs(&rewind.watch.repos[0]);
        assert!(
            !refs.trim().is_empty(),
            "the unbound turns took checkpoints before the binding"
        );
        rewind
    }

    /// Binds `thread` to the folder and clears its worktree: a record with both is refused.
    async fn bind(&self, thread: &str) {
        self.engine
            .seed_thread_fields(
                thread,
                json!({"folderPath": str_of(&self.folder), "worktreePath": null, "branch": null}),
            )
            .await
            .unwrap();
    }

    async fn target(&self, ordinal: u64) -> Value {
        checkpoint_at(&projection(&self.engine, "t1").await, ordinal)
    }

    /// File restore, asked both ways it can be asked (`restoreFiles` absent or true), is
    /// refused with `message`; nothing changes.
    async fn assert_restore_refused(&self, message: &str, target: &Value, expect: &State) {
        for restore in [None, Some(true)] {
            let command = rollback(&command_id("rb-restore"), target, restore);
            let refused = self.engine.dispatch(from_json(command).unwrap()).await;
            assert_eq!(
                refused_message(refused),
                message,
                "restoreFiles {restore:?}"
            );
            assert_eq!(&self.watch.state(), expect, "restoreFiles {restore:?}");
        }
        let p = projection(&self.engine, "t1").await;
        assert!(
            p["thread"]["rollbackRequestId"].is_null(),
            "{}",
            p["thread"]
        );
        assert!(p["thread"]["rollbackFailure"].is_null(), "{}", p["thread"]);
        assert_eq!(run_state(&p), ["completed", "completed", "completed"]);
    }

    /// A conversation-only rewind to `target` ends with the later runs rolled back, the
    /// provider rolled back, and every byte, folder and ref as `expect` has it.
    async fn assert_rewind_works(&self, target: &Value, expect: &State) {
        let provider_rollbacks = self.provider.rollbacks.lock().unwrap().len();
        dispatch(
            &self.engine,
            rollback(&command_id("rb-talk"), target, Some(false)),
        )
        .await;
        let p = until(&self.engine, |p| p["runs"][2]["status"] == "rolled_back").await;
        assert!(p["thread"]["rollbackFailure"].is_null(), "{}", p["thread"]);
        assert_eq!(run_state(&p), ["completed", "rolled_back", "rolled_back"]);
        assert_eq!(
            self.provider.rollbacks.lock().unwrap().len(),
            provider_rollbacks + 1,
            "the provider rolled the conversation back"
        );
        settle().await;
        assert_eq!(&self.watch.state(), expect, "after the rewind");
        for name in ["a.txt", "b.txt"] {
            assert!(self.repo.read(name).is_some(), "{name} stays");
        }
        assert_eq!(
            std::fs::read_to_string(self.folder.join("c.txt")).unwrap(),
            "three\n"
        );
    }
}

/// File restore on a bound thread is refused before it creates a ref or changes a byte.
#[tokio::test(flavor = "current_thread")]
async fn bound_folder_file_restore_is_rejected_and_changes_nothing() {
    let fx = Rewind::new("bound-cp-restore").await;
    let target = fx.target(1).await;
    fx.bind("t1").await;
    let before = fx.watch.state();
    fx.assert_restore_refused(BOUND_RESTORE, &target, &before)
        .await;
    // The refusal also holds for the start of the thread and the newest checkpoint.
    for ordinal in [0, 3] {
        let target = fx.target(ordinal).await;
        fx.assert_restore_refused(BOUND_RESTORE, &target, &before)
            .await;
    }
    assert!(fx.provider.rollbacks.lock().unwrap().is_empty());
}

/// A conversation-only rewind works on the bound thread. It deletes no ref: the stale
/// checkpoint refs of the earlier, unbound turns stay.
#[tokio::test(flavor = "current_thread")]
async fn bound_folder_conversation_rewind_works_and_deletes_no_refs() {
    let fx = Rewind::new("bound-cp-rewind").await;
    let target = fx.target(1).await;
    let p = projection(&fx.engine, "t1").await;
    let stale: Vec<String> = [2, 3]
        .into_iter()
        .map(|n| checkpoint_at(&p, n)["ref"].as_str().unwrap().to_owned())
        .collect();
    fx.bind("t1").await;
    let before = fx.watch.state();
    let refs_before = checkpoint_refs(&fx.watch.repos[0]);

    fx.assert_rewind_works(&target, &before).await;

    let refs_after = checkpoint_refs(&fx.watch.repos[0]);
    assert_eq!(refs_after, refs_before, "no ref deleted or added");
    for reference in &stale {
        assert!(refs_after.contains(reference), "{reference} stays");
    }

    assert_eq!(fx.watch.state(), before, "the rewind touches no file");
}

// ---------------------------------------------------------------------------------------
// A neighbour in a managed worktree

/// Thread A works in an isolated managed worktree W and may restore files there. Thread B is
/// bound to W/sub. A's file restore is refused as a shared workspace, and W/sub keeps every
/// byte and its identity.
#[tokio::test(flavor = "current_thread")]
async fn bound_folder_in_a_managed_worktree_blocks_the_owner_s_file_restore() {
    neighbour_blocks_restore("bound-cp-neighbour", false).await;
}

/// The same with the bound neighbour deleted: its retained binding still protects its folder.
#[tokio::test(flavor = "current_thread")]
async fn a_deleted_bound_neighbour_still_blocks_the_owner_s_file_restore() {
    neighbour_blocks_restore("bound-cp-neighbour-del", true).await;
}

async fn neighbour_blocks_restore(name: &str, delete_neighbour: bool) {
    let db = TempDb::new(name);
    let root = Repo::new(name);
    let worktree = Repo::plain(&format!("{name}-wt"));
    root.git(&["worktree", "add", "-b", "probe", &worktree.root(), "HEAD"]);
    let wt = PathBuf::from(worktree.root());
    let sub = wt.join("sub");
    write_file(&wt, "README.md", "hello\nan edit in the worktree\n");
    write_file(&wt, "draft.txt", "an unsaved draft\n");
    dirty_folder(&sub);
    write_file(&sub, "notes.txt", "notes of the bound thread\n");

    let (engine, _provider) = open_repo(&db, &root);
    let mut owner = create_in(&root, "t1", "c1");
    owner["worktreePath"] = json!(worktree.root());
    owner["branch"] = json!("probe");
    dispatch(&engine, owner).await;
    let mut stream = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut stream).await;
    turn(&engine, &mut stream, "turn-0", "write a.txt one").await;
    turn(&engine, &mut stream, "turn-1", "write b.txt two").await;
    let p = projection(&engine, "t1").await;
    let target = checkpoint_at(&p, 1);
    assert_eq!(p["checkpointScopes"][0]["cwd"], worktree.root());

    dispatch(&engine, create_in(&root, "t2", "c2")).await;
    engine.seed_thread_fields("t2", bind(&sub)).await.unwrap();
    if delete_neighbour {
        dispatch(
            &engine,
            json!({"type": "thread.delete", "commandId": "del-t2", "threadId": "t2"}),
        )
        .await;
    }

    let watch = Watch {
        dirs: vec![wt.clone(), sub.clone(), PathBuf::from(root.root())],
        repos: vec![wt.clone()],
    };
    let before = watch.state();
    let refs_before = checkpoint_refs(&wt);
    assert!(!refs_before.is_empty(), "A's checkpoints exist");
    for (i, restore) in [None, Some(true)].into_iter().enumerate() {
        let refused = engine
            .dispatch(from_json(rollback(&format!("rb-{i}"), &target, restore)).unwrap())
            .await;
        assert_eq!(
            refused_message(refused),
            crate::rollback::SHARED_WORKSPACE_RESTORE_MESSAGE,
            "restoreFiles {restore:?}"
        );
        assert_eq!(watch.state(), before, "restoreFiles {restore:?}");
    }
    assert_eq!(checkpoint_refs(&wt), refs_before);
    let p = projection(&engine, "t1").await;
    assert!(
        p["thread"]["rollbackRequestId"].is_null(),
        "{}",
        p["thread"]
    );
    assert_eq!(run_state(&p), ["completed", "completed"]);
    if !delete_neighbour {
        assert_eq!(
            projection(&engine, "t2").await["thread"]["folderPath"],
            json!(str_of(&sub)),
            "the neighbour stays bound"
        );
    }
}

// ---------------------------------------------------------------------------------------
// A thread bound from its first turn

/// A thread bound before its first turn still gets a checkpoint scope, so its conversation
/// can be rewound. Its checkpoints are all `missing`: no ref anywhere. File restore is
/// refused, and a conversation-only rewind between its own turns works and changes nothing.
#[tokio::test(flavor = "current_thread")]
async fn a_thread_bound_from_the_start_can_rewind_its_conversation() {
    let case = plain_subfolder("bound-cp-own-rewind");
    let db = TempDb::new("bound-cp-own-rewind");
    let (engine, provider) = open_repo(&db, &case.repo);
    dispatch(&engine, create_in(&case.repo, "t1", "c1")).await;
    engine
        .seed_thread_fields("t1", bind(&case.folder))
        .await
        .unwrap();
    let mut stream = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut stream).await;
    turn(&engine, &mut stream, "turn-1", "write one.txt one").await;
    turn(&engine, &mut stream, "turn-2", "write two.txt two").await;
    turn(&engine, &mut stream, "turn-3", "write three.txt three").await;
    settle().await;
    let before = case.watch.state();
    for repo in &case.watch.repos {
        assert_eq!(
            checkpoint_refs(repo).trim(),
            "",
            "no ref in {}",
            repo.display()
        );
    }
    let p = projection(&engine, "t1").await;
    let checkpoints = p["checkpoints"].as_array().unwrap();
    assert!(!checkpoints.is_empty(), "the bound thread has checkpoints");
    assert!(
        checkpoints.iter().all(|c| c["status"] == "missing"),
        "{checkpoints:?}"
    );
    let target = checkpoint_at(&p, 1);

    for restore in [None, Some(true)] {
        let command = rollback(&command_id("rb-own-restore"), &target, restore);
        let refused = engine.dispatch(from_json(command).unwrap()).await;
        assert_eq!(
            refused_message(refused),
            BOUND_RESTORE,
            "restoreFiles {restore:?}"
        );
        assert_eq!(case.watch.state(), before, "restoreFiles {restore:?}");
    }

    dispatch(
        &engine,
        rollback(&command_id("rb-own-talk"), &target, Some(false)),
    )
    .await;
    let p = until(&engine, |p| p["runs"][2]["status"] == "rolled_back").await;
    assert!(p["thread"]["rollbackFailure"].is_null(), "{}", p["thread"]);
    assert_eq!(run_state(&p), ["completed", "rolled_back", "rolled_back"]);
    assert_eq!(provider.rollbacks.lock().unwrap().len(), 1);
    settle().await;
    assert_eq!(case.watch.state(), before, "the rewind touches no file");
    for repo in &case.watch.repos {
        assert_eq!(
            checkpoint_refs(repo).trim(),
            "",
            "no ref in {}",
            repo.display()
        );
    }
}

// ---------------------------------------------------------------------------------------
// Several threads on one folder, and a restart

/// Three threads reference one folder: the thread with the old checkpoints, one that ran a
/// bound turn, and an idle one. After a restart, file restore is still refused and a
/// conversation-only rewind still works, with no byte, folder or ref changed.
#[tokio::test(flavor = "current_thread")]
async fn bound_folder_rules_hold_after_a_restart_with_several_threads() {
    let fx = Rewind::new("bound-cp-restart").await;
    let target = fx.target(1).await;
    fx.bind("t1").await;
    for (thread, command) in [("t2", "c-t2"), ("t3", "c-t3")] {
        dispatch(&fx.engine, create_in(&fx.repo, thread, command)).await;
        fx.bind(thread).await;
    }
    dispatch(
        &fx.engine,
        message("t2", "m-t2", "write t2.txt from the second thread"),
    )
    .await;
    run_to_end(&fx.engine, "t2", "run:t2:1").await;
    settle().await;
    let before = fx.watch.state();
    let refs_before = checkpoint_refs(&fx.watch.repos[0]);
    assert!(
        before.entries.contains_key(&fx.folder.join("t2.txt")),
        "the second thread's bound turn ran in the folder"
    );

    // The restart: the engine stops and a new one opens the same state.
    fx.engine.shutdown().await;
    let Rewind {
        db,
        repo,
        folder,
        watch,
        engine,
        provider: _,
    } = fx;
    drop(engine);
    let (engine, provider) = open_repo(&db, &repo);
    let fx = Rewind {
        db,
        repo,
        folder,
        watch,
        engine,
        provider,
    };

    assert_eq!(fx.watch.state(), before, "the restart touches nothing");
    for thread in ["t1", "t2", "t3"] {
        let p = projection(&fx.engine, thread).await;
        assert_eq!(
            p["thread"]["folderPath"],
            json!(str_of(&fx.folder)),
            "{thread} stays bound"
        );
        assert!(p["thread"]["worktreePath"].is_null(), "{thread}");
    }
    fx.assert_restore_refused(BOUND_RESTORE, &target, &before)
        .await;
    assert_eq!(checkpoint_refs(&fx.watch.repos[0]), refs_before);
    fx.assert_rewind_works(&target, &before).await;
    assert_eq!(checkpoint_refs(&fx.watch.repos[0]), refs_before);
    for thread in ["t1", "t2", "t3"] {
        assert_eq!(
            projection(&fx.engine, thread).await["thread"]["folderPath"],
            json!(str_of(&fx.folder)),
            "{thread} stays bound after the rewind"
        );
    }
}

/// `crate::rollback::BOUND_FOLDER_RESTORE_MESSAGE`, spelled out so the base build runs these tests.
const BOUND_RESTORE: &str = "File restore is not available for a thread bound to its own folder. Rewind the conversation without restoring files instead.";

/// A command id no earlier command in the process used: the store remembers refusals by id.
fn command_id(prefix: &str) -> String {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{prefix}-{n}")
}
