//! Files, assets, VCS and the checkout guard for threads bound to their own folders with no
//! Conn Server project row (7D-8b). Every test name starts with `rowless_files_vcs_guard_`, so
//! `cargo test -p conn-server rowless_files_vcs_guard_` runs the suite.
//!
//! A folder binding authorizes its own folder and what is under it, and nothing else: never
//! its parent repository, a sibling checkout, a link out of it, an archived thread's writes,
//! or an automatic pull.

use std::{path::Path, process::Command, sync::Arc};

use serde_json::{Value, json};

use super::rowless_fixture_tests::{Rowless, git, repo};
use super::{Deps, files::Layout};
use crate::{
    auth::Principal,
    environment::Environment,
    table::{CallContext, Failure, Handler, MethodTable},
};

async fn call(
    table: &MethodTable,
    ctx: CallContext,
    tag: &str,
    input: Value,
) -> Result<Value, Failure> {
    let Some(Handler::Unary(handler)) = table.get(tag) else {
        panic!("{tag} is not registered")
    };
    handler(ctx, input).await
}

fn scopes(scopes: &[&str]) -> CallContext {
    CallContext {
        headers: Vec::new(),
        principal: Some(Arc::new(Principal {
            session_id: "s".into(),
            subject: "u".into(),
            scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
            expires_at_ms: u64::MAX,
        })),
        ..CallContext::default()
    }
}

fn read() -> CallContext {
    scopes(&["filesystem:read", "orchestration:read"])
}

fn write() -> CallContext {
    scopes(&["filesystem:write"])
}

/// Files, review (`vcs`) and the guard (`git`) on the rig's engine, with an environment whose
/// server folder is the registered project.
fn table(rig: &Rowless) -> (MethodTable, Deps) {
    let environment = Arc::new(
        Environment::load(
            &rig.dir.join("state"),
            None,
            rig.dir.join("project"),
            Default::default(),
        )
        .unwrap(),
    );
    let deps = Deps {
        files: Some(Arc::new(
            conn_files::Files::open(&rig.dir.join("state")).unwrap(),
        )),
        engine: Some(rig.engine()),
        environment: Some(environment),
        ..Deps::default()
    };
    let mut table = MethodTable::new();
    super::files::register(&mut table, &deps);
    super::vcs::register(&mut table, &deps);
    super::git::register(&mut table, &deps);
    (table, deps)
}

fn favicon(cwd: &str) -> Value {
    json!({"resource": {"_tag": "project-favicon", "cwd": cwd}})
}

fn workspace_file(thread: &str, path: &str) -> Value {
    json!({"resource": {"_tag": "workspace-file", "threadId": thread, "path": path}})
}

/// Review refused the folder as outside every workspace.
fn review_refused(result: &Result<Value, Failure>) -> bool {
    matches!(result, Err(Failure::Fail(e))
        if e["_tag"] == "VcsRepositoryDetectionError"
            && e["detail"].as_str().unwrap_or("").contains("workspace root"))
}

async fn review(table: &MethodTable, cwd: &str) -> Result<Value, Failure> {
    call(
        table,
        CallContext::default(),
        "review.getDiffPreview",
        json!({ "cwd": cwd }),
    )
    .await
}

fn not_found(result: &Result<Value, Failure>) -> bool {
    matches!(result, Err(Failure::Fail(e)) if e["_tag"] == "AssetWorkspaceContextNotFoundError")
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
const SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\"/>";

/// Two rowless bound folders hold the same file names on the same branch. Each thread reads
/// its own folder, live or archived; only the live one writes. Favicons and review follow
/// each verified folder with no project row, and refuse its parent repository and a sibling.
#[tokio::test(flavor = "current_thread")]
async fn rowless_files_vcs_guard_two_folders_read_live_and_archived() {
    let rig = Rowless::new("two");
    // Both folders sit in one parent repository, beside an unbound sibling.
    repo(&rig.dir.join("parent"), &[("top.txt", "parent")]);
    let (a, b, sibling) = (
        rig.path("parent/a"),
        rig.path("parent/b"),
        rig.path("parent/sibling"),
    );
    for (folder, text) in [(&a, "from a"), (&b, "from b"), (&sibling, "sibling")] {
        repo(
            Path::new(folder),
            &[("hello.txt", text), ("favicon.svg", SVG)],
        );
        std::fs::write(Path::new(folder).join("pic.png"), PNG).unwrap();
    }
    rig.launch("t-a", "A", &a, "hi").await;
    rig.launch("t-b", "B", &b, "hi").await;
    rig.archive("t-b").await;
    rig.assert_no_project_made().await;
    let (table, _deps) = table(&rig);

    let layout = Layout::load(Some(&rig.engine())).await;
    for (thread, folder, text) in [("t-a", &a, "from a"), ("t-b", &b, "from b")] {
        assert_eq!(
            layout.thread_root(Some(&rig.engine()), thread).await,
            Ok(Some(folder.clone())),
            "{thread}"
        );
        let served = call(
            &table,
            read(),
            "assets.createUrl",
            workspace_file(thread, "pic.png"),
        )
        .await;
        assert!(served.is_ok(), "{thread}: {served:?}");
        let contents = call(
            &table,
            read(),
            "projects.readFile",
            json!({"cwd": folder, "relativePath": "hello.txt"}),
        )
        .await
        .unwrap();
        assert_eq!(contents["contents"], text, "{thread}");
        // No row, yet the folder's own favicon is served, live or archived.
        let icon = call(&table, read(), "assets.createUrl", favicon(folder)).await;
        assert!(icon.is_ok(), "{thread}: {icon:?}");
        let reviewed = review(&table, folder).await;
        assert!(!review_refused(&reviewed), "{thread}: {reviewed:?}");
        // A file of the other folder or of the parent is not reached through this thread.
        let escaped = call(
            &table,
            read(),
            "assets.createUrl",
            workspace_file(thread, "../top.txt"),
        )
        .await;
        assert!(escaped.is_err(), "{thread}: {escaped:?}");
    }

    // The parent repository and the unbound sibling are no workspace.
    for outside in [rig.path("parent"), sibling.clone()] {
        assert!(
            not_found(&call(&table, read(), "assets.createUrl", favicon(&outside)).await),
            "{outside}"
        );
        assert!(review_refused(&review(&table, &outside).await), "{outside}");
    }

    // Writes: the live folder only, and only inside it.
    let write_to = |cwd: &str, rel: &str| json!({"cwd": cwd, "relativePath": rel, "contents": "w"});
    assert!(
        call(
            &table,
            write(),
            "projects.writeFile",
            write_to(&a, "new.txt")
        )
        .await
        .is_ok()
    );
    assert!(Path::new(&a).join("new.txt").exists());
    let archived = call(
        &table,
        write(),
        "projects.writeFile",
        write_to(&b, "new.txt"),
    )
    .await;
    assert!(archived.is_err(), "{archived:?}");
    assert!(!Path::new(&b).join("new.txt").exists());
    for (cwd, rel) in [
        (a.as_str(), "../top-written.txt"),
        (sibling.as_str(), "x.txt"),
        (rig.path("parent").as_str(), "x.txt"),
    ] {
        let refused = call(&table, write(), "projects.writeFile", write_to(cwd, rel)).await;
        assert!(refused.is_err(), "{cwd} {rel}: {refused:?}");
    }
    assert!(!rig.dir.join("parent/top-written.txt").exists());
    assert!(!Path::new(&sibling).join("x.txt").exists());
}

/// A link inside a bound folder that leads out of it reaches nothing outside. A folder moved
/// away with a link to elsewhere in its place, or gone, authorizes nothing and is never
/// replaced by the project's root.
#[tokio::test(flavor = "current_thread")]
async fn rowless_files_vcs_guard_missing_retargeted_and_symlink_escape() {
    let rig = Rowless::new("escape");
    let (folder, outside) = (rig.path("folder"), rig.path("outside"));
    repo(Path::new(&folder), &[("hello.txt", "folder")]);
    repo(
        Path::new(&outside),
        &[("favicon.svg", SVG), ("secret.txt", "secret")],
    );
    std::fs::write(Path::new(&outside).join("pic.png"), PNG).unwrap();
    std::os::unix::fs::symlink(&outside, Path::new(&folder).join("escape")).unwrap();
    rig.launch("t1", "Bound", &folder, "hi").await;
    let (table, _deps) = table(&rig);

    let link = format!("{folder}/escape");
    assert!(review_refused(&review(&table, &link).await));
    assert!(not_found(
        &call(&table, read(), "assets.createUrl", favicon(&link)).await
    ));
    let through = call(
        &table,
        read(),
        "assets.createUrl",
        workspace_file("t1", "escape/pic.png"),
    )
    .await;
    assert!(through.is_err(), "{through:?}");
    let wrote = call(
        &table,
        write(),
        "projects.writeFile",
        json!({"cwd": folder, "relativePath": "escape/planted.txt", "contents": "w"}),
    )
    .await;
    assert!(wrote.is_err(), "{wrote:?}");
    assert!(!Path::new(&outside).join("planted.txt").exists());
    assert!(!review_refused(&review(&table, &folder).await));

    // Retargeted, then missing.
    std::fs::rename(&folder, rig.path("moved")).unwrap();
    std::os::unix::fs::symlink(&outside, &folder).unwrap();
    for case in ["retargeted", "missing"] {
        if case == "missing" {
            std::fs::remove_file(&folder).unwrap();
        }
        let layout = Layout::load(Some(&rig.engine())).await;
        let root = layout.thread_root(Some(&rig.engine()), "t1").await;
        assert!(root.is_err(), "{case}: {root:?}");
        assert!(review_refused(&review(&table, &folder).await), "{case}");
        assert!(
            not_found(&call(&table, read(), "assets.createUrl", favicon(&folder)).await),
            "{case}"
        );
        let asset = call(
            &table,
            read(),
            "assets.createUrl",
            workspace_file("t1", "pic.png"),
        )
        .await;
        assert!(asset.is_err(), "{case}: {asset:?}");
        let wrote = call(
            &table,
            write(),
            "projects.writeFile",
            json!({"cwd": folder, "relativePath": "planted.txt", "contents": "w"}),
        )
        .await;
        assert!(wrote.is_err(), "{case}: {wrote:?}");
    }
    assert!(!Path::new(&outside).join("planted.txt").exists());
    assert!(!Path::new(&rig.project).join("planted.txt").exists());
    rig.assert_no_project_made().await;
}

fn rev(cwd: &Path, name: &str) -> String {
    let out = Command::new("git")
        .args(["rev-parse", name])
        .current_dir(cwd)
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// Background refresh never pulls in a rowless bound folder, even with `defaultAutoPull` on;
/// an explicit `vcs.pull` there does.
#[tokio::test(flavor = "current_thread")]
async fn rowless_files_vcs_guard_explicit_pull_allowed_auto_pull_disabled() {
    let rig = Rowless::new("pull");
    let (origin, folder, other) = (
        rig.dir.join("origin.git"),
        rig.dir.join("folder"),
        rig.dir.join("other"),
    );
    let s = |p: &Path| p.to_str().unwrap().to_owned();
    git(
        &rig.dir,
        &["init", "-q", "--bare", "-b", "main", &s(&origin)],
    );
    git(&rig.dir, &["clone", "-q", &s(&origin), &s(&folder)]);
    std::fs::write(folder.join("a.txt"), "a\n").unwrap();
    git(&folder, &["add", "."]);
    git(&folder, &["commit", "-qm", "init"]);
    git(&folder, &["push", "-q", "origin", "main"]);
    git(&rig.dir, &["clone", "-q", &s(&origin), &s(&other)]);
    std::fs::write(other.join("b.txt"), "b\n").unwrap();
    git(&other, &["add", "."]);
    git(&other, &["commit", "-qm", "upstream"]);
    git(&other, &["push", "-q", "origin", "main"]);
    let (before, upstream) = (rev(&folder, "HEAD"), rev(&other, "HEAD"));
    rig.launch("t1", "Bound", &s(&folder), "hi").await;
    let (table, deps) = table(&rig);
    deps.environment
        .as_ref()
        .unwrap()
        .settings
        .update(
            json!({"defaultAutoPull": true, "backgroundActivity": {"schemaVersion": 1,
                   "profile": "balanced", "overrides": {}}}),
            None,
        )
        .unwrap();

    call(
        &table,
        CallContext::default(),
        "vcs.refreshStatus",
        json!({"cwd": s(&folder)}),
    )
    .await
    .unwrap();
    assert_eq!(
        rev(&folder, "refs/remotes/origin/main"),
        upstream,
        "fetched"
    );
    assert_eq!(
        rev(&folder, "HEAD"),
        before,
        "a bound folder never pulls on its own"
    );

    call(
        &table,
        CallContext::default(),
        "vcs.pull",
        json!({"cwd": s(&folder)}),
    )
    .await
    .unwrap();
    assert_eq!(rev(&folder, "HEAD"), upstream, "the explicit pull pulled");
    rig.assert_no_project_made().await;
}

fn refusal(result: Result<Value, Failure>) -> String {
    match result {
        Err(Failure::Fail(error)) => {
            assert_eq!(error["_tag"], "GitCommandError", "{error}");
            assert_eq!(error["command"], "git checkout", "{error}");
            error["detail"].as_str().unwrap().to_owned()
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// Busy rowless bound threads on a real engine: one in a monorepo package of the checkout,
/// one in its own repository nested there, one in an independent worktree. (Archiving stops
/// a run's session, so an archived thread blocks only while its run is still active; the
/// store lists such a thread, as the engine's `working_threads` test proves.) A switch in the checkout waits for the package thread only; a switch in the
/// worktree waits for the worktree thread only.
#[tokio::test(flavor = "current_thread")]
async fn rowless_files_vcs_guard_busy_nested_checkout_conflict_and_independent_worktree() {
    let rig = Rowless::new("guard");
    let root = rig.dir.join("repo");
    repo(&root, &[("src/a.txt", "a"), ("packages/app/b.txt", "b")]);
    git(&root, &["branch", "other"]);
    repo(&root.join("child"), &[("c.txt", "c")]);
    let worktree = rig.dir.join("wt");
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt",
            worktree.to_str().unwrap(),
        ],
    );
    git(&worktree, &["branch", "wt-other"]);
    let s = |p: &Path| p.to_str().unwrap().to_owned();
    let package = s(&root.join("packages/app"));
    rig.launch("t-package", "Package", &package, "hang").await;
    rig.launch("t-child", "Child", &s(&root.join("child")), "hang")
        .await;
    rig.launch("t-worktree", "Worktree", &s(&worktree), "hang")
        .await;
    let working = rig.until_working("t-package").await;
    assert_eq!(working.folder_path.as_deref(), Some(package.as_str()));
    assert_eq!(working.project_id, super::rowless_fixture_tests::ROWLESS);
    rig.until_working("t-child").await;
    rig.until_working("t-worktree").await;
    rig.assert_no_project_made().await;
    let (table, _deps) = table(&rig);

    let switch = |cwd: String, name: &str| {
        call(
            &table,
            CallContext::default(),
            "vcs.switchRef",
            json!({"cwd": cwd, "refName": name}),
        )
    };
    for cwd in [s(&root), s(&root.join("src"))] {
        assert_eq!(
            refusal(switch(cwd, "other").await),
            "'Package' is still working in this checkout. Wait for it to finish, or use a worktree for a separate branch."
        );
    }
    assert_eq!(
        conn_vcs::repo::current_branch(&root)
            .await
            .unwrap()
            .as_deref(),
        Some("main")
    );
    assert_eq!(
        refusal(switch(s(&worktree), "wt-other").await),
        "'Worktree' is still working in this checkout. Wait for it to finish, or use a worktree for a separate branch."
    );
    assert_eq!(
        conn_vcs::repo::current_branch(&worktree)
            .await
            .unwrap()
            .as_deref(),
        Some("wt")
    );
}
