//! The net change of a checkout against one commit, live: commits made since, staged and unstaged
//! edits, and untracked files that Git does not ignore. Orbit reads it while a turn runs
//! (`GET /api/orbit/threads/{threadId}/line-diff?base=` in `conn-server`).
//!
//! It is one `git diff --numstat <base>` against the working tree, so each file counts once,
//! however its change is split over commits, the index and the disk, and edits that cancel out
//! count nothing. Untracked files are named in a private copy of the index
//! ([`review::index_with_untracked`]), so Git counts them in the same diff. The checkout's own
//! index and files are only read.
//!
//! A binary file is listed with no lines. A repository nested in the checkout is not part of it.

use std::path::Path;

use crate::{
    VcsError, VcsResult,
    checkpoint::{self, DIFF_MAX_OUTPUT_BYTES, FileSummary},
    process::OnLimit,
    repo::{self, git},
    review,
};

/// Whether `text` is a full Git object ID (SHA-1 or SHA-256 in hexadecimal). Nothing else is
/// taken as a base: no abbreviation, ref name, revision expression or option.
pub fn is_object_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The files that differ between commit `base` and the working tree at `cwd`, sorted by path.
/// `None` when the repository has no commit `base`. A `base` that is no [`is_object_id`], a
/// folder outside a repository and a failed read are errors, never an empty list.
pub async fn changed_files(cwd: &Path, base: &str) -> VcsResult<Option<Vec<FileSummary>>> {
    const OP: &str = "OrbitLineDiff.changedFiles";
    let invalid = |detail: &str| VcsError::invalid(OP, &cwd.to_string_lossy(), detail);
    if !is_object_id(base) {
        return Err(invalid("The base is not a full commit ID."));
    }
    let root = repo::toplevel(cwd)
        .await?
        .ok_or_else(|| invalid("The folder is not in a Git work tree."))?;
    let Some(commit) = checkpoint::resolve_commit(&root, base).await? else {
        return Ok(None);
    };
    let untracked: Vec<String> = git(
        "OrbitLineDiff.untracked",
        &root,
        ["ls-files", "--others", "--exclude-standard", "-z"],
    )
    .max_stdout(DIFF_MAX_OUTPUT_BYTES, OnLimit::Fail)
    .text()
    .await?
    .split('\0')
    // A nested repository is listed as its folder.
    .filter(|path| !path.is_empty() && !path.ends_with('/'))
    .map(str::to_owned)
    .collect();
    let index = if untracked.is_empty() {
        None
    } else {
        Some(review::index_with_untracked(&root, &untracked).await?)
    };
    let mut diff = git(
        OP,
        &root,
        [
            "-c",
            "core.fsmonitor=false",
            "-c",
            "diff.relative=false",
            "diff",
            "--numstat",
            "-z",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--find-renames",
            "--submodule=short",
            &commit,
            "--",
        ],
    )
    .max_stdout(DIFF_MAX_OUTPUT_BYTES, OnLimit::Fail);
    if let Some(index) = &index {
        diff = diff.env("GIT_INDEX_FILE", index.path().as_os_str().to_owned());
    }
    let out = diff.run().await?;
    Ok(Some(checkpoint::parse_numstat(&out.stdout)))
}
