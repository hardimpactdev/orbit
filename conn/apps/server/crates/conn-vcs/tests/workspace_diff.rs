//! The live net diff of a checkout against a commit, on scratch repositories.

#![expect(
    clippy::unwrap_used,
    reason = "test helpers: a failure should fail the test"
)]

#[expect(dead_code, reason = "shared helpers: this file needs a few of them")]
mod support;

use std::path::Path;

use conn_vcs::workspace_diff::{changed_files, is_object_id};
use support::{TempDir, commit_all, git, write};

/// A repository with one commit of `a.txt` (four lines) and `.gitignore`, and that commit.
fn repo(label: &str) -> (TempDir, String) {
    let dir = TempDir::new(label);
    git(dir.path(), &["init", "-q", "-b", "main"]);
    write(dir.path(), "a.txt", "1\n2\n3\n4\n");
    write(dir.path(), ".gitignore", "ignored/\n*.log\n");
    let base = commit_all(dir.path(), "init");
    (dir, base)
}

/// Every changed file with its added and removed lines.
async fn changes(cwd: &Path, base: &str) -> Vec<(String, u64, u64)> {
    changed_files(cwd, base)
        .await
        .unwrap()
        .expect("a known base")
        .into_iter()
        .map(|file| (file.path, file.additions, file.deletions))
        .collect()
}

fn change(path: &str, additions: u64, deletions: u64) -> (String, u64, u64) {
    (path.to_owned(), additions, deletions)
}

#[tokio::test]
async fn each_file_counts_its_net_change_once() {
    let (dir, base) = repo("workspace-net");
    let root = dir.path();
    assert_eq!(changes(root, &base).await, []);

    // One file changed in a commit, in the index and on disk: 1 -> A, 2 -> B, 3 -> C.
    write(root, "a.txt", "A\n2\n3\n4\n");
    write(root, "committed.txt", "new\n");
    commit_all(root, "work");
    write(root, "a.txt", "A\nB\n3\n4\n");
    git(root, &["add", "a.txt"]);
    write(root, "a.txt", "A\nB\nC\n4\n");
    // Untracked: a file without a last newline, one in a new folder, a binary one, ignored ones.
    write(root, "new.txt", "x\ny");
    write(root, "deep/er/n.txt", "n\n");
    std::fs::write(root.join("blob.bin"), [0u8, 1, 2, b'\n', 0]).unwrap();
    write(root, "ignored/no.txt", "no\n");
    write(root, "no.log", "no\n");
    let status = git(root, &["status", "--porcelain=v2"]);
    let index = std::fs::read(root.join(".git/index")).unwrap();

    let want = [
        change("a.txt", 3, 3),
        change("blob.bin", 0, 0),
        change("committed.txt", 1, 0),
        change("deep/er/n.txt", 1, 0),
        change("new.txt", 2, 0),
    ];
    assert_eq!(changes(root, &base).await, want);
    // The whole checkout, also from a folder inside it.
    assert_eq!(changes(&root.join("deep"), &base).await, want);
    assert_eq!(std::fs::read(root.join(".git/index")).unwrap(), index);
    assert_eq!(git(root, &["status", "--porcelain=v2"]), status);

    // Every edit undone, one step at a time: the staged one stays staged and cancels out.
    write(root, "a.txt", "1\n2\n3\n4\n");
    std::fs::remove_file(root.join("committed.txt")).unwrap();
    std::fs::remove_file(root.join("new.txt")).unwrap();
    std::fs::remove_file(root.join("blob.bin")).unwrap();
    std::fs::remove_dir_all(root.join("deep")).unwrap();
    assert!(!git(root, &["diff", "--cached", "--name-only"]).is_empty());
    assert_eq!(changes(root, &base).await, []);
}

/// A tracked file taken out of the index is both deleted and untracked for Git: it is one file.
#[tokio::test]
async fn a_file_taken_out_of_the_index_is_one_change() {
    let (dir, base) = repo("workspace-uncached");
    git(dir.path(), &["rm", "-q", "--cached", "a.txt"]);
    assert_eq!(changes(dir.path(), &base).await, []);
    write(dir.path(), "a.txt", "1\n2\n3\n4\n5\n");
    assert_eq!(changes(dir.path(), &base).await, [change("a.txt", 1, 0)]);
}

#[tokio::test]
async fn a_conflicted_file_and_a_nested_repository_count_once_and_not_at_all() {
    let (dir, base) = repo("workspace-conflict");
    let root = dir.path();
    git(root, &["checkout", "-q", "-b", "side"]);
    write(root, "a.txt", "side\n2\n3\n4\n");
    commit_all(root, "side");
    git(root, &["checkout", "-q", "main"]);
    write(root, "a.txt", "main\n2\n3\n4\n");
    commit_all(root, "main");
    let merge = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["merge", "-q", "side"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(!merge.status.success());
    assert_eq!(git(root, &["status", "--porcelain"]), "UU a.txt\n");
    write(root, "nested/n.txt", "n\n");
    git(&root.join("nested"), &["init", "-q"]);
    write(root, "new.txt", "x\n");
    // `<<<<<<<`, `main`, `=======`, `side` and `>>>>>>>` in place of `1`.
    assert_eq!(
        changes(root, &base).await,
        [change("a.txt", 5, 1), change("new.txt", 1, 0)]
    );
}

#[tokio::test]
async fn an_unusable_base_is_never_an_empty_diff() {
    let (dir, base) = repo("workspace-base");
    write(dir.path(), "a.txt", "changed\n");
    let unknown = "1".repeat(40);
    assert_eq!(changed_files(dir.path(), &unknown).await.unwrap(), None);

    let marker = dir.path().join("written");
    let option = format!("--output={}", marker.display());
    for invalid in ["", "HEAD", "main", "-p", &option, &base[..12], "HEAD~1"] {
        assert!(!is_object_id(invalid), "{invalid}");
        assert!(
            changed_files(dir.path(), invalid).await.is_err(),
            "{invalid}"
        );
    }
    assert!(!marker.exists());

    let plain = TempDir::new("workspace-plain");
    assert!(changed_files(plain.path(), &base).await.is_err());
    assert!(
        changed_files(&plain.path().join("gone"), &base)
            .await
            .is_err()
    );
}
