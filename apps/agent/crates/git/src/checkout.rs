//! `git.checkout`: the branch of one work tree, as desired state.

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    ancestors, below, branch, commit, entries, full_ref, head_branch, invalid, parse, path,
    require_repository, resolve, Failure, NodeSystem, LOCAL_SECONDS,
};

const CODE: &str = "git.checkout_failed";
const REFUSED: &str = "git.checkout_refused";
/// How many entries the walk for another repository may read before it refuses instead.
const WALK_LIMIT: usize = 1_000_000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is one optional field of the order's typed input"
)]
struct CheckoutInput {
    worktree: String,
    /// The branch the work tree must be on.
    branch: String,
    /// Where a missing branch starts: a full object id or a full ref name.
    #[serde(default)]
    start: Option<String>,
    /// A branch the work tree may be on instead: it takes the new name when the new branch does not exist yet.
    #[serde(default)]
    rename_from: Option<String>,
    /// The commit the branch and every tracked file must hold; it discards local changes, so it needs `destructive`.
    #[serde(default)]
    reset: Option<String>,
    /// Removes the files Git does not track (ignored ones stay); it needs `destructive`.
    #[serde(default)]
    clean: bool,
    /// Allows `reset` and `clean`, which discard tracked changes and untracked files inside this work tree.
    #[serde(default)]
    destructive: bool,
    /// The instance and user Git runs as, instead of the Node.
    #[serde(default, deserialize_with = "crate::given")]
    at: Option<crate::At>,
    /// With `start`: an existing branch is made again at `start` (`switch --force-create`), carrying local changes or
    /// refused by Git, never discarding them (feature `git.checkout.recreate`).
    #[serde(default)]
    recreate: bool,
    /// With `reset` or `clean`: skip-worktree and assume-unchanged marks are cleared first (feature
    /// `git.checkout.clear_flags`).
    #[serde(default)]
    clear_index_flags: bool,
    /// With `clean`: the file of ignore patterns that every call reads as `core.excludesFile`, an absolute path (feature
    /// `git.checkout.clean_excludes`).
    #[serde(default, deserialize_with = "crate::given")]
    excludes_file: Option<String>,
    /// Which other repositories below the work tree a step admits (feature `git.checkout.nested`).
    #[serde(default, deserialize_with = "crate::given")]
    nested: Option<Nested>,
}

/// `nested`: each field optional.
#[derive(Debug, Default, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct Nested {
    /// `ignored`: the walk admits a repository under a folder Git reports as ignored.
    #[serde(default, deserialize_with = "crate::given")]
    switch: Option<SwitchNested>,
    /// `remove`: a clean admits untracked repositories and removes them (`clean -d -ff`); ignored files stay.
    #[serde(default, deserialize_with = "crate::given")]
    clean: Option<CleanNested>,
}

/// Checks the options of ADR 0271 row 2 against the rest of the order, before anything runs; answers `excludes_file`.
fn row_two(
    input: &CheckoutInput,
    nested: Nested,
    start: Option<&str>,
    reset: Option<&str>,
) -> Result<Option<std::path::PathBuf>, Failure> {
    if nested.clean.is_some() && !(input.clean && input.destructive) {
        return Err(invalid("nested.clean needs clean and destructive"));
    }
    if input.recreate && (start.is_none() || input.rename_from.is_some()) {
        return Err(invalid("recreate needs start and takes no rename_from"));
    }
    if input.clear_index_flags && reset.is_none() && !input.clean {
        return Err(invalid("clear_index_flags needs reset or clean"));
    }
    if input.excludes_file.is_some() && !input.clean {
        return Err(invalid("excludes_file goes only with clean"));
    }
    input
        .excludes_file
        .as_deref()
        .map(|file| path(file, "excludes_file"))
        .transpose()
}

/// The walk for other repositories: as main's without `nested`, else admitting those below the folders it names.
fn walk(system: &NodeSystem, tree: &Path, nested: Nested) -> Result<(), Failure> {
    if nested.switch.is_none() && nested.clean.is_none() {
        return nested_repositories(system, tree);
    }
    let mut admitted = Vec::new();
    if nested.switch == Some(SwitchNested::Ignored) {
        admitted.extend(folders(system, tree, &["--ignored"])?);
    }
    if nested.clean == Some(CleanNested::Remove) {
        admitted.extend(folders(system, tree, &[])?);
    }
    nested_admitting(system, tree, &admitted)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum SwitchNested {
    Ignored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum CleanNested {
    Remove,
}

/// What a checkout answers: the branch, its commit and the changes made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckedOut {
    /// The branch the work tree is on.
    pub branch: String,
    /// The commit `HEAD` names afterwards.
    pub head: String,
    /// The steps that changed something: switched or renamed, reset, cleaned. 0 on a repeat.
    pub changes: u32,
}

/// Puts one work tree on its branch: renamed from `rename_from`, switched to an existing branch, or made at `start`. Then,
/// when asked and allowed, resets it hard to `reset` and removes untracked files. Each step measures the same state before
/// and after it, runs only when the work tree differs, and is read back.
///
/// Every state that cannot be proven safe refuses with `git.checkout_refused` before anything changes: a path of the
/// target tree or the index where a folder, an untracked file or another repository sits, a submodule in the index or the
/// target, assume-unchanged or skip-worktree entries, and, for a clean, any repository among the untracked paths.
///
/// # Errors
///
/// `git.input_invalid`, `git.destructive_not_allowed`, `git.checkout_refused`, `git.ref_symbolic`,
/// `git.repository_refused` or `git.checkout_failed`.
pub fn checkout(system: &NodeSystem, input: &Value) -> Result<CheckedOut, Failure> {
    let input: CheckoutInput = parse(input)?;
    let tree = path(&input.worktree, "worktree")?;
    crate::trustable(input.at.as_ref(), &tree)?;
    let wanted = branch(&input.branch)?;
    let start = input
        .start
        .as_deref()
        .map(|start| {
            if start.starts_with("refs/") {
                full_ref(start)
            } else {
                commit(start)
            }
        })
        .transpose()?;
    let rename_from = input.rename_from.as_deref().map(branch).transpose()?;
    let reset = input.reset.as_deref().map(commit).transpose()?;
    let nested = input.nested.unwrap_or_default();
    let excludes_file = row_two(&input, nested, start, reset)?;
    if (reset.is_some() || input.clean) && !input.destructive {
        return Err(Failure::new(
            "git.destructive_not_allowed",
            "reset and clean need destructive",
        ));
    }
    if rename_from == Some(wanted) {
        return Err(invalid("rename_from is the branch itself"));
    }
    if input.clean && (reset.is_some() || start.is_some() || rename_from.is_some()) {
        return Err(invalid(
            "clean is an order of its own, after the switch or reset",
        ));
    }
    let system = &system
        .targeted(input.at.as_ref(), None)?
        .excluding(excludes_file.as_deref());
    require_repository(system, CODE, &tree, crate::Kind::WorkTree)?;
    if input.clean && head_branch(system, CODE, &tree)?.as_deref() != Some(wanted) {
        return Err(invalid(
            "clean runs only on the branch HEAD is already on, in an order of its own",
        ));
    }
    // No step runs while another repository sits anywhere below the work tree's root, but under the folders `nested` admits.
    walk(system, &tree, nested)?;
    let mut changes = 0;
    if input.clear_index_flags {
        changes += clear_flags(system, &tree)?;
    }
    if reset.is_some() || input.clean {
        guard_index(system, &tree)?;
    }
    if let Some(reset) = reset {
        // The reset's target is checked before the switch moves anything.
        guard_tree(system, &tree, reset)?;
    }
    changes += if input.recreate {
        recreate(system, &tree, wanted, start.unwrap_or_default())?
    } else {
        switch(system, &tree, wanted, start, rename_from)?
    };
    if let Some(reset) = reset {
        if head(system, &tree)?.as_deref() != Some(reset) || dirty(system, &tree)? {
            guard_tree(system, &tree, reset)?;
            system.text(
                CODE,
                &tree,
                &[
                    "reset",
                    "--quiet",
                    "--hard",
                    "--no-recurse-submodules",
                    "--end-of-options",
                    reset,
                ],
            )?;
            changes += 1;
        }
        if dirty(system, &tree)? {
            return Err(Failure::new(CODE, "tracked files differ after the reset"));
        }
    }
    if input.clean {
        changes += clean(system, &tree, nested)?;
    }
    let after = head_branch(system, CODE, &tree)?;
    let head =
        head(system, &tree)?.ok_or_else(|| Failure::new(CODE, "the branch has no commit"))?;
    if after.as_deref() != Some(wanted)
        || resolve(system, CODE, &tree, &format!("refs/heads/{wanted}"))?.as_deref()
            != Some(head.as_str())
        || reset.is_some_and(|reset| reset != head)
    {
        return Err(Failure::new(
            CODE,
            "the work tree does not read back as asked",
        ));
    }
    Ok(CheckedOut {
        branch: wanted.to_owned(),
        head,
        changes,
    })
}

/// Puts `HEAD` on the branch; answers 1 when it moved. The branch must exist as a ref, not only as `HEAD`'s name, and the
/// branch `HEAD` names itself is checked, never the branch an alias points to.
fn switch(
    system: &NodeSystem,
    tree: &Path,
    wanted: &str,
    start: Option<&str>,
    rename_from: Option<&str>,
) -> Result<u32, Failure> {
    let current = head_branch(system, CODE, tree)?;
    let exists = resolve(system, CODE, tree, &format!("refs/heads/{wanted}"))?.is_some();
    if current.as_deref() == Some(wanted) {
        return if exists {
            Ok(0)
        } else {
            Err(Failure::new(
                REFUSED,
                "HEAD names the branch, but the branch has no commit",
            ))
        };
    }
    if let (Some(from), false) = (rename_from, exists) {
        if current.as_deref() == Some(from)
            && resolve(system, CODE, tree, &format!("refs/heads/{from}"))?.is_some()
        {
            system.text(CODE, tree, &["branch", "--move", "--", from, wanted])?;
            return Ok(1);
        }
    }
    let target = if exists {
        format!("refs/heads/{wanted}")
    } else {
        start
            .ok_or_else(|| Failure::new(CODE, "the branch is missing and no start is given"))?
            .to_owned()
    };
    if start.is_some_and(|start| start.starts_with("refs/")) && !exists {
        resolve(system, CODE, tree, &target)?
            .ok_or_else(|| Failure::new(CODE, "start names no ref"))?;
    }
    guard_tree(system, tree, &target)?;
    if exists {
        system.text(
            CODE,
            tree,
            &[
                "switch",
                "--quiet",
                "--no-guess",
                "--end-of-options",
                wanted,
            ],
        )?;
    } else {
        system.text(
            CODE,
            tree,
            &[
                "switch",
                "--quiet",
                "--no-guess",
                "--no-track",
                "--create",
                wanted,
                "--end-of-options",
                &target,
            ],
        )?;
    }
    Ok(1)
}

/// The clean: removes untracked files that are not ignored, and with `nested.clean: "remove"` untracked repositories
/// too. Answers 1 when it removed anything.
fn clean(system: &NodeSystem, tree: &Path, nested: Nested) -> Result<u32, Failure> {
    if untracked(system, tree)? == 0 {
        return Ok(0);
    }
    if nested.clean == Some(CleanNested::Remove) {
        // main's `clean -d -ff`: the second force removes untracked repositories; without `-x` ignored files stay.
        system.text(CODE, tree, &["clean", "--quiet", "-d", "-ff", "--"])?;
    } else {
        system.text(CODE, tree, &["clean", "--quiet", "--force", "-d", "--"])?;
    }
    if untracked(system, tree)? > 0 {
        return Err(Failure::new(CODE, "untracked files remain after clean"));
    }
    Ok(1)
}

/// `recreate`: puts `HEAD` on the branch made again at `start` with `switch --force-create`, as main's `checkout -B`. A
/// repeat, `HEAD` on the branch at `start`'s commit, answers 0. Local changes carry over or Git refuses; nothing discards
/// them.
fn recreate(system: &NodeSystem, tree: &Path, wanted: &str, start: &str) -> Result<u32, Failure> {
    let target = if start.starts_with("refs/") {
        resolve(system, CODE, tree, start)?
            .ok_or_else(|| Failure::new(CODE, "start names no ref"))?
    } else {
        start.to_owned()
    };
    let current = head_branch(system, CODE, tree)?;
    if current.as_deref() == Some(wanted)
        && resolve(system, CODE, tree, &format!("refs/heads/{wanted}"))?.as_deref()
            == Some(target.as_str())
    {
        return Ok(0);
    }
    guard_tree(system, tree, &target)?;
    system.text(
        CODE,
        tree,
        &[
            "switch",
            "--quiet",
            "--no-guess",
            "--no-track",
            "--force-create",
            wanted,
            "--end-of-options",
            &target,
        ],
    )?;
    Ok(1)
}

/// `clear_index_flags`: clears every skip-worktree mark, then every assume-unchanged mark, each with one `update-index` over
/// the paths Git listed with it. Answers 1 when it cleared any.
fn clear_flags(system: &NodeSystem, tree: &Path) -> Result<u32, Failure> {
    let tagged = system.bytes(CODE, tree, &["ls-files", "-z", "-v"])?;
    let mut skipped = Vec::new();
    let mut assumed = Vec::new();
    for entry in entries(&tagged) {
        let (Some(tag), Some(path)) = (entry.first(), entry.get(2..)) else {
            continue;
        };
        let path = std::str::from_utf8(path)
            .map_err(|_| Failure::new(REFUSED, "a flagged path is not UTF-8"))?;
        if tag.eq_ignore_ascii_case(&b'S') {
            skipped.push(path);
        }
        if tag.is_ascii_lowercase() {
            assumed.push(path);
        }
    }
    for (flag, paths) in [
        ("--no-skip-worktree", &skipped),
        ("--no-assume-unchanged", &assumed),
    ] {
        for chunk in paths.chunks(1000) {
            let mut args = vec!["update-index", flag, "--"];
            args.extend(chunk.iter().copied());
            system.bytes(CODE, tree, &args)?;
        }
    }
    Ok(u32::from(!skipped.is_empty() || !assumed.is_empty()))
}

/// The folders Git lists among the untracked paths, by relative path without the final `/`: the ignored ones, or the
/// untracked ones that are not ignored.
fn folders(system: &NodeSystem, tree: &Path, ignored: &[&str]) -> Result<Vec<Vec<u8>>, Failure> {
    let mut args = vec!["ls-files", "-z", "--others"];
    args.extend_from_slice(ignored);
    args.extend(["--exclude-standard", "--directory"]);
    let listed = system.bytes(CODE, tree, &args)?;
    Ok(entries(&listed)
        .filter_map(|entry| entry.strip_suffix(b"/"))
        .map(<[u8]>::to_vec)
        .collect())
}

/// Whether a relative path is one of the admitted folders or below one.
fn within(path: &[u8], admitted: &[Vec<u8>]) -> bool {
    admitted.iter().any(|folder| {
        path == folder.as_slice()
            || (path.starts_with(folder) && path.get(folder.len()) == Some(&b'/'))
    })
}

/// [`nested_repositories`], admitting a repository at or below an admitted folder: the same walk, the same bound.
fn nested_admitting(system: &NodeSystem, tree: &Path, admitted: &[Vec<u8>]) -> Result<(), Failure> {
    let disk = match system.listing(tree, WALK_LIMIT)? {
        Some(disk) => disk,
        None => node_disk(tree)?,
    };
    let kept: Disk = disk
        .into_iter()
        .filter(|(path, _)| !within(path, admitted))
        .collect();
    nested_in(&kept)
}

/// Every entry below a work tree on the Node, as the instance's listing names them, under the same bound.
fn node_disk(tree: &Path) -> Result<Disk, Failure> {
    use std::os::unix::ffi::OsStrExt as _;
    {
        {
            let failed = |error: std::io::Error| Failure::new(CODE, error.to_string());
            let mut disk = Disk::new();
            let mut pending = vec![tree.to_path_buf()];
            while let Some(folder) = pending.pop() {
                for item in std::fs::read_dir(&folder).map_err(failed)? {
                    let item = item.map_err(failed)?;
                    if disk.len() >= WALK_LIMIT {
                        return Err(Failure::new(
                            "git.nested_repository",
                            "the work tree is too large to prove it holds no other repository",
                        ));
                    }
                    if folder == tree && item.file_name() == ".git" {
                        continue;
                    }
                    let is_dir = item.file_type().map_err(failed)?.is_dir();
                    let path = item.path();
                    let relative = path
                        .strip_prefix(tree)
                        .map_err(|_| Failure::new(CODE, "a path left the work tree"))?;
                    disk.insert(relative.as_os_str().as_bytes().to_vec(), is_dir);
                    if is_dir {
                        pending.push(path);
                    }
                }
            }
            Ok(disk)
        }
    }
}

/// What the disk holds at one path of a work tree, without following a final link: from the instance's listing with `at`.
fn kind(tree: &Path, disk: Option<&Disk>, relative: &[u8]) -> Result<Option<bool>, Failure> {
    if let Some(disk) = disk {
        return Ok(disk.get(relative).copied());
    }
    match std::fs::symlink_metadata(below(tree, relative)) {
        Ok(meta) => Ok(Some(meta.is_dir())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Failure::new(CODE, error.to_string())),
    }
}

/// Refuses a switch to, or a reset to, a tree that would overwrite or remove data Git does not track. For every path of the
/// target and of the index, the disk must hold no folder there, and no file the index lacks. For every folder the target
/// needs, the disk must hold a folder that is no repository, nothing, or a file the index tracks. A submodule in the target
/// or the index refuses. Paths that only share a folder are no collision.
fn guard_tree(system: &NodeSystem, tree: &Path, target: &str) -> Result<(), Failure> {
    let refused = |detail: &str| Err(Failure::new(REFUSED, detail.to_owned()));
    let listed = system.bytes(
        CODE,
        tree,
        &[
            "ls-tree",
            "-r",
            "-z",
            "--full-tree",
            "--end-of-options",
            target,
        ],
    )?;
    let staged = system.bytes(CODE, tree, &["ls-files", "-z", "--stage"])?;
    let disk = system.listing(tree, WALK_LIMIT)?;
    let mut wanted = Vec::new();
    for entry in entries(&listed) {
        let (meta, path) = split_tab(entry)?;
        if meta.starts_with(b"160000 ") {
            return refused("the target tree has a submodule");
        }
        wanted.push(path);
    }
    let mut tracked = HashSet::new();
    for entry in entries(&staged) {
        let (meta, path) = split_tab(entry)?;
        if meta.starts_with(b"160000 ") {
            return refused("the index has a submodule");
        }
        tracked.insert(path);
    }
    for path in wanted.iter().chain(tracked.iter()) {
        match kind(tree, disk.as_ref(), path)? {
            Some(true) => {
                return refused("a folder sits at a path the work tree tracks or the target holds")
            }
            Some(false) if !tracked.contains(path) => {
                return refused("an untracked or ignored file sits at a path of the target")
            }
            _ => {}
        }
    }
    let folders: HashSet<&[u8]> = wanted.iter().flat_map(|path| ancestors(path)).collect();
    for folder in folders {
        match kind(tree, disk.as_ref(), folder)? {
            Some(false) if !tracked.contains(folder) => {
                return refused("an untracked file sits where the target needs a folder")
            }
            _ => {}
        }
    }
    Ok(())
}

/// The metadata and path of one `ls-tree` or `ls-files --stage` record.
fn split_tab(entry: &[u8]) -> Result<(&[u8], &[u8]), Failure> {
    let at = entry
        .iter()
        .position(|byte| *byte == b'\t')
        .ok_or_else(|| Failure::new(CODE, "git listed a record without a path"))?;
    Ok((&entry[..at], &entry[at + 1..]))
}

/// What is at a path, never following a link: `Some(true)` for a folder, `Some(false)` for anything else.
fn entry(path: &Path) -> Option<bool> {
    std::fs::symlink_metadata(path)
        .ok()
        .map(|meta| meta.is_dir())
}

/// Whether a folder is a repository: a `.git` entry of any type, or a plain `HEAD` with `objects` and `refs` folders, as a
/// bare repository holds them.
fn repository(folder: &Path) -> bool {
    entry(&folder.join(".git")).is_some()
        || (entry(&folder.join("HEAD")) == Some(false)
            && entry(&folder.join("objects")) == Some(true)
            && entry(&folder.join("refs")) == Some(true))
}

/// Refuses (`git.nested_repository`) when any folder below the work tree's root, tracked or untracked, ignored or not, is
/// another repository. The walk reads the disk, never follows a link, and skips only the root's own `.git`. A tree too
/// large to walk refuses too.
pub(crate) fn nested_repositories(system: &NodeSystem, tree: &Path) -> Result<(), Failure> {
    if let Some(disk) = system.listing(tree, WALK_LIMIT)? {
        return nested_in(&disk);
    }
    let failed = |error: std::io::Error| Failure::new(CODE, error.to_string());
    let mut pending = vec![tree.to_path_buf()];
    let mut seen = 0;
    while let Some(folder) = pending.pop() {
        if folder != tree && repository(&folder) {
            return Err(Failure::new(
                "git.nested_repository",
                "another repository sits below the work tree",
            ));
        }
        for item in std::fs::read_dir(&folder).map_err(failed)? {
            let item = item.map_err(failed)?;
            seen += 1;
            if seen > WALK_LIMIT {
                return Err(Failure::new(
                    "git.nested_repository",
                    "the work tree is too large to prove it holds no other repository",
                ));
            }
            if folder == tree && item.file_name() == ".git" {
                continue;
            }
            if item.file_type().map_err(failed)?.is_dir() {
                pending.push(item.path());
            }
        }
    }
    Ok(())
}

/// Every entry below a work tree inside an instance, by relative path: whether it is a folder.
type Disk = std::collections::HashMap<Vec<u8>, bool>;

/// The walk of [`nested_repositories`] over an instance's listing: the root's own `.git` and all below it are skipped.
fn nested_in(disk: &Disk) -> Result<(), Failure> {
    let child = |folder: &[u8], name: &[u8]| {
        let mut path = folder.to_vec();
        path.push(b'/');
        path.extend_from_slice(name);
        disk.get(&path).copied()
    };
    for (folder, _) in disk.iter().filter(|(path, folder)| {
        **folder && path.as_slice() != b".git" && !path.starts_with(b".git/")
    }) {
        if child(folder, b".git").is_some()
            || (child(folder, b"HEAD") == Some(false)
                && child(folder, b"objects") == Some(true)
                && child(folder, b"refs") == Some(true))
        {
            return Err(Failure::new(
                "git.nested_repository",
                "another repository sits below the work tree",
            ));
        }
    }
    Ok(())
}

/// A reset or clean refuses a work tree whose state the dirt count could not measure: submodules, and entries marked
/// assume-unchanged or skip-worktree.
fn guard_index(system: &NodeSystem, tree: &Path) -> Result<(), Failure> {
    let staged = system.bytes(CODE, tree, &["ls-files", "-z", "--stage"])?;
    if entries(&staged).any(|entry| entry.starts_with(b"160000 ")) {
        return Err(Failure::new(REFUSED, "the work tree has submodules"));
    }
    let tagged = system.bytes(CODE, tree, &["ls-files", "-z", "-v"])?;
    if entries(&tagged).any(|entry| {
        entry
            .first()
            .is_some_and(|tag| tag.is_ascii_lowercase() || *tag == b'S')
    }) {
        return Err(Failure::new(
            REFUSED,
            "the work tree has assume-unchanged or skip-worktree entries",
        ));
    }
    Ok(())
}

/// Whether a tracked file differs from `HEAD`, in the index or the work tree.
fn dirty(system: &NodeSystem, tree: &Path) -> Result<bool, Failure> {
    let status = system.bytes(
        CODE,
        tree,
        &[
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=no",
            "--ignore-submodules=all",
            "--no-renames",
        ],
    )?;
    let dirty = entries(&status).next().is_some();
    Ok(dirty)
}

/// Untracked files that are not ignored: the count `clean` brings to 0.
fn untracked(system: &NodeSystem, tree: &Path) -> Result<usize, Failure> {
    let listed = system.bytes(
        CODE,
        tree,
        &[
            "ls-files",
            "-z",
            "--others",
            "--exclude-standard",
            "--directory",
            "--no-empty-directory",
        ],
    )?;
    let count = entries(&listed).count();
    Ok(count)
}

/// The commit `HEAD` names, or `None` on a branch with no commit yet.
fn head(system: &NodeSystem, tree: &Path) -> Result<Option<String>, Failure> {
    let ran = system.git(
        LOCAL_SECONDS,
        tree,
        &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
    )?;
    match ran.code {
        Some(0) => Ok(Some(String::from_utf8_lossy(&ran.stdout).trim().to_owned())),
        Some(1) => Ok(None),
        _ => Err(Failure::new(
            CODE,
            format!("rev-parse: {}", ran.stderr.trim()),
        )),
    }
}
