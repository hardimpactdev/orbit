//! Read paths from a commit without checking out or following links.

use std::{collections::BTreeMap, path::Path};

use serde::Serialize;

use crate::{commit, invalid, path, require_repository, At, Failure, Kind, NodeSystem};

const CODE: &str = "git.source_read_failed";
const MAX_BLOB: usize = 256 * 1024;

/// A committed entry. Only regular files have content.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct SourceEntry {
    /// Git's six-digit tree mode.
    pub mode: String,
    /// The full object ID.
    pub object: String,
    /// The exact file text, with replacement characters for invalid UTF-8.
    pub content: Option<String>,
}

/// Whether a path names an entry below the root of a Git tree.
#[must_use]
pub fn is_tree_path(name: &str) -> bool {
    (1..=1024).contains(&name.len())
        && !name.bytes().any(|byte| byte.is_ascii_control())
        && name.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// Reads the requested entries from one commit on the node. Missing entries map to `None`.
///
/// # Errors
///
/// Returns an error for invalid paths, a repository that cannot be read, or a file over 256 KiB.
pub fn source_files(
    system: &NodeSystem,
    repository: &str,
    revision: &str,
    paths: &[String],
) -> Result<BTreeMap<String, Option<SourceEntry>>, Failure> {
    let repository = path(repository, "repository")?;
    let revision = commit(revision)?;
    if paths.is_empty() || paths.len() > 8 || !paths.iter().all(|name| is_tree_path(name)) {
        return Err(invalid("source files require 1 to 8 relative tree paths"));
    }
    let system = system.capped(MAX_BLOB).limit_stderr(4096);
    require_repository(&system, CODE, &repository, Kind::Root)?;
    paths
        .iter()
        .map(|name| {
            let entry = read_entry(&system, &repository, revision, name)?;
            Ok((name.clone(), entry))
        })
        .collect()
}

fn read_entry(
    system: &NodeSystem,
    repository: &Path,
    revision: &str,
    name: &str,
) -> Result<Option<SourceEntry>, Failure> {
    let entry = system.text(
        CODE,
        repository,
        &[
            "--literal-pathspecs",
            "ls-tree",
            "-z",
            "--full-tree",
            revision,
            "--",
            name,
        ],
    )?;
    if entry.is_empty() {
        return Ok(None);
    }
    let invalid_entry = || Failure::new(CODE, "git answered an invalid tree entry");
    let (meta, listed) = entry
        .strip_suffix('\0')
        .and_then(|line| line.split_once('\t'))
        .ok_or_else(invalid_entry)?;
    if listed != name {
        return Err(invalid_entry());
    }
    let (mode, rest) = meta.split_once(' ').ok_or_else(invalid_entry)?;
    let (kind, object) = rest.split_once(' ').ok_or_else(invalid_entry)?;
    let object = commit(object)?;
    let content = if matches!(mode, "100644" | "100755") && kind == "blob" {
        let size = system.text(CODE, repository, &["cat-file", "-s", object])?;
        if !size
            .trim()
            .parse::<usize>()
            .is_ok_and(|size| size <= MAX_BLOB)
        {
            return Err(Failure::new(
                CODE,
                format!("{name} is larger than {MAX_BLOB} bytes"),
            ));
        }
        let bytes = system.bytes(CODE, repository, &["cat-file", "blob", object])?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    } else {
        None
    };
    Ok(Some(SourceEntry {
        mode: mode.into(),
        object: object.into(),
        content,
    }))
}

/// Reads the object IDs of committed paths in a work tree's HEAD, in the order requested.
///
/// # Errors
///
/// Returns an error if a path is invalid or Git cannot read the work tree.
pub fn head_objects(
    system: &NodeSystem,
    worktree: &str,
    paths: &[String],
    guest: &At,
) -> Result<Vec<Option<String>>, Failure> {
    let worktree = path(worktree, "worktree")?;
    if !paths.iter().all(|name| is_tree_path(name)) {
        return Err(invalid("HEAD objects require relative tree paths"));
    }
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let system = system.targeted(Some(guest), Some(10_000))?;
    require_repository(&system, CODE, &worktree, Kind::WorkTree)?;
    paths
        .iter()
        .map(|name| {
            let spec = format!("HEAD:{name}");
            let ran = system.git(
                crate::LOCAL_SECONDS,
                &worktree,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--end-of-options",
                    &spec,
                ],
            )?;
            match ran.code {
                Some(0) => {
                    let object = String::from_utf8_lossy(&ran.stdout);
                    Ok(Some(commit(object.trim())?.to_owned()))
                }
                Some(1) => Ok(None),
                _ => Err(Failure::new(CODE, "git could not resolve a step input")),
            }
        })
        .collect()
}
