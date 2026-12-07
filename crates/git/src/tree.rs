//! Read a pinned commit's directory paths without decoding file names as text.

use std::{fmt::Write as _, path::Path};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{commit, invalid, parse, path, Failure, HostAccount, NodeSystem};

const CODE: &str = "git.tree_read_failed";
pub(crate) const MAX_CAPTURE: usize = 8 * 1024 * 1024;
const PAGE_BYTES: usize = 24 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    repository: String,
    commit: String,
    budget_ms: u64,
    #[serde(default, deserialize_with = "crate::given")]
    account: Option<HostAccount>,
    #[serde(default)]
    skip: usize,
    limit: usize,
}

/// One page of the named commit's directory paths, in Git's tree order.
#[derive(Debug, Serialize)]
pub struct DirectoryPage {
    /// Each path's original bytes, lowercase hex encoded.
    directories_hex: Vec<String>,
    /// The next page's index, or null once the entire tree has been read.
    next_skip: Option<usize>,
}

/// Lists directories at a full commit object ID on a host checkout.
///
/// # Errors
///
/// `git.input_invalid` for malformed input. Refuses an untrusted repository, a changed account,
/// an oversized or incomplete listing, or a read past its budget.
pub fn tree_read(system: &NodeSystem, input: &Value) -> Result<DirectoryPage, Failure> {
    let order: Input = parse(input)?;
    let repository = path(&order.repository, "repository")?;
    let revision = commit(&order.commit)?;
    if !(1..=128).contains(&order.limit) {
        return Err(invalid("tree directory limit: 1 to 128"));
    }
    let system = system
        .targeted(None, Some(order.budget_ms))?
        .checkout_account(order.account.as_ref(), None)?
        .capped(MAX_CAPTURE);
    crate::require_repository(&system, CODE, &repository, crate::Kind::Root)?;
    read(&system, &repository, revision, order.skip, order.limit)
}

fn read(
    system: &NodeSystem,
    repository: &Path,
    revision: &str,
    skip: usize,
    limit: usize,
) -> Result<DirectoryPage, Failure> {
    let kind = system.text(CODE, repository, &["cat-file", "-t", "--", revision])?;
    if kind.trim() != "commit" {
        return Err(Failure::new(CODE, "the admitted object is not a commit"));
    }
    let bytes = system.bytes(
        CODE,
        repository,
        &[
            "ls-tree",
            "-r",
            "-d",
            "-z",
            "--name-only",
            "--full-tree",
            "--end-of-options",
            revision,
        ],
    )?;
    let (directories_hex, next_skip) = page(system, &bytes, skip, limit, CODE)?;
    Ok(DirectoryPage {
        directories_hex,
        next_skip,
    })
}

/// Split bounded NUL-delimited output into a page without interpreting the entry bytes.
pub(crate) fn page(
    system: &NodeSystem,
    bytes: &[u8],
    skip: usize,
    limit: usize,
    code: &'static str,
) -> Result<(Vec<String>, Option<usize>), Failure> {
    if !bytes.is_empty() && bytes.last() != Some(&0) {
        return Err(Failure::new(code, "listing ended inside a path"));
    }
    let mut entries = crate::entries(bytes).skip(skip).peekable();
    let mut directories_hex = Vec::new();
    let mut used = 0;
    while let Some(entry) = entries.peek() {
        system.within_budget()?;
        let size = entry.len().saturating_mul(2) + 3;
        if directories_hex.len() == limit || used + size > PAGE_BYTES {
            break;
        }
        let mut hex = String::with_capacity(entry.len() * 2);
        for byte in *entry {
            write!(&mut hex, "{byte:02x}").expect("writing to a String");
        }
        directories_hex.push(hex);
        used += size;
        entries.next();
    }
    if entries.peek().is_some() && directories_hex.is_empty() {
        return Err(Failure::new(code, "one path exceeded the page bound"));
    }
    let next_skip = entries.peek().map(|_| skip + directories_hex.len());
    system.within_budget()?;
    Ok((directories_hex, next_skip))
}
