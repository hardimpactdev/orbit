//! Bounded text from one regular blob at a full commit ID.

use std::{fmt, time::Duration};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    budget, commit, invalid, parse, path, require_repository, Failure, Kind, NodeSystem,
    LOCAL_SECONDS, OUTPUT_LIMIT,
};

const FAILED: &str = "git.blob_read_failed";
const MAX_BYTES: usize = 4096;
const MAX_BLOB: usize = 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    repository: String,
    commit: String,
    path: String,
    max_bytes: usize,
    #[serde(default)]
    offset: usize,
    budget_ms: u64,
}

/// Text and its content digest at the requested immutable revision.
#[derive(Serialize)]
pub struct Blob {
    sha256: String,
    text: String,
    size: usize,
}

impl fmt::Debug for Blob {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Blob")
            .field("sha256", &self.sha256)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// Reads a regular UTF-8 blob from a local repository, ignoring replace refs and disabling lazy fetches.
///
/// # Errors
///
/// Invalid input, a missing commit or path, a non-regular or non-UTF-8 blob, or a read exceeding the size or time budget.
pub fn blob_read(system: &NodeSystem, input: &serde_json::Value) -> Result<Blob, Failure> {
    let started = system.now();
    let input: Input = parse(input)?;
    let repository = path(&input.repository, "repository")?;
    let revision = commit(&input.commit)?;
    if !(1..=MAX_BYTES).contains(&input.max_bytes)
        || input.offset > MAX_BLOB
        || input.path.len() > 1024
        || path(&format!("/{}", input.path), "blob path").is_err()
        || input.path.contains(':')
    {
        return Err(invalid("blob path or max_bytes"));
    }
    let system = system
        .until(started + Duration::from_millis(budget(input.budget_ms)?))
        .limit_stderr(4096)
        .beneath(&repository)
        .pin_directory(&repository)?;
    require_repository(&system, FAILED, &repository, Kind::Root)?;

    let environment = [("GIT_NO_LAZY_FETCH".to_owned(), "1".to_owned())];
    let read = |command: &[&str], max| {
        let args = ["--no-replace-objects", "--literal-pathspecs"]
            .into_iter()
            .chain(command.iter().copied())
            .collect::<Vec<_>>();
        let result = system
            .capped(max)
            .run(LOCAL_SECONDS, &repository, &[], &environment, &args);
        let output = result.map_err(|failure| {
            if failure.detail == OUTPUT_LIMIT {
                Failure::new("git.blob_too_large", "Git output exceeded the read limit")
            } else {
                Failure::new(failure.code, "Git could not read the pinned object")
            }
        })?;
        if output.code != Some(0) {
            return Err(Failure::new(FAILED, "Git could not read the pinned object"));
        }
        Ok(output.stdout)
    };

    let format = read(&["rev-parse", "--show-object-format"], 16)?;
    if !matches!(
        (format.as_slice(), revision.len()),
        (b"sha1\n", 40) | (b"sha256\n", 64)
    ) || read(&["cat-file", "-t", "--end-of-options", revision], 16)? != b"commit\n"
    {
        return Err(Failure::new(
            FAILED,
            "revision is not a full commit ID in this repository",
        ));
    }
    let listing = read(
        &["ls-tree", "-z", "--full-tree", revision, "--", &input.path],
        1200,
    )?;
    let (meta, listed_path) = listing.split_at(
        listing
            .iter()
            .position(|byte| *byte == b'\t')
            .unwrap_or(listing.len()),
    );
    let identifier = meta
        .strip_prefix(b"100644 blob ")
        .or_else(|| meta.strip_prefix(b"100755 blob "));
    let id = identifier
        .and_then(|id| std::str::from_utf8(id).ok())
        .filter(|id| id.len() == revision.len() && commit(id).is_ok())
        .filter(|_| {
            listed_path
                .strip_prefix(b"\t")
                .and_then(|path| path.strip_suffix(b"\0"))
                == Some(input.path.as_bytes())
        })
        .ok_or_else(|| Failure::new(FAILED, "path is not one regular blob in the commit"))?;
    let content = read(&["cat-file", "blob", "--end-of-options", id], MAX_BLOB)?;
    let size = content.len();
    let sha256 = format!("{:x}", Sha256::digest(&content));
    let value =
        std::str::from_utf8(&content).map_err(|_| Failure::new(FAILED, "blob is not UTF-8"))?;
    let end = (input.offset + input.max_bytes).min(size);
    let text = value
        .get(input.offset..end)
        .ok_or_else(|| Failure::new(FAILED, "range is outside the blob or splits UTF-8"))?
        .to_owned();
    system.within_budget()?;
    Ok(Blob { sha256, text, size })
}
