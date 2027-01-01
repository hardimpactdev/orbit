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
            let entry = read_entry(&system, &repository, revision, name, MAX_BLOB)?;
            let content = match entry.as_ref().map(|entry| &entry.content) {
                Some(Committed::File(bytes)) => Some(String::from_utf8_lossy(bytes).into_owned()),
                Some(Committed::TooLarge) => {
                    return Err(Failure::new(
                        CODE,
                        format!("{name} is larger than {MAX_BLOB} bytes"),
                    ));
                }
                Some(Committed::Other | Committed::Unreadable) | None => None,
            };
            let entry = entry.map(|entry| SourceEntry {
                mode: entry.mode,
                object: entry.object,
                content,
            });
            Ok((name.clone(), entry))
        })
        .collect()
}

/// What a commit has at a path.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "a caller has to decide on each one"
)]
pub enum Committed {
    /// The bytes of a regular file.
    File(Vec<u8>),
    /// A regular file over the limit.
    TooLarge,
    /// A link, a folder or a submodule.
    Other,
    /// Git has the commit and could not read the entry.
    Unreadable,
}

/// Reads the entries `names` of the commit `revision` from a repository on the node, or from a work tree inside `guest`, with up
/// to `limit` bytes of each file. What the work tree or its index has does not matter. `None` when the repository does not have
/// the commit.
///
/// # Errors
///
/// Returns an error for invalid paths, a repository that cannot be read or a guest that does not run.
pub fn committed_files(
    system: &NodeSystem,
    repository: &str,
    guest: Option<&At>,
    revision: &str,
    names: &[&str],
    limit: usize,
) -> Result<Option<Vec<Option<Committed>>>, Failure> {
    let repository = path(repository, "repository")?;
    let revision = commit(revision)?;
    if !names.iter().all(|name| is_tree_path(name)) {
        return Err(invalid("committed files require relative tree paths"));
    }
    let system = system
        .targeted(guest, None)?
        .capped(limit)
        .limit_stderr(4096);
    let kind = if guest.is_some() {
        Kind::WorkTree
    } else {
        Kind::Root
    };
    require_repository(&system, CODE, &repository, kind)?;
    let probe = format!("{revision}^{{commit}}");
    let held = system.git(
        crate::LOCAL_SECONDS,
        &repository,
        &["cat-file", "-e", "--end-of-options", &probe],
    )?;
    if held.code != Some(0) {
        return Ok(None);
    }
    let read = |name: &&str| match read_entry(&system, &repository, revision, name, limit) {
        Ok(entry) => entry.map(|entry| entry.content),
        Err(_) => Some(Committed::Unreadable),
    };
    Ok(Some(names.iter().map(read).collect()))
}

struct Entry {
    mode: String,
    object: String,
    content: Committed,
}

fn read_entry(
    system: &NodeSystem,
    repository: &Path,
    revision: &str,
    name: &str,
    limit: usize,
) -> Result<Option<Entry>, Failure> {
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
        let fits = |size: usize| size <= limit;
        if size.trim().parse().is_ok_and(fits) {
            Committed::File(system.bytes(CODE, repository, &["cat-file", "blob", object])?)
        } else {
            Committed::TooLarge
        }
    } else {
        Committed::Other
    };
    Ok(Some(Entry {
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
