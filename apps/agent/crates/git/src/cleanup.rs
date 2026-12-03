//! Change one untracked worktree entry while holding the checkout's advisory lock.

use std::{
    ffi::{OsStr, OsString},
    os::{fd::AsRawFd as _, unix::ffi::OsStrExt as _},
    path::Path,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    Failure, HostAccount, NodeSystem,
    checkout::{checkout_lock, nested_repositories},
    commit, entries, file_state, head_branch, invalid, open_directory_at, parse, path,
};

const CODE: &str = "git.cleanup_failed";
const CHANGED: &str = "git.checkout_changed";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    worktree: String,
    account: HostAccount,
    branch: String,
    head: String,
    entry_hex: String,
    change: Change,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Change {
    MakeWritable,
    Remove,
}

#[derive(Debug, Serialize)]
pub struct Cleaned {
    changes: u32,
}

/// Applies one scoped cleanup mutation under the same advisory lock as a guarded checkout.
///
/// # Errors
///
/// Refuses a changed worktree or account, a busy lock, and any entry that is no longer listed as untracked.
pub fn cleanup_entry(system: &NodeSystem, input: &Value) -> Result<Cleaned, Failure> {
    let order: Input = parse(input)?;
    let tree = path(&order.worktree, "worktree")?;
    let branch = crate::branch(&order.branch)?;
    let head = commit(&order.head)?;
    let bytes = entry(&order.entry_hex)?;
    let is_dir = bytes.ends_with(b"/");
    let relative = Path::new(OsStr::from_bytes(
        bytes.strip_suffix(b"/").unwrap_or(&bytes),
    ));
    let (parent, leaf) = relative
        .parent()
        .zip(relative.file_name())
        .filter(|(parent, _)| !parent.as_os_str().is_empty())
        .ok_or_else(|| invalid("cleanup requires an entry below the worktree root"))?;
    if matches!(order.change, Change::MakeWritable) && !is_dir {
        return Err(invalid("make_writable requires an untracked directory"));
    }
    let system = system
        .targeted(None, Some(10_000))?
        .checkout_account(Some(&order.account), None)?
        .capped(crate::tree::MAX_CAPTURE);
    let hold = checkout_lock(&tree)?;
    crate::require_repository(&system, CODE, &tree, crate::Kind::WorkTree)?;
    let seen = system.text(CODE, &tree, &["rev-parse", "--verify", "HEAD"])?;
    if seen.trim_end() != head || head_branch(&system, CODE, &tree)?.as_deref() != Some(branch) {
        return Err(Failure::new(
            CHANGED,
            "the worktree revision changed before cleanup",
        ));
    }
    if system
        .git(5, &tree, &["diff", "--quiet", "HEAD", "--"])?
        .code
        != Some(0)
    {
        return Err(Failure::new(
            CHANGED,
            "the tracked worktree could not be verified clean",
        ));
    }
    let list = system.bytes(CODE, &tree, &["ls-files", "-z", "--others", "--directory"])?;
    if !list.is_empty() && list.last() != Some(&0) {
        return Err(Failure::new(CODE, "untracked listing ended inside a path"));
    }
    if !entries(&list).any(|entry| entry == bytes) {
        if matches!(order.change, Change::Remove) && file_state(&hold, relative)?.is_none() {
            return Ok(Cleaned { changes: 0 });
        }
        return Err(Failure::new(
            CHANGED,
            "the cleanup entry no longer matches an untracked path",
        ));
    }
    nested_repositories(&system, &tree)?;
    let (program, args, folder) = match order.change {
        Change::MakeWritable => {
            let folder = open_directory_at(&hold, relative)?;
            let name = OsString::from(format!("/proc/self/fd/{}/.", folder.as_raw_fd()));
            (
                "/usr/bin/chmod",
                vec![
                    OsString::from("-R"),
                    OsString::from("u+w"),
                    OsString::from("--"),
                    name,
                ],
                folder,
            )
        }
        Change::Remove => {
            let folder = open_directory_at(&hold, parent)?;
            let mut name = OsString::from(format!("/proc/self/fd/{}/", folder.as_raw_fd()));
            name.push(leaf);
            (
                "/usr/bin/rm",
                vec![
                    OsString::from(if is_dir { "-rf" } else { "-f" }),
                    OsString::from("--"),
                    name,
                ],
                folder,
            )
        }
    };
    let result = system.exec_with_file(program, &args, &[], Some(&folder))?;
    if result.code != Some(0) {
        return Err(Failure::new(
            CODE,
            "the untracked entry could not be changed",
        ));
    }
    if matches!(order.change, Change::Remove) && file_state(&hold, relative)?.is_some() {
        return Err(Failure::new(
            CODE,
            "the untracked entry still exists after cleanup",
        ));
    }
    Ok(Cleaned { changes: 1 })
}

fn entry(hex: &str) -> Result<Vec<u8>, Failure> {
    let invalid_entry = || invalid("entry_hex is one relative path in lowercase hex");
    if hex.is_empty()
        || hex.len() > 8192
        || !hex.len().is_multiple_of(2)
        || !hex
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(invalid_entry());
    }
    let bytes = hex
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).expect("ASCII hex"), 16))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| invalid_entry())?;
    let relative = bytes.strip_suffix(b"/").unwrap_or(&bytes);
    if relative.contains(&0)
        || relative
            .split(|byte| *byte == b'/')
            .any(|part| matches!(part, b"" | b"." | b".." | b".git"))
    {
        return Err(invalid_entry());
    }
    Ok(bytes)
}
