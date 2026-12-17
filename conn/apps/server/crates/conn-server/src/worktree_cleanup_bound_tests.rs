//! A thread bound to its own folder (`folderPath`): worktree cleanup never removes a managed
//! worktree while any retained thread record (live, archived or deleted) binds a folder at or
//! below it, and never reads a bound thread's stray `worktreePath` as a managed checkout.
//!
//! Registered at the end of `worktree_cleanup.rs`, so `use super::*;` reaches its private items.
//! The fixture is a copy of the minimum of `worktree_cleanup_tests.rs`, whose own is private.

use std::{
    collections::BTreeMap,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};

use conn_contract::from_json;
use conn_engine::{Engine, EngineConfig, ManualClock, ProjectConfig, SqliteEngine};
use serde_json::{Value, json};

use super::*;

const T0: u64 = 1_795_000_000_000;

/// `Keep::because` text, as `sentence` capitalises it in an [`Entry`].
const BOUND: &str = "A thread's own folder lies inside it";
const UNLOCATED: &str = "A thread's folder binding cannot be located";

fn git(cwd: &Path, args: &[&str]) -> String {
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
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// What a folder holds: each entry's bytes (none for a folder) and its `(dev, ino)`. Git's own
/// `.git` entries are left out: Git may refresh its index while it reads the folder.
#[derive(Debug, PartialEq, Eq)]
struct Snap(BTreeMap<String, (Option<Vec<u8>>, u64, u64)>);

impl Snap {
    fn of(root: &Path) -> Self {
        let mut found = BTreeMap::new();
        Self::walk(root, root, &mut found);
        Self(found)
    }

    fn walk(root: &Path, dir: &Path, found: &mut BTreeMap<String, (Option<Vec<u8>>, u64, u64)>) {
        let meta = std::fs::metadata(dir).unwrap();
        let name = dir
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        found.insert(format!("{name}/"), (None, meta.dev(), meta.ino()));
        let mut children: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        children.sort();
        for child in children {
            if child.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            let meta = std::fs::symlink_metadata(&child).unwrap();
            if meta.is_dir() {
                Self::walk(root, &child, found);
            } else {
                let key = child
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                found.insert(
                    key,
                    (Some(std::fs::read(&child).unwrap()), meta.dev(), meta.ino()),
                );
            }
        }
    }
}

/// What the nested folder `W/nested` holds.
#[derive(Clone, Copy, Debug)]
enum Shape {
    /// A committed file, edited and not committed again, and an untracked draft.
    Tracked,
    /// Untracked files only, in a folder Git does not track.
    Untracked,
    /// Its own Git repository with an uncommitted edit and an untracked draft.
    Repo,
    /// A committed file and nothing else: the worktree has no local changes.
    Committed,
}

/// How the owner thread's worktree becomes eligible for removal.
#[derive(Clone, Copy, Debug)]
enum Way {
    Age,
    OnDelete,
}

/// A real project with a bare `origin`, a state folder whose `worktrees` holds a linked
/// worktree on `feature`, an engine on a manual clock, and a terminal manager.
struct Fx {
    dir: PathBuf,
    project: PathBuf,
    state: PathBuf,
    worktree: PathBuf,
    clock: Arc<ManualClock>,
    engine_slot: Option<Arc<SqliteEngine>>,
    environment: Arc<Environment>,
    terminals: TerminalManager,
    host: Arc<crate::host::Host>,
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn open_engine(
    state: &Path,
    project: &Path,
    clock: &Arc<ManualClock>,
    host: &Arc<crate::host::Host>,
) -> Arc<SqliteEngine> {
    let mut config = EngineConfig::new(state.join("engine.sqlite"));
    config.projects = vec![ProjectConfig {
        title: "Project".into(),
        workspace_root: project.to_string_lossy().into_owned(),
    }];
    config.clock = clock.clone();
    config.checkpoints = true;
    config.providers = vec![Arc::new(conn_engine::fake::FakeProvider::new("codex"))];
    config.host = Some(host.clone());
    Arc::new(SqliteEngine::open(config).unwrap())
}

impl Fx {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("conn-wt-bound-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        let origin = dir.join("origin.git");
        let project = dir.join("project");
        git(
            &dir,
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                origin.to_str().unwrap(),
            ],
        );
        git(
            &dir,
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                project.to_str().unwrap(),
            ],
        );
        git(&project, &["config", "user.name", "test"]);
        git(&project, &["config", "user.email", "test@example.com"]);
        git(&project, &["checkout", "-q", "-b", "main"]);
        std::fs::write(project.join("README.md"), "# repo\n").unwrap();
        git(&project, &["add", "-A"]);
        git(&project, &["commit", "-qm", "init"]);
        git(&project, &["push", "-q", "-u", "origin", "main"]);
        git(&project, &["remote", "set-head", "origin", "main"]);
        let state = dir.join("state");
        let worktree = state.join("worktrees").join("feature");
        git(
            &project,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                worktree.to_str().unwrap(),
            ],
        );
        let clock = Arc::new(ManualClock::at(T0));
        let environment =
            Arc::new(Environment::load(&state, None, state.clone(), Default::default()).unwrap());
        let terminals = crate::methods::terminal::manager(Some(&environment));
        let host = Arc::new(crate::host::Host::new(
            environment.clone(),
            None,
            crate::methods::vcs::VcsShared::default(),
            terminals.clone(),
        ));
        let engine = open_engine(&state, &project, &clock, &host);
        Self {
            dir,
            project,
            state,
            worktree,
            clock,
            engine_slot: Some(engine),
            environment,
            terminals,
            host,
        }
    }

    fn engine(&self) -> Arc<SqliteEngine> {
        self.engine_slot.clone().unwrap()
    }

    /// Stops the engine and opens a new one on the same state folder and clock.
    fn restart(&mut self) {
        self.engine_slot = None;
        self.engine_slot = Some(open_engine(
            &self.state,
            &self.project,
            &self.clock,
            &self.host,
        ));
    }

    fn project_id(&self) -> String {
        SqliteEngine::project_id_for(&self.project.to_string_lossy())
    }

    fn cleanup(&self) -> WorktreeCleanup {
        WorktreeCleanup::new(
            self.engine(),
            self.environment.clone(),
            self.terminals.clone(),
            None,
        )
    }

    fn rules(&self, storage: Value) {
        self.environment
            .settings
            .update_server(json!({"storageCleanup": storage}))
            .unwrap();
    }

    fn advance_days(&self, days: u64) {
        self.clock.advance(Duration::from_secs(days * 86_400));
    }

    async fn dispatch(&self, command: Value) {
        self.engine()
            .dispatch(from_json(command).unwrap())
            .await
            .ok()
            .unwrap();
    }

    /// A thread in the project checkout (no branch, no worktree).
    async fn plain_thread(&self, id: &str) {
        self.create(id, None, None).await;
    }

    async fn worktree_thread(&self, id: &str, worktree: &Path, branch: &str) {
        self.create(id, Some(worktree), Some(branch)).await;
    }

    async fn create(&self, id: &str, worktree: Option<&Path>, branch: Option<&str>) {
        self.dispatch(json!({
            "type": "thread.create", "commandId": format!("{id}:create"), "threadId": id,
            "projectId": self.project_id(), "title": "Thread",
            "modelSelection": {"instanceId": "codex", "model": "gpt-5.4"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "branch": branch, "worktreePath": worktree.map(|w| w.to_string_lossy().into_owned()),
            "createdBy": "user", "creationSource": "web",
        }))
        .await;
    }

    async fn delete(&self, id: &str) {
        self.dispatch(
            json!({"type": "thread.delete", "commandId": format!("{id}:delete"), "threadId": id}),
        )
        .await;
    }

    async fn archive(&self, id: &str) {
        self.dispatch(
            json!({"type": "thread.archive", "commandId": format!("{id}:archive"), "threadId": id}),
        )
        .await;
    }

    /// Stores `fields` in the thread's record, as another server version saved it.
    async fn seed(&self, id: &str, fields: Value) {
        self.engine().seed_thread_fields(id, fields).await.unwrap();
    }

    /// Binds the thread to `folder`: the canonical spelling, and no worktree.
    async fn bind(&self, id: &str, folder: &Path) {
        self.seed(
            id,
            json!({"folderPath": folder.to_string_lossy(), "worktreePath": null}),
        )
        .await;
    }

    async fn sweep(&self) -> Vec<Entry> {
        self.cleanup().sweep().await
    }

    /// Makes the `feature` worktree's owner thread eligible.
    async fn make_eligible(&self, way: Way, owner: &str) {
        match way {
            Way::Age => {
                self.rules(json!({"worktreeAfterDays": 1}));
                self.advance_days(5);
            }
            Way::OnDelete => {
                self.rules(json!({"worktreeOnDelete": true}));
                self.delete(owner).await;
            }
        }
    }

    /// Seeds `<worktree>/nested` with the shape's data and returns its canonical path.
    fn nested(&self, shape: Shape) -> PathBuf {
        let w = &self.worktree;
        let nested = w.join("nested");
        match shape {
            Shape::Tracked => {
                write(&nested.join("tracked.txt"), b"one\n");
                git(w, &["add", "-A"]);
                git(w, &["commit", "-qm", "tracked"]);
                write(&nested.join("tracked.txt"), b"edited, not committed\n");
                write(&nested.join("draft.txt"), b"my draft\n");
                write(&w.join("README.md"), b"# edited, not committed\n");
            }
            Shape::Untracked => {
                write(&nested.join("draft.txt"), b"my draft\n");
                write(&nested.join("deep/blob.bin"), &[0, 1, 2, 255, 254]);
                write(&w.join("README.md"), b"# edited, not committed\n");
            }
            Shape::Repo => {
                std::fs::create_dir_all(&nested).unwrap();
                git(&nested, &["init", "-q"]);
                write(&nested.join("own.txt"), b"own\n");
                git(&nested, &["add", "-A"]);
                git(&nested, &["commit", "-qm", "own work"]);
                write(&nested.join("own.txt"), b"own, edited\n");
                write(&nested.join("draft.txt"), b"my draft\n");
                write(&w.join("README.md"), b"# edited, not committed\n");
            }
            Shape::Committed => {
                write(&nested.join("tracked.txt"), b"one\n");
                git(w, &["add", "-A"]);
                git(w, &["commit", "-qm", "tracked"]);
            }
        }
        std::fs::canonicalize(&nested).unwrap()
    }

    /// A second managed worktree on branch `second`.
    fn second_worktree(&self) -> PathBuf {
        let path = self.worktree.with_file_name("second");
        git(
            &self.project,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "second",
                path.to_str().unwrap(),
            ],
        );
        path
    }
}

fn entries_for<'a>(entries: &'a [Entry], path: &Path) -> Vec<&'a Entry> {
    entries.iter().filter(|e| e.path == path).collect()
}

/// The sweep kept `path`, once, for `reason`.
fn assert_kept(entries: &[Entry], path: &Path, reason: &str) {
    let found = entries_for(entries, path);
    assert_eq!(
        found.len(),
        1,
        "one entry for {}: {entries:?}",
        path.display()
    );
    assert_eq!(found[0].outcome, Outcome::Kept, "{entries:?}");
    assert_eq!(found[0].reason, reason, "{entries:?}");
}

const SHAPES: [Shape; 4] = [
    Shape::Tracked,
    Shape::Untracked,
    Shape::Repo,
    Shape::Committed,
];

/// 1. The owner is eligible; another thread's own folder lies in its worktree.
#[tokio::test(flavor = "current_thread")]
async fn bound_folder_inside_worktree_keeps_it() {
    for way in [Way::Age, Way::OnDelete] {
        for shape in SHAPES {
            let fx = Fx::new();
            fx.worktree_thread("owner", &fx.worktree, "feature").await;
            let nested = fx.nested(shape);
            fx.plain_thread("bound").await;
            fx.bind("bound", &nested).await;
            fx.make_eligible(way, "owner").await;
            let (whole, inner) = (Snap::of(&fx.worktree), Snap::of(&nested));
            for round in 0..2 {
                let entries = fx.sweep().await;
                assert_kept(&entries, &fx.worktree, BOUND);
                assert!(fx.worktree.exists(), "{way:?} {shape:?} round {round}");
                assert_eq!(Snap::of(&fx.worktree), whole, "{way:?} {shape:?}: worktree");
                assert_eq!(Snap::of(&nested), inner, "{way:?} {shape:?}: nested folder");
            }
        }
    }
}

/// 1b. The binding may name the worktree itself.
#[tokio::test(flavor = "current_thread")]
async fn a_folder_equal_to_the_worktree_root_keeps_it() {
    let fx = Fx::new();
    fx.worktree_thread("owner", &fx.worktree, "feature").await;
    fx.plain_thread("bound").await;
    fx.bind("bound", &fx.worktree).await;
    fx.make_eligible(Way::Age, "owner").await;
    let before = Snap::of(&fx.worktree);
    assert_kept(&fx.sweep().await, &fx.worktree, BOUND);
    assert_eq!(Snap::of(&fx.worktree), before);
}

/// 2. A deleted record still binds its folder.
#[tokio::test(flavor = "current_thread")]
async fn deleted_bound_thread_still_protects() {
    for shape in SHAPES {
        let fx = Fx::new();
        fx.worktree_thread("owner", &fx.worktree, "feature").await;
        let nested = fx.nested(shape);
        fx.plain_thread("bound").await;
        fx.bind("bound", &nested).await;
        fx.delete("bound").await;
        fx.make_eligible(Way::Age, "owner").await;
        let (whole, inner) = (Snap::of(&fx.worktree), Snap::of(&nested));
        assert_kept(&fx.sweep().await, &fx.worktree, BOUND);
        assert_eq!(Snap::of(&fx.worktree), whole, "{shape:?}");
        assert_eq!(Snap::of(&nested), inner, "{shape:?}");
    }
}

/// 2b. An archived record binds its folder too.
#[tokio::test(flavor = "current_thread")]
async fn archived_bound_thread_still_protects() {
    let fx = Fx::new();
    fx.worktree_thread("owner", &fx.worktree, "feature").await;
    let nested = fx.nested(Shape::Committed);
    fx.plain_thread("bound").await;
    fx.bind("bound", &nested).await;
    fx.archive("bound").await;
    fx.make_eligible(Way::Age, "owner").await;
    assert_kept(&fx.sweep().await, &fx.worktree, BOUND);
    assert!(nested.join("tracked.txt").exists());
}

/// 3. A bound thread's `worktreePath` is stray: it is no checkout for cleanup to remove, live or
/// deleted. The second worktree has no other thread.
#[tokio::test(flavor = "current_thread")]
async fn bound_thread_with_a_stray_worktree_path_is_never_a_candidate() {
    for deleted in [false, true] {
        let fx = Fx::new();
        let second = fx.second_worktree();
        let own = fx.dir.join("own-folder");
        write(&own.join("notes.txt"), b"mine\n");
        let own = std::fs::canonicalize(&own).unwrap();
        fx.worktree_thread("bound", &second, "second").await;
        fx.seed(
            "bound",
            json!({
                "folderPath": own.to_string_lossy(), "worktreePath": second.to_string_lossy(),
                "branch": "second",
            }),
        )
        .await;
        if deleted {
            fx.delete("bound").await;
            fx.rules(json!({"worktreeOnDelete": true}));
        } else {
            fx.rules(json!({"worktreeAfterDays": 1}));
        }
        fx.advance_days(5);
        let (second_before, own_before) = (Snap::of(&second), Snap::of(&own));
        let entries = fx.sweep().await;
        assert!(
            entries_for(&entries, &second).is_empty(),
            "deleted={deleted}: {entries:?}"
        );
        assert!(second.exists(), "deleted={deleted}");
        assert_eq!(Snap::of(&second), second_before);
        assert_eq!(Snap::of(&own), own_before);
        assert!(
            git(&fx.project, &["worktree", "list"]).contains("second"),
            "git still lists the worktree"
        );
    }
}

/// 4. A binding stored after the last read: the check after the pause point stops the removal.
/// The worktree has no local changes, so only the binding can keep it.
#[tokio::test(flavor = "current_thread")]
async fn binding_arriving_during_pause_keeps_worktree() {
    let fx = Fx::new();
    fx.worktree_thread("owner", &fx.worktree, "feature").await;
    let nested = fx.nested(Shape::Committed);
    fx.plain_thread("bound").await;
    fx.make_eligible(Way::Age, "owner").await;
    let (whole, inner) = (Snap::of(&fx.worktree), Snap::of(&nested));
    let cleanup = fx.cleanup();
    let pause = cleanup.pause_after_final_check();
    let (entries, ()) = tokio::join!(cleanup.sweep(), async {
        tokio::time::timeout(Duration::from_secs(60), pause.reached.notified())
            .await
            .expect("the sweep reaches the pause point");
        fx.bind("bound", &nested).await;
        pause.resume.notify_one();
    });
    assert_kept(&entries, &fx.worktree, BOUND);
    assert!(fx.worktree.exists());
    assert_eq!(Snap::of(&fx.worktree), whole);
    assert_eq!(Snap::of(&nested), inner);
}

/// 5. Several threads bind folders under one worktree; the records survive a restart, deletion
/// included.
#[tokio::test(flavor = "current_thread")]
async fn bindings_survive_a_restart() {
    let mut fx = Fx::new();
    fx.worktree_thread("owner", &fx.worktree, "feature").await;
    let nested = fx.nested(Shape::Committed);
    let other = fx.worktree.join("other").join("deep");
    write(&other.join("file.txt"), b"x\n");
    let other = std::fs::canonicalize(&other).unwrap();
    for (id, folder) in [("bound-1", &nested), ("bound-2", &other)] {
        fx.plain_thread(id).await;
        fx.bind(id, folder).await;
    }
    fx.make_eligible(Way::Age, "owner").await;
    assert_kept(&fx.sweep().await, &fx.worktree, BOUND);
    fx.restart();
    assert_kept(&fx.sweep().await, &fx.worktree, BOUND);
    fx.delete("bound-1").await;
    assert_kept(&fx.sweep().await, &fx.worktree, BOUND);
    fx.restart();
    fx.delete("bound-2").await;
    let (whole, inner) = (Snap::of(&fx.worktree), Snap::of(&nested));
    assert_kept(&fx.sweep().await, &fx.worktree, BOUND);
    assert_eq!(Snap::of(&fx.worktree), whole);
    assert_eq!(Snap::of(&nested), inner);
}

/// 6. A worktree with no binding inside goes as before, in the same sweep that keeps the other.
#[tokio::test(flavor = "current_thread")]
async fn separate_owned_worktree_still_removed() {
    let fx = Fx::new();
    let second = fx.second_worktree();
    fx.worktree_thread("owner", &fx.worktree, "feature").await;
    fx.worktree_thread("owner-2", &second, "second").await;
    let nested = fx.nested(Shape::Committed);
    fx.plain_thread("bound").await;
    fx.bind("bound", &nested).await;
    fx.make_eligible(Way::Age, "owner").await;
    let (whole, inner) = (Snap::of(&fx.worktree), Snap::of(&nested));
    let entries = fx.sweep().await;
    assert_kept(&entries, &fx.worktree, BOUND);
    let removed = entries_for(&entries, &second);
    assert_eq!(removed.len(), 1, "{entries:?}");
    assert_eq!(removed[0].outcome, Outcome::Removed, "{entries:?}");
    assert!(!second.exists(), "the unbound worktree is gone");
    assert!(
        git(&fx.project, &["rev-parse", "--verify", "refs/heads/second"])
            .trim()
            .len()
            >= 40,
        "its branch stays"
    );
    assert_eq!(Snap::of(&fx.worktree), whole);
    assert_eq!(Snap::of(&nested), inner);
}

/// 7. Deleting the bound thread itself never touches its folder, inside a worktree or not.
#[tokio::test(flavor = "current_thread")]
async fn deleting_the_bound_thread_leaves_its_folder_untouched() {
    for shape in [Shape::Tracked, Shape::Untracked, Shape::Repo] {
        let fx = Fx::new();
        let nested = fx.nested(shape);
        let outside = fx.dir.join("own-folder");
        write(&outside.join("draft.txt"), b"my draft\n");
        write(&outside.join("sub/data.bin"), &[9, 8, 7]);
        let outside = std::fs::canonicalize(&outside).unwrap();
        for (id, folder) in [("inside", &nested), ("outside", &outside)] {
            fx.plain_thread(id).await;
            fx.bind(id, folder).await;
        }
        fx.rules(json!({"worktreeAfterDays": 1, "worktreeOnDelete": true}));
        fx.advance_days(5);
        let before = (
            Snap::of(&fx.worktree),
            Snap::of(&nested),
            Snap::of(&outside),
        );
        fx.delete("inside").await;
        fx.delete("outside").await;
        let entries = fx.sweep().await;
        assert!(
            entries.iter().all(|e| e.outcome != Outcome::Removed),
            "{shape:?}: {entries:?}"
        );
        assert_eq!(Snap::of(&fx.worktree), before.0, "{shape:?}: worktree");
        assert_eq!(Snap::of(&nested), before.1, "{shape:?}: inside folder");
        assert_eq!(Snap::of(&outside), before.2, "{shape:?}: outside folder");
    }
}

/// 8. A binding that is no string cannot be located, so it keeps every candidate.
#[tokio::test(flavor = "current_thread")]
async fn a_binding_that_is_no_text_keeps_every_worktree() {
    let fx = Fx::new();
    fx.worktree_thread("owner", &fx.worktree, "feature").await;
    let nested = fx.nested(Shape::Committed);
    fx.plain_thread("bound").await;
    fx.make_eligible(Way::Age, "owner").await;
    for value in [
        json!(7),
        json!(true),
        json!(["x"]),
        json!({"kind": "folder", "path": nested.to_string_lossy()}),
    ] {
        fx.seed("bound", json!({"folderPath": value, "worktreePath": null}))
            .await;
        assert_kept(&fx.sweep().await, &fx.worktree, UNLOCATED);
        assert!(fx.worktree.exists(), "{value}");
    }
}

/// Control: without any binding the same worktree goes, so the keeps above are the binding's.
#[tokio::test(flavor = "current_thread")]
async fn without_a_binding_the_same_worktree_is_removed() {
    let fx = Fx::new();
    fx.worktree_thread("owner", &fx.worktree, "feature").await;
    fx.nested(Shape::Committed);
    fx.plain_thread("unbound").await;
    fx.make_eligible(Way::Age, "owner").await;
    let entries = fx.sweep().await;
    let found = entries_for(&entries, &fx.worktree);
    assert_eq!(found.len(), 1, "{entries:?}");
    assert_eq!(found[0].outcome, Outcome::Removed, "{entries:?}");
    assert!(!fx.worktree.exists());
}
