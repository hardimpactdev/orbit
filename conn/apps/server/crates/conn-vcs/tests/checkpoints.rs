//! Turn checkpoints on scratch repositories: capture, diff, authored paths, restore, delete.

#![expect(
    clippy::unwrap_used,
    reason = "test helpers: a failure should fail the test"
)]

use std::path::{Path, PathBuf};

use conn_vcs::{
    checkpoint::{self, Captured, DiffFormat, DiffRequest, TRUNCATED_MARKER, checkpoint_ref},
    former_names, repo,
};

/// A temp folder, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "conn-vcs-checkpoint-{label}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(std::fs::canonicalize(&dir).unwrap())
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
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
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn write(dir: &Path, path: &str, text: &str) {
    let file = dir.join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

fn commit_all(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-qm", message]);
}

fn repo(label: &str) -> TempDir {
    let dir = TempDir::new(label);
    git(dir.path(), &["init", "-q", "-b", "main"]);
    write(dir.path(), "a.txt", "one\n");
    commit_all(dir.path(), "init");
    dir
}

fn read(dir: &TempDir, path: &str) -> Option<String> {
    std::fs::read_to_string(dir.path().join(path)).ok()
}

async fn patch(dir: &TempDir, from: &str, to: &str) -> String {
    let bytes = checkpoint::diff(DiffRequest {
        cwd: dir.path(),
        from_ref: from,
        to_ref: to,
        ignore_whitespace: false,
        format: DiffFormat::Patch,
        max_output_bytes: checkpoint::DIFF_MAX_OUTPUT_BYTES,
        file_paths: None,
    })
    .await
    .unwrap();
    String::from_utf8(bytes).unwrap()
}

#[test]
fn refs_match_the_upstream_server() {
    // Computed with Node: sha256 hex, first 32 digits, base64url (CheckpointService.ts).
    assert_eq!(
        checkpoint_ref("checkpoint-scope:thread:thread%3Aabc:name:root", 3),
        "refs/conn/orchestration-v2/checkpoints/YjQ1ZmVhYmQ0YWEzZjA4Mzk3YzljMTFkYmVmYmU5Mjg/ordinal/3",
        "ref name"
    );
}

#[tokio::test]
async fn capture_keeps_the_user_index_and_records_untracked_files() {
    let dir = repo("capture");
    let (r0, r1) = (checkpoint_ref("s", 0), checkpoint_ref("s", 1));
    git(dir.path(), &["add", "a.txt"]);
    write(dir.path(), "staged.txt", "staged\n");
    git(dir.path(), &["add", "staged.txt"]);
    let index_before = git(dir.path(), &["ls-files", "--stage"]);

    assert_eq!(
        checkpoint::capture(dir.path(), &r0).await.unwrap(),
        Captured::Ready,
        "baseline"
    );
    write(dir.path(), "a.txt", "one\ntwo\n");
    write(dir.path(), "new/b.txt", "bee\n");
    assert_eq!(
        checkpoint::capture(dir.path(), &r1).await.unwrap(),
        Captured::Ready,
        "after the turn"
    );

    assert_eq!(
        git(dir.path(), &["ls-files", "--stage"]),
        index_before,
        "the user's index is untouched"
    );
    assert!(
        git(dir.path(), &["status", "--porcelain"]).contains("?? new/"),
        "the working tree is untouched"
    );
    let head = git(dir.path(), &["rev-parse", "HEAD"]);
    let commit = git(dir.path(), &["cat-file", "-p", &r1]);
    assert!(
        commit.contains(&format!("parent {}", head.trim())),
        "HEAD is the first parent: {commit}"
    );
    assert!(commit.contains("author Conn <conn@localhost>"), "{commit}");
    assert!(
        commit.ends_with(&format!("conn checkpoint ref={r1}\n")),
        "{commit}"
    );
    let common = git(dir.path(), &["rev-parse", "--git-common-dir"]);
    let leftovers: Vec<_> = std::fs::read_dir(dir.path().join(common.trim()))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("conn-checkpoint-index-")
        })
        .collect();
    assert!(leftovers.is_empty(), "the scratch index is removed");

    let diff = patch(&dir, &r0, &r1).await;
    assert!(diff.contains("diff --git a/a.txt b/a.txt"), "{diff}");
    assert!(diff.contains("+two"), "{diff}");
    assert!(
        diff.contains("b/new/b.txt"),
        "untracked files are in the checkpoint: {diff}"
    );
    assert!(
        !diff.contains("staged.txt"),
        "staged.txt is in both: {diff}"
    );

    let numstat = checkpoint::diff(DiffRequest {
        cwd: dir.path(),
        from_ref: &r0,
        to_ref: &r1,
        ignore_whitespace: false,
        format: DiffFormat::Numstat,
        max_output_bytes: checkpoint::DIFF_MAX_OUTPUT_BYTES,
        file_paths: None,
    })
    .await
    .unwrap();
    let files: Vec<_> = checkpoint::parse_numstat(&numstat)
        .into_iter()
        .map(|f| (f.path, f.additions, f.deletions))
        .collect();
    assert_eq!(
        files,
        [("a.txt".to_owned(), 1, 0), ("new/b.txt".to_owned(), 1, 0)],
        "numstat"
    );
    assert_eq!(
        checkpoint::authored_paths(dir.path(), &r0, &r1)
            .await
            .unwrap(),
        None,
        "HEAD did not move"
    );
}

#[tokio::test]
async fn an_unchanged_tree_gives_an_empty_diff_and_ignored_files_stay_out() {
    let dir = repo("unchanged");
    write(dir.path(), ".gitignore", "target/\n");
    commit_all(dir.path(), "ignore");
    let (r0, r1) = (checkpoint_ref("s", 0), checkpoint_ref("s", 1));
    checkpoint::capture(dir.path(), &r0).await.unwrap();
    write(dir.path(), "target/big.bin", "ignored\n");
    checkpoint::capture(dir.path(), &r1).await.unwrap();
    let tree = |r: &str| git(dir.path(), &["rev-parse", &format!("{r}^{{tree}}")]);
    assert_eq!(tree(&r0), tree(&r1), "same tree");
    assert_eq!(patch(&dir, &r0, &r1).await, "", "empty diff");
}

/// Upstream's "GitVcsDriver fails repository probes when git cannot read the repository config":
/// a broken repository is an error, even when a path in Git's message holds the words
/// "not a git repository".
#[tokio::test]
async fn a_repository_git_cannot_read_is_an_error_not_a_folder_without_git() {
    let root = TempDir::new("bad-config");
    let include_dir = root.path().join("not a git repository");
    std::fs::create_dir_all(&include_dir).unwrap();
    std::fs::write(include_dir.join("included"), "invalid config\n").unwrap();
    let included = format!(
        "[include]\n\tpath = {}\n",
        include_dir.join("included").display()
    );
    for (name, config) in [
        ("direct", "invalid config\n"),
        ("included", included.as_str()),
    ] {
        let cwd = root.path().join(name);
        std::fs::create_dir_all(&cwd).unwrap();
        git(&cwd, &["init", "-q"]);
        std::fs::write(cwd.join(".git/config"), config).unwrap();
        assert!(
            checkpoint::is_repository(&cwd).await.is_err(),
            "a bad {name} config is a failure, not an absent repository"
        );
        assert!(
            !repo::is_plain_folder(&cwd).await,
            "{name} keeps its worktree"
        );
    }
}

/// `isNonGitProject` for a scheduled task: only a plain folder runs in place. Git calls an
/// unreadable `.git` "not a git repository", but the folder still holds a repository.
#[cfg(unix)]
#[tokio::test]
async fn only_a_plain_folder_counts_as_no_repository() {
    use std::os::unix::fs::PermissionsExt;

    let plain = TempDir::new("plain");
    assert!(repo::is_plain_folder(plain.path()).await, "a plain folder");
    let nested = plain.path().join("a/b");
    std::fs::create_dir_all(&nested).unwrap();
    assert!(
        repo::is_plain_folder(&nested).await,
        "a folder in a plain folder"
    );

    // A dangling `.git` link: Git reads no repository, on every runner.
    let dangling = TempDir::new("dangling-git");
    std::os::unix::fs::symlink(
        dangling.path().join("missing"),
        dangling.path().join(".git"),
    )
    .unwrap();
    assert!(
        !checkpoint::is_repository(dangling.path()).await.unwrap(),
        "Git reads a dangling .git as no repository"
    );
    assert!(
        !repo::is_plain_folder(dangling.path()).await,
        "a dangling .git keeps its worktree"
    );

    let unreadable = TempDir::new("unreadable-git");
    git(unreadable.path(), &["init", "-q"]);
    let metadata = unreadable.path().join(".git");
    std::fs::set_permissions(&metadata, std::fs::Permissions::from_mode(0o000)).unwrap();
    // A privileged runner (root on Linux CI) reads it anyway; only a denial tests Git's view.
    let denied = std::fs::read_dir(&metadata).is_err();
    let in_repository = !checkpoint::is_repository(unreadable.path())
        .await
        .unwrap_or(true);
    let plain_folder = repo::is_plain_folder(unreadable.path()).await;
    std::fs::set_permissions(&metadata, std::fs::Permissions::from_mode(0o755)).unwrap();
    if denied {
        assert!(
            in_repository,
            "Git reads an unreadable .git as no repository"
        );
    }
    assert!(!plain_folder, "an unreadable .git keeps its worktree");
}

#[tokio::test]
async fn an_unborn_branch_and_a_folder_without_git() {
    let dir = TempDir::new("unborn");
    assert!(
        !checkpoint::is_repository(dir.path()).await.unwrap(),
        "no repository"
    );
    git(dir.path(), &["init", "-q", "-b", "main"]);
    assert!(
        checkpoint::is_repository(dir.path()).await.unwrap(),
        "a repository"
    );
    write(dir.path(), "x.txt", "x\n");
    let r = checkpoint_ref("s", 0);
    assert_eq!(
        checkpoint::capture(dir.path(), &r).await.unwrap(),
        Captured::Ready,
        "unborn"
    );
    let commit = git(dir.path(), &["cat-file", "-p", &r]);
    assert!(
        !commit.contains("parent "),
        "no parent on an unborn branch: {commit}"
    );
    assert!(
        checkpoint::has_ref(dir.path(), &r).await.unwrap(),
        "ref exists"
    );
    assert!(
        !checkpoint::has_ref(dir.path(), &checkpoint_ref("s", 9))
            .await
            .unwrap(),
        "absent ref"
    );
}

#[tokio::test]
async fn restore_puts_files_back_and_removes_new_ones() {
    let dir = repo("restore");
    write(dir.path(), "keep.txt", "untracked but old\n");
    let r0 = checkpoint_ref("s", 0);
    checkpoint::capture(dir.path(), &r0).await.unwrap();
    write(dir.path(), "a.txt", "changed\n");
    std::fs::remove_file(dir.path().join("keep.txt")).unwrap();
    write(dir.path(), "made/by/turn.txt", "new\n");
    write(dir.path(), ".gitignore", "hidden.txt\n");
    write(dir.path(), "hidden.txt", "hidden by the new ignore file\n");

    assert!(
        checkpoint::restore(dir.path(), &r0).await.unwrap(),
        "restored"
    );
    assert_eq!(
        read(&dir, "a.txt").as_deref(),
        Some("one\n"),
        "tracked file back"
    );
    assert_eq!(
        read(&dir, "keep.txt").as_deref(),
        Some("untracked but old\n"),
        "file back"
    );
    assert!(!dir.path().join("made").exists(), "new folder removed");
    assert!(
        !dir.path().join(".gitignore").exists(),
        "new ignore file removed"
    );
    assert!(
        !dir.path().join("hidden.txt").exists(),
        "what it hid is removed too"
    );
    assert_eq!(
        git(dir.path(), &["status", "--porcelain"]),
        "?? keep.txt\n",
        "index reset to HEAD"
    );
    assert!(
        !checkpoint::restore(dir.path(), &checkpoint_ref("s", 7))
            .await
            .unwrap(),
        "a missing ref restores nothing"
    );
}

#[tokio::test]
async fn authored_paths_leave_out_a_pulled_commit() {
    let root = TempDir::new("authored");
    let origin = root.path().join("origin");
    std::fs::create_dir_all(&origin).unwrap();
    git(&origin, &["init", "-q", "-b", "main"]);
    write(&origin, "base.txt", "base\n");
    commit_all(&origin, "base");
    git(root.path(), &["clone", "-q", "origin", "work"]);
    let work = root.path().join("work");
    let (r0, r1) = (checkpoint_ref("s", 0), checkpoint_ref("s", 1));
    checkpoint::capture(&work, &r0).await.unwrap();
    // A second passes so the checkpoint's commit time is before the fetch.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write(&origin, "upstream.txt", "theirs\n");
    commit_all(&origin, "upstream");
    git(&work, &["pull", "-q", "--ff-only"]);
    write(&work, "mine.txt", "mine\n");
    checkpoint::capture(&work, &r1).await.unwrap();

    let authored = checkpoint::authored_paths(&work, &r0, &r1)
        .await
        .unwrap()
        .expect("HEAD moved");
    assert!(authored.contains("mine.txt"), "{authored:?}");
    assert!(
        !authored.contains("upstream.txt"),
        "the pull is an import: {authored:?}"
    );
}

#[tokio::test]
async fn a_patch_over_the_limit_is_cut() {
    let dir = repo("limit");
    let (r0, r1) = (checkpoint_ref("s", 0), checkpoint_ref("s", 1));
    checkpoint::capture(dir.path(), &r0).await.unwrap();
    write(dir.path(), "big.txt", &"line\n".repeat(1000));
    checkpoint::capture(dir.path(), &r1).await.unwrap();
    let cut = checkpoint::diff(DiffRequest {
        cwd: dir.path(),
        from_ref: &r0,
        to_ref: &r1,
        ignore_whitespace: false,
        format: DiffFormat::Patch,
        max_output_bytes: 100,
        file_paths: None,
    })
    .await
    .unwrap();
    assert_eq!(cut.len(), 100, "kept the first 100 bytes");
    assert_eq!(TRUNCATED_MARKER, "\n\n[truncated]", "marker");
    checkpoint::delete_refs(dir.path(), &[r1.clone(), checkpoint_ref("s", 5)])
        .await
        .unwrap();
    assert!(
        !checkpoint::has_ref(dir.path(), &r1).await.unwrap(),
        "deleted"
    );
}

/// A repository an older server used: its checkpoint refs and branch config take Conn's names
/// with their values, from a worktree too, and a name Conn already wrote is kept.
#[tokio::test]
async fn an_older_servers_refs_and_branch_config_are_renamed() {
    let dir = TempDir::new("former-names");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    write(&repo, "a.txt", "one\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "one"]);
    let first = git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "two"]);
    let second = git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();
    let worktree = dir.path().join("wt");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "t3/abc",
            worktree.to_str().unwrap(),
        ],
    );

    let current = checkpoint_ref("scope", 1);
    let former = current.replace("refs/conn/", "refs/t3/");
    let kept = checkpoint_ref("scope", 2);
    git(&repo, &["update-ref", &former, &first]);
    git(
        &repo,
        &[
            "update-ref",
            &kept.replace("refs/conn/", "refs/t3/"),
            &first,
        ],
    );
    git(&repo, &["update-ref", &kept, &second]);
    git(&repo, &["update-ref", "refs/t3code/pre-refresh", &first]);
    git(&repo, &["config", "branch.t3/abc.t3-merge-base", "main"]);
    git(&repo, &["config", "branch.t3/abc.t3-pull-request", "7"]);
    git(&repo, &["config", "branch.t3/abc.conn-pull-request", "8"]);

    for _ in 0..2 {
        former_names::rename(&worktree).await.unwrap();
        let read = |name: &str| git(&repo, &["rev-parse", name]).trim().to_owned();
        assert_eq!(read(&current), first);
        assert_eq!(read(&kept), second);
        assert_eq!(read("refs/conn/pre-refresh"), first);
        assert_eq!(git(&repo, &["for-each-ref", "refs/t3", "refs/t3code"]), "");
        let config = git(&repo, &["config", "--local", "--get-regexp", "^branch[.]"]);
        assert_eq!(
            config.lines().collect::<std::collections::BTreeSet<_>>(),
            [
                "branch.t3/abc.conn-merge-base main",
                "branch.t3/abc.conn-pull-request 8"
            ]
            .into()
        );
    }
    assert_eq!(
        former_names::repository(&worktree).await.unwrap(),
        former_names::repository(&repo).await.unwrap()
    );
    assert_eq!(
        former_names::repository(&dir.path().join("gone"))
            .await
            .unwrap(),
        None
    );
}

/// Only the names the older server made are Conn's to change, and never onto a taken one.
#[tokio::test]
async fn only_an_older_servers_own_branches_are_renamed() {
    let dir = TempDir::new("former-branches");
    let repo = dir.path();
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
    for name in [
        "t3/0a1b2c3d",
        "t3/notes",
        "t3/ffffffff",
        "conn/ffffffff",
        "t3code/pr-7/Fix",
        "t3code/docs",
        "t3code-pr-8-fix",
        "t3code-pr-x-fix",
    ] {
        git(repo, &["branch", name]);
    }
    let renames = former_names::branches(repo).await.unwrap();
    let pairs: Vec<_> = renames
        .iter()
        .map(|(name, renamed)| (name.as_str(), renamed.as_str()))
        .collect();
    assert_eq!(
        pairs,
        [
            ("t3/0a1b2c3d", "conn/0a1b2c3d"),
            ("t3code-pr-8-fix", "conn-pr-8-fix"),
            ("t3code/pr-7/Fix", "conn/pr-7/fix"),
        ]
    );
}

/// What other branches record of a renamed one follows it, a remote's branch of the same name does
/// not, and a rename Git refuses leaves everything as it was.
#[tokio::test]
async fn config_that_names_a_renamed_branch_follows_it_and_remote_bases_stay() {
    let dir = TempDir::new("former-references");
    let repo = dir.path();
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
    let (name, renamed) = ("t3/0a1b2c3d", "conn/0a1b2c3d");
    for branch in [name, "local", "tracking", "remote", "conn/taken"] {
        git(repo, &["branch", branch]);
    }
    git(
        repo,
        &["remote", "add", "origin", "https://example.com/x.git"],
    );
    git(
        repo,
        &["update-ref", "refs/remotes/origin/t3/0a1b2c3d", "HEAD"],
    );
    git(repo, &["config", "branch.local.conn-merge-base", name]);
    git(
        repo,
        &[
            "branch",
            "-q",
            &format!("--set-upstream-to={name}"),
            "tracking",
        ],
    );
    git(repo, &["config", "branch.remote.conn-merge-base", name]);
    let remote_ref = "refs/remotes/origin/t3/0a1b2c3d";
    git(
        repo,
        &["config", "branch.remote.conn-merge-base-ref", remote_ref],
    );
    let read = |key: &str| git(repo, &["config", key]).trim().to_owned();

    assert!(
        former_names::rename_branch(repo, name, "conn/taken")
            .await
            .is_err()
    );
    assert_eq!(read("branch.local.conn-merge-base"), name);
    assert_eq!(read("branch.tracking.merge"), format!("refs/heads/{name}"));

    former_names::rename_branch(repo, name, renamed)
        .await
        .unwrap();
    assert_eq!(read("branch.local.conn-merge-base"), renamed);
    assert_eq!(
        read("branch.tracking.merge"),
        format!("refs/heads/{renamed}")
    );
    assert_eq!(read("branch.remote.conn-merge-base"), name);
    assert_eq!(read("branch.remote.conn-merge-base-ref"), remote_ref);
    // It was pushed under its own name, which the remote keeps.
    assert_eq!(read(&format!("branch.{renamed}.remote")), "origin");
    assert_eq!(
        read(&format!("branch.{renamed}.merge")),
        format!("refs/heads/{name}")
    );
}

#[test]
fn a_revision_follows_only_the_branch_it_names() {
    let renamed = |text| former_names::renamed_revision(text, "t3/0a1b2c3d", "conn/0a1b2c3d");
    for (text, now) in [
        ("t3/0a1b2c3d", "conn/0a1b2c3d"),
        ("refs/heads/t3/0a1b2c3d", "refs/heads/conn/0a1b2c3d"),
        ("t3/0a1b2c3d~2", "conn/0a1b2c3d~2"),
        ("t3/0a1b2c3d^{commit}", "conn/0a1b2c3d^{commit}"),
    ] {
        assert_eq!(renamed(text).as_deref(), Some(now));
    }
    for other in [
        "origin/t3/0a1b2c3d",
        "refs/remotes/origin/t3/0a1b2c3d",
        "t3/0a1b2c3d-2",
        "main",
    ] {
        assert_eq!(renamed(other), None, "{other}");
    }
}
