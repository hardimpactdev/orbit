//! `git.worktree.snapshot`: the tree of one work tree exactly as it stands inside an instance, tracked and untracked alike,
//! read through a private copy of its index so the repository's own index never changes. Runs only with `at`, as its
//! non-root user, with the crate's fixed settings (no hook, no filesystem monitor, no configured program).

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{commit, invalid, parse, path, Entry, Failure, Kind, NodeSystem};

const CODE: &str = "git.read_failed";
/// The most changed paths one answer names; the rest are counted.
const PATHS: usize = 1000;
/// The most bytes of named paths one answer carries.
const PATH_BYTES: usize = 48 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotInput {
    worktree: String,
    /// The instance and non-root user Git runs as. Required.
    at: crate::At,
    /// A tree to compare the snapshot's tree with, as `git diff-tree -r --no-renames --name-status` does.
    #[serde(default)]
    diff_from: Option<String>,
}

/// One changed path between `diff_from` and the snapshot's tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Changed {
    /// The first letter of Git's name-status: `A`, `D`, `M`, `T`.
    pub status: String,
    pub path: String,
}

/// What a snapshot answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Snapshot {
    /// `HEAD`'s commit.
    pub head: String,
    /// The tree of the work tree: the index, then every change and untracked, unignored path added on top.
    pub tree: String,
    /// The repository's Git folder.
    pub git_dir: String,
    /// The paths that differ from `diff_from`, in Git's order, within the answer's bound; `None` without `diff_from`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed: Option<Vec<Changed>>,
    /// How many paths differ in all, named or not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_count: Option<usize>,
}

/// Reads the snapshot.
///
/// # Errors
///
/// The input, instance, user or repository is not what the order names, or a Git call failed.
pub fn worktree_snapshot(system: &NodeSystem, input: &Value) -> Result<Snapshot, Failure> {
    let input: SnapshotInput = parse(input)?;
    let tree = path(&input.worktree, "worktree")?;
    crate::trustable(Some(&input.at), &tree)?;
    let from = input.diff_from.as_deref().map(commit).transpose()?.map(str::to_owned);
    let system = &system.targeted(Some(&input.at), None)?;
    if !system.in_guest() {
        return Err(invalid("a snapshot runs only inside an instance"));
    }
    if system.probe(CODE, &tree)?.0 != Entry::Folder {
        return Err(Failure::new(CODE, "the work tree is not there"));
    }
    let identity = crate::identified(system, CODE, &tree, Kind::WorkTree)?;
    let git_dir = identity.git_dir.ok_or_else(|| Failure::new(CODE, "the Git folder is unknown"))?;
    let head = system.text(CODE, &tree, &["rev-parse", "--verify", "--end-of-options", "HEAD^{commit}"])?;
    let head = commit(head.trim())?.to_owned();
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.subsec_nanos());
    let index = git_dir.join(format!("orbit-snapshot-{}-{nanos}.index", std::process::id()));
    let index_text = index.display().to_string();
    let result = snapshot(system, &tree, &git_dir, &index_text, from.as_deref());
    // The private index and its lock go whatever happened; a failed removal only leaves the user's own scratch file.
    let lock = format!("{index_text}.lock");
    let _ = system.guest_program(&tree, &["/usr/bin/rm", "-f", "--", &index_text, &lock]);
    let (tree_oid, changed) = result?;
    let changed_count = changed.as_ref().map(|(_, count)| *count);
    Ok(Snapshot {
        head,
        tree: tree_oid,
        git_dir: git_dir.display().to_string(),
        changed: changed.map(|(rows, _)| rows),
        changed_count,
    })
}

type Diff = Option<(Vec<Changed>, usize)>;

fn snapshot(system: &NodeSystem, tree: &Path, git_dir: &Path, index: &str, from: Option<&str>) -> Result<(String, Diff), Failure> {
    let real = git_dir.join("index");
    let private = system.with_index(index);
    // Seeded from the real index, so a force-added ignored path stays tracked; an empty index starts empty.
    if system.probe(CODE, &real)?.0 == Entry::File {
        let real = real.display().to_string();
        let copied = system.guest_program(tree, &["/usr/bin/cp", "--no-dereference", "--", &real, index])?;
        if copied.code != Some(0) {
            return Err(Failure::new(CODE, format!("the index copy failed: {}", copied.stderr.trim())));
        }
    } else {
        private.bytes(CODE, tree, &["read-tree", "--empty"])?;
    }
    private.bytes(CODE, tree, &["add", "--all"])?;
    let written = private.text(CODE, tree, &["write-tree"])?;
    let written = commit(written.trim())?.to_owned();
    let Some(from) = from else {
        return Ok((written, None));
    };
    let rows = system.bytes(CODE, tree, &["diff-tree", "-r", "--no-renames", "--name-status", "-z", from, &written])?;
    Ok((written, Some(changed(&rows))))
}

/// `diff-tree -z --name-status` rows, named within [`PATHS`] and [`PATH_BYTES`], and how many there are.
fn changed(rows: &[u8]) -> (Vec<Changed>, usize) {
    let fields: Vec<&[u8]> = rows.split(|byte| *byte == 0).collect();
    let mut named = Vec::new();
    let mut bytes = 0;
    let mut count = 0;
    for pair in fields.chunks(2) {
        let [status, path] = pair else { break };
        if status.is_empty() {
            break;
        }
        count += 1;
        let path = String::from_utf8_lossy(path).into_owned();
        if named.len() < PATHS && bytes + path.len() <= PATH_BYTES {
            bytes += path.len();
            named.push(Changed { status: String::from_utf8_lossy(&status[..1]).into_owned(), path });
        }
    }
    (named, count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_diff_rows_within_the_bound_and_counts_all() {
        let rows = b"M\0app/a.php\0A\0new file.txt\0D\0gone\0";
        let (named, count) = changed(rows);
        assert_eq!(count, 3);
        assert_eq!(named[1], Changed { status: "A".into(), path: "new file.txt".into() });
        let many: Vec<u8> = (0..1500).flat_map(|index| format!("M\0p{index}\0").into_bytes()).collect();
        let (named, count) = changed(&many);
        assert_eq!((named.len(), count), (PATHS, 1500));
    }

    #[test]
    fn refuses_without_an_instance_or_with_a_bad_tree() {
        let system = NodeSystem::new("/nonexistent");
        assert!(worktree_snapshot(&system, &serde_json::json!({"worktree": "/srv/workspace"})).is_err());
        let at = serde_json::json!({"instance": {"project": "copies", "name": "copy-1"}, "user": "agent"});
        assert!(worktree_snapshot(&system, &serde_json::json!({"worktree": "/srv/workspace", "at": at, "diff_from": "HEAD"})).is_err());
    }
}
