//! Unpushed work against real temporary repositories. Offline: the "remote" is a bare
//! repository in the same temp folder.

use std::path::{Path, PathBuf};

#[expect(dead_code, reason = "shared fixtures; this file uses part of them")]
mod support;

use conn_vcs::work::{WorkState, unpushed_work};
use support::{Fixture, TempDir, commit_all, git, write};

#[tokio::test]
async fn a_pushed_clean_checkout_has_no_work() {
    let fx = Fixture::new("work-clean");
    let work = unpushed_work(&fx.work).await.unwrap().unwrap();
    assert_eq!(work.state, WorkState::Clean);
    assert_eq!(work.branch.as_deref(), Some("main"));
    assert!(work.has_remote && work.has_upstream);
    assert_eq!(work.unpushed.count, 0);
    assert!(work.unpushed.commits.is_empty());
    assert_eq!(work.uncommitted.files, 0);
    assert_eq!(work.stashes, 0);
    let head = git(&fx.work, &["rev-parse", "HEAD"]);
    assert_eq!(work.head_commit.as_deref(), Some(head.trim()));
}

#[tokio::test]
async fn commits_on_no_remote_changes_and_stashes_are_work() {
    let fx = Fixture::new("work-dirty");
    write(&fx.work, "a.txt", "one\n");
    let first = commit_all(&fx.work, "first unpushed");
    write(&fx.work, "a.txt", "one\ntwo\n");
    let second = commit_all(&fx.work, "second unpushed");
    // Another local branch with a commit of its own.
    git(&fx.work, &["branch", "side", "HEAD~2"]);
    git(&fx.work, &["checkout", "-q", "side"]);
    write(&fx.work, "b.txt", "b\n");
    commit_all(&fx.work, "side work");
    git(&fx.work, &["checkout", "-q", "main"]);
    // A stash, then uncommitted and untracked changes.
    write(&fx.work, "README.md", "# stashed\n");
    git(&fx.work, &["stash", "-q"]);
    write(&fx.work, "src/lib.rs", "pub fn one() -> u32 {\n    2\n}\n");
    write(&fx.work, "new.txt", "new\n");

    let work = unpushed_work(&fx.work).await.unwrap().unwrap();
    assert_eq!(work.state, WorkState::Dirty);
    assert_eq!(work.unpushed.head, 2);
    assert_eq!(work.unpushed.count, 3, "main's two and side's one");
    assert_eq!(work.ahead_of_upstream, 2);
    let shas: Vec<&str> = work
        .unpushed
        .commits
        .iter()
        .map(|c| c.sha.as_str())
        .collect();
    assert_eq!(shas, [second.as_str(), first.as_str()], "newest first");
    assert_eq!(work.unpushed.commits[0].subject, "second unpushed");
    let mut branches: Vec<(String, u64)> = work
        .unpushed
        .branches
        .iter()
        .map(|b| (b.name.clone(), b.count))
        .collect();
    branches.sort();
    assert_eq!(branches, [("main".into(), 2), ("side".into(), 1)]);
    assert_eq!(work.uncommitted.files, 2);
    assert!(work.uncommitted.paths.contains(&"src/lib.rs".to_owned()));
    assert!(work.uncommitted.paths.contains(&"new.txt".to_owned()));
    assert!(work.uncommitted.insertions >= 1 && work.uncommitted.deletions >= 1);
    assert_eq!(work.stashes, 1);

    // Once pushed, the commits are on a remote branch and stop counting.
    git(&fx.work, &["push", "-q", "origin", "main", "side"]);
    let work = unpushed_work(&fx.work).await.unwrap().unwrap();
    assert_eq!(work.unpushed.count, 0);
    assert!(work.unpushed.branches.is_empty());
}

/// Orbit asks an agent to commit files by name, so a new folder never stands for the files in it.
#[tokio::test]
async fn each_untracked_file_of_a_new_folder_is_named() {
    let fx = Fixture::new("work-untracked");
    write(&fx.work, "public/page.html", "<p>page</p>\n");
    write(&fx.work, "public/local.txt", "unrelated\n");
    write(&fx.work, "public/a b/\u{fc}.txt", "x\n");
    let work = unpushed_work(&fx.work).await.unwrap().unwrap();
    assert_eq!(work.uncommitted.files, 3);
    assert_eq!(
        work.uncommitted.paths,
        [
            "public/a b/\u{fc}.txt",
            "public/local.txt",
            "public/page.html"
        ]
    );
    // The status of the apps still groups them.
    let status = conn_vcs::status::local_status(&fx.work).await.unwrap();
    let shown: Vec<&str> = status
        .working_tree
        .files
        .iter()
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(shown, ["public/"]);

    // Past the limit the list is cut and says so. Another repository stays one folder.
    for n in 0..100 {
        write(&fx.work, &format!("many/{n}.txt"), "x\n");
    }
    let work = unpushed_work(&fx.work).await.unwrap().unwrap();
    assert_eq!(
        (work.uncommitted.files, work.uncommitted.paths.len()),
        (103, 100)
    );
    assert!(work.uncommitted.truncated);
    let nested = fx.work.join("a-nested");
    std::fs::create_dir(&nested).unwrap();
    git(&nested, &["init", "-q"]);
    write(&nested, "inner.txt", "x\n");
    let work = unpushed_work(&fx.work).await.unwrap().unwrap();
    assert!(work.uncommitted.paths.contains(&"a-nested/".to_owned()));
}

/// Linux file names are bytes. Two that are not UTF-8 would read as one invented name, so the
/// work is an error, which names neither, instead of a list that looks complete.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_file_name_that_is_not_utf8_is_never_replaced() {
    use std::os::unix::ffi::OsStrExt;
    let fx = Fixture::new("work-bytes");
    write(&fx.work, "public/page.html", "<p>page</p>\n");
    assert!(unpushed_work(&fx.work).await.is_ok());
    let odd = |bytes: &'static [u8]| {
        let path = fx
            .work
            .join("public")
            .join(std::ffi::OsStr::from_bytes(bytes));
        std::fs::write(path, "x\n").unwrap();
    };
    odd(b"odd-\xfe");
    odd(b"odd-\xff");
    let error = unpushed_work(&fx.work).await.unwrap_err().to_string();
    assert!(
        error.contains("not UTF-8") && !error.contains("odd-"),
        "{error}"
    );
    // A tracked one counts the same once it changes. Unchanged, it is no work.
    git(&fx.work, &["add", "-A"]);
    commit_all(&fx.work, "odd names");
    assert_eq!(
        unpushed_work(&fx.work)
            .await
            .unwrap()
            .unwrap()
            .uncommitted
            .files,
        0
    );
    odd(b"odd-\xff\xff");
    assert!(unpushed_work(&fx.work).await.is_err());
    // The status of the apps still shows what it can.
    assert!(conn_vcs::status::local_status(&fx.work).await.is_ok());
}

/// A merge stopped at a conflict: Git has unmerged entries, which staging would mark resolved.
#[tokio::test]
async fn an_unresolved_merge_is_conflicted_until_it_is_resolved() {
    let fx = Fixture::new("work-conflict");
    write(&fx.work, "cart.rs", "base\n");
    commit_all(&fx.work, "base");
    git(&fx.work, &["checkout", "-q", "-b", "side"]);
    write(&fx.work, "cart.rs", "side\n");
    commit_all(&fx.work, "side");
    git(&fx.work, &["checkout", "-q", "main"]);
    write(&fx.work, "cart.rs", "main\n");
    commit_all(&fx.work, "main");
    let merge = std::process::Command::new("git")
        .args(["merge", "side"])
        .current_dir(&fx.work)
        .output()
        .unwrap();
    assert!(!merge.status.success(), "the merge conflicts");

    let work = unpushed_work(&fx.work).await.unwrap().unwrap();
    assert_eq!(work.state, WorkState::Conflicted);
    assert_eq!(serde_json::to_value(work.state).unwrap(), "conflicted");
    assert!(work.uncommitted.exact);
    assert_eq!(work.branch.as_deref(), Some("main"));
    assert_eq!(work.uncommitted.paths, ["cart.rs"]);

    // Resolved and staged, it is ordinary work, and committed it is none.
    write(&fx.work, "cart.rs", "both\n");
    git(&fx.work, &["add", "cart.rs"]);
    let work = unpushed_work(&fx.work).await.unwrap().unwrap();
    assert_eq!(work.state, WorkState::Dirty);
    assert!(work.uncommitted.exact);
    git(&fx.work, &["commit", "-q", "--no-edit"]);
    let work = unpushed_work(&fx.work).await.unwrap().unwrap();
    assert_eq!(work.uncommitted.files, 0);
}

/// What Orbit's check of a delivery sees (`crates/git`, `ReadInput::verification`, and
/// `STATUS_BODY` of the macOS check): the paths of the same Git call, sorted.
fn verified(repo: &Path) -> Vec<String> {
    let out = git(
        repo,
        &[
            "-c",
            "core.excludesFile=/dev/null",
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
            "--no-renames",
        ],
    );
    let mut paths: Vec<String> = out
        .split('\0')
        .filter(|record| !record.is_empty() && !record.starts_with('#'))
        .map(|record| {
            let fields = if record.starts_with('?') { 1 } else { 8 };
            record
                .splitn(fields + 1, ' ')
                .nth(fields)
                .expect("a status record names a path")
                .to_owned()
        })
        .collect();
    paths.sort();
    paths
}

/// A file only an excludes file outside the project hides is work: the check would count it. The
/// project's own rules still hide what they name.
#[tokio::test]
async fn only_the_projects_own_ignore_rules_hide_a_file() {
    let fx = Fixture::new("work-excludes");
    write(&fx.work, ".gitignore", "build/\n");
    write(&fx.work, "old.rs", "old\n");
    commit_all(&fx.work, "ignore build");
    let excludes = fx.root.path().join("excludes");
    std::fs::write(&excludes, "*.local\n").unwrap();
    git(
        &fx.work,
        &["config", "core.excludesFile", excludes.to_str().unwrap()],
    );
    write(&fx.work, "build/out.o", "x\n");
    write(&fx.work, ".git/info/exclude", "mine.txt\n");
    write(&fx.work, "mine.txt", "x\n");
    let work = unpushed_work(&fx.work).await.unwrap().unwrap();
    assert_eq!(work.uncommitted.files, 0, "{:?}", work.uncommitted.paths);
    assert_eq!(verified(&fx.work), Vec::<String>::new());

    write(&fx.work, "public/page.local", "new\n");
    git(&fx.work, &["mv", "old.rs", "moved.rs"]);
    let work = unpushed_work(&fx.work).await.unwrap().unwrap();
    assert_eq!(work.state, WorkState::Dirty);
    assert!(work.uncommitted.exact);
    assert_eq!(
        work.uncommitted.paths,
        ["moved.rs", "old.rs", "public/page.local"]
    );
    assert_eq!(verified(&fx.work), work.uncommitted.paths);
}

/// A project with an initialized submodule at `libs/dep`, everything committed and pushed.
fn with_submodule(label: &str) -> (Fixture, PathBuf) {
    let fx = Fixture::new(label);
    let dep = fx.root.path().join("dep");
    std::fs::create_dir_all(&dep).expect("the dependency's folder");
    git(&dep, &["init", "-q", "-b", "main"]);
    write(&dep, "lib.txt", "lib\n");
    commit_all(&dep, "lib");
    git(
        &fx.work,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            dep.to_str().expect("a UTF-8 path"),
            "libs/dep",
        ],
    );
    commit_all(&fx.work, "add the dependency");
    let checkout = fx.work.join("libs/dep");
    (fx, checkout)
}

/// Work inside a submodule shows although neither the project's HEAD nor its gitlink moved. It is
/// named as a folder, as no commit of the project can hold it.
#[tokio::test]
async fn work_inside_a_submodule_is_work_of_the_checkout() {
    let (fx, dep) = with_submodule("work-submodule");
    let clean = unpushed_work(&fx.work).await.unwrap().unwrap();
    assert_eq!((clean.uncommitted.files, clean.stashes), (0, 0));
    assert_eq!(verified(&fx.work), Vec::<String>::new());

    for (file, text) in [("lib.txt", "changed\n"), ("notes.txt", "untracked\n")] {
        write(&dep, file, text);
        let work = unpushed_work(&fx.work).await.unwrap().unwrap();
        assert_eq!(work.state, WorkState::Dirty, "{file}");
        assert_eq!(work.head_commit, clean.head_commit);
        assert_eq!(work.uncommitted.paths, ["libs/dep/"], "{file}");
        assert_eq!(work.uncommitted.files, 1);
        // The check counts the same submodule.
        assert_eq!(verified(&fx.work), ["libs/dep"], "{file}");
        git(&dep, &["checkout", "-q", "."]);
        git(&dep, &["clean", "-qfd"]);
    }
    // A stash inside it is no change of the checkout, and still only there.
    write(&dep, "lib.txt", "stashed\n");
    git(
        &dep,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "stash",
            "-q",
        ],
    );
    let work = unpushed_work(&fx.work).await.unwrap().unwrap();
    assert_eq!((work.uncommitted.files, work.stashes), (0, 1));
    // A submodule nobody checked out has no content to lose.
    git(&fx.work, &["submodule", "deinit", "-q", "-f", "libs/dep"]);
    let work = unpushed_work(&fx.work).await.unwrap().unwrap();
    assert_eq!((work.uncommitted.files, work.stashes), (0, 0));
}

#[tokio::test]
async fn a_repository_without_a_remote_counts_every_commit() {
    let dir = TempDir::new("work-local");
    git(dir.path(), &["init", "-q", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "test"]);
    git(dir.path(), &["config", "user.email", "test@example.com"]);
    write(dir.path(), "a.txt", "a\n");
    commit_all(dir.path(), "only");
    let work = unpushed_work(dir.path()).await.unwrap().unwrap();
    assert!(!work.has_remote && !work.has_upstream);
    assert_eq!(work.unpushed.count, 1);
    assert_eq!(work.state, WorkState::Dirty);
}

#[tokio::test]
async fn an_empty_repository_and_a_plain_folder() {
    let dir = TempDir::new("work-empty");
    git(dir.path(), &["init", "-q", "-b", "main"]);
    let work = unpushed_work(dir.path()).await.unwrap().unwrap();
    assert_eq!(work.head_commit, None);
    assert_eq!(work.state, WorkState::Clean);
    let plain = TempDir::new("work-plain");
    assert!(unpushed_work(plain.path()).await.unwrap().is_none());
}
