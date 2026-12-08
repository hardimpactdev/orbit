//! `git.checkout`: the branch of one work tree, a detached revision, or one linked work tree, as desired state.

use std::collections::HashSet;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{
    ancestors, below, branch, commit, entries, full_ref, head_branch, invalid, path,
    require_repository, resolve, Failure, NodeSystem, LOCAL_SECONDS,
};

const CODE: &str = "git.checkout_failed";
const REFUSED: &str = "git.checkout_refused";
/// How many entries the walk for another repository may read before it refuses instead.
const WALK_LIMIT: usize = 1_000_000;
/// Maximum lock wait in milliseconds (5 minutes).
const MAX_LOCK_WAIT_MS: u64 = 300_000;

/// A requested change to the checked-out branch.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckoutInput {
    worktree: String,
    /// The branch the work tree must be on. Left out with `detach`, `add` or `remove`.
    #[serde(default, deserialize_with = "crate::given")]
    branch: Option<String>,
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
    destructive: LocalChanges,
    /// The instance and user Git runs as, instead of the Node.
    #[serde(default, deserialize_with = "crate::given")]
    at: Option<crate::At>,
    #[serde(default, deserialize_with = "crate::given")]
    account: Option<crate::HostAccount>,
    #[serde(default)]
    lock_worktree: bool,
    /// A lock file on this host whose exclusive `flock` serializes writers of a guest work tree.
    #[serde(default, deserialize_with = "crate::given")]
    lock_file: Option<String>,
    /// How long (in milliseconds, 1..=300000) to wait for `lock_worktree` or `lock_file` before failing `git.checkout_busy`.
    #[serde(default, deserialize_with = "crate::given")]
    lock_wait_ms: Option<u64>,
    /// The branch and clean checkout revision observed before the locked checkout.
    #[serde(default, deserialize_with = "crate::given")]
    from_checkout: Option<CheckoutRevision>,
    /// The non-root account Git runs as on the Node.
    #[serde(default, deserialize_with = "crate::given")]
    user: Option<crate::HostUser>,
    /// With `start`: the branch is made at `start` even when it exists (`switch --force-create`), carrying local changes or
    /// refused by Git, never discarding them (feature `git.checkout.recreate`).
    #[serde(default)]
    recreate: bool,
    /// With `clean`: the file of ignore patterns that every call reads as `core.excludesFile`, an absolute path (feature
    /// `git.checkout.clean_excludes`).
    #[serde(default, deserialize_with = "crate::given")]
    excludes_file: Option<String>,
    /// Check `HEAD` out detached at this revision, a full object id or a full ref (feature `git.checkout.detach`).
    #[serde(default, deserialize_with = "crate::given")]
    detach: Option<String>,
    /// Make this path a linked work tree of `repository` (feature `git.checkout.worktree`).
    #[serde(default, deserialize_with = "crate::given")]
    add: Option<WorktreeAdd>,
    /// Remove this linked work tree from `repository` (feature `git.checkout.worktree`).
    #[serde(default)]
    remove: Removal,
    /// The repository that owns the linked work tree `remove` drops.
    #[serde(default, deserialize_with = "crate::given")]
    repository: Option<String>,
}

impl CheckoutInput {
    /// Selects the work tree and the branch to check out.
    ///
    /// # Errors
    ///
    /// Returns `git.input_invalid` for an invalid path or branch.
    pub fn on_branch(
        worktree: &str,
        name: &str,
        guest: Option<crate::At>,
    ) -> Result<Self, Failure> {
        path(worktree, "worktree")?;
        branch(name)?;
        Ok(Self {
            worktree: worktree.into(),
            branch: Some(name.into()),
            at: guest,
            ..Self::default()
        })
    }

    /// Starts a missing branch at a full ref or commit ID.
    ///
    /// # Errors
    ///
    /// Returns `git.input_invalid` for an invalid revision.
    pub fn starting_at(mut self, revision: &str) -> Result<Self, Failure> {
        start_revision(revision)?;
        self.start = Some(revision.into());
        Ok(self)
    }

    /// Resets the branch and tracked files to an exact commit.
    ///
    /// # Errors
    ///
    /// Returns `git.input_invalid` for an invalid commit ID.
    pub fn resetting_to(mut self, id: &str) -> Result<Self, Failure> {
        commit(id)?;
        self.reset = Some(id.into());
        self.destructive = LocalChanges::Discard;
        Ok(self)
    }

    /// Moves an existing branch to its start revision if its clean checkout still matches `head`.
    ///
    /// # Errors
    ///
    /// Returns `git.input_invalid` for an invalid previous commit ID.
    pub fn recreating(mut self, name: &str, head: &str) -> Result<Self, Failure> {
        branch(name)?;
        commit(head)?;
        self.recreate = true;
        self.from_checkout = Some(CheckoutRevision {
            branch: name.into(),
            head: head.into(),
        });
        Ok(self)
    }

    /// Removes untracked, non-ignored paths in the selected work tree.
    #[must_use]
    pub fn cleaning(mut self) -> Self {
        self.clean = true;
        self.destructive = LocalChanges::Discard;
        self
    }

    /// Serializes the checkout under a host lock file.
    ///
    /// # Errors
    ///
    /// Returns `git.input_invalid` for an invalid path or wait duration.
    pub fn under_lock(mut self, lock_file: &str, wait_ms: u64) -> Result<Self, Failure> {
        path(lock_file, "lock_file")?;
        if !(1..=MAX_LOCK_WAIT_MS).contains(&wait_ms) {
            return Err(invalid("lock_wait_ms is outside 1..=300000"));
        }
        self.lock_file = Some(lock_file.into());
        self.lock_wait_ms = Some(wait_ms);
        Ok(self)
    }
}

fn start_revision(value: &str) -> Result<&str, Failure> {
    if value.starts_with("refs/") {
        full_ref(value)
    } else {
        commit(value)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckoutRevision {
    branch: String,
    head: String,
}

/// Whether this order drops the linked work tree. The order still sends `remove` as a boolean.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Removal {
    #[default]
    Keep,
    Drop,
}

impl<'de> Deserialize<'de> for Removal {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(if bool::deserialize(deserializer)? {
            Self::Drop
        } else {
            Self::Keep
        })
    }
}

/// Whether local changes give way. The order still sends `destructive` as a boolean.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum LocalChanges {
    #[default]
    Keep,
    Discard,
}

impl<'de> Deserialize<'de> for LocalChanges {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(if bool::deserialize(deserializer)? {
            Self::Discard
        } else {
            Self::Keep
        })
    }
}

/// Whether this order just registered the work tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Registration {
    Existing,
    Created,
}

/// One linked work tree to add, detached at `start`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorktreeAdd {
    /// The repository the work tree links to.
    repository: String,
    /// The commit the work tree detaches at: a full object id or a full ref.
    start: String,
    /// Populate the tracked files. Left out, the work tree is registered and its files stay unchecked.
    #[serde(default)]
    checkout: bool,
}

/// Checks the options of ADR 0271 row 2 against the rest of the order, before anything runs; answers `excludes_file`.
fn row_two(input: &CheckoutInput) -> Result<Option<std::path::PathBuf>, Failure> {
    if input.recreate && (input.start.is_none() || input.rename_from.is_some()) {
        return Err(invalid("recreate needs start and takes no rename_from"));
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

/// Hold the existing work tree directory's inode under the same advisory lock as other checkout writers.
pub(crate) fn checkout_lock(
    tree: &Path,
    wait: Option<Duration>,
) -> Result<crate::Flock<OwnedFd>, Failure> {
    let opened = crate::open_directory(tree)?;
    acquire_lock(opened, wait)
}

/// Hold a host lock file under an exclusive advisory `flock` to serialize writers of a work tree (such as a container workspace).
fn checkout_file_lock(
    lock_path: &Path,
    wait: Option<Duration>,
) -> Result<crate::Flock<OwnedFd>, Failure> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(lock_path)
        .map_err(|error| Failure::new(CODE, format!("lock file: {error}")))?;
    acquire_lock(OwnedFd::from(file), wait)
}

fn acquire_lock(opened: OwnedFd, wait: Option<Duration>) -> Result<crate::Flock<OwnedFd>, Failure> {
    let result = match wait {
        Some(duration) => crate::Flock::lock_wait(opened, duration),
        None => crate::Flock::try_new(opened),
    };
    result.map_err(|error| {
        let code = if error.kind() == std::io::ErrorKind::WouldBlock {
            "git.checkout_busy"
        } else {
            CODE
        };
        Failure::new(code, error.to_string())
    })
}

/// What a checkout answers: the branch, its commit and the changes made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckedOut {
    /// The branch the work tree is on. Absent when `HEAD` is detached, and when a removed work tree is gone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The commit `HEAD` names afterwards. Absent when the work tree was removed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The steps that changed something: switched or renamed, reset, cleaned, detached, added or removed. 0 on a repeat.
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
/// `git.input_invalid`, `git.destructive_not_allowed`, `git.checkout_busy`, `git.checkout_changed`,
/// `git.checkout_refused`, `git.ref_symbolic`, `git.repository_refused` or `git.checkout_failed`.
#[expect(
    clippy::too_many_lines,
    reason = "The checkout modes share the same validation and worktree lock"
)]
pub fn checkout(system: &NodeSystem, input: &CheckoutInput) -> Result<CheckedOut, Failure> {
    let tree = path(&input.worktree, "worktree")?;
    crate::trustable(input.at.as_ref(), &tree)?;
    let system = &system.checkout_account(input.account.as_ref(), input.at.as_ref())?;
    let lock_file = input
        .lock_file
        .as_deref()
        .map(|file| path(file, "lock_file"))
        .transpose()?;
    if input.lock_worktree && lock_file.is_some() {
        return Err(invalid(
            "lock_file and lock_worktree are separate lock modes",
        ));
    }
    if lock_file.is_some() && (input.add.is_some() || input.remove == Removal::Drop) {
        return Err(invalid(
            "lock_file goes only with checkout of an existing work tree",
        ));
    }
    let lock_wait = input
        .lock_wait_ms
        .map(|ms| {
            if !(input.lock_worktree || lock_file.is_some()) {
                return Err(invalid("lock_wait_ms requires lock_worktree or lock_file"));
            }
            if !(1..=MAX_LOCK_WAIT_MS).contains(&ms) {
                return Err(invalid("lock_wait_ms is not 1 to 300000"));
            }
            Ok(Duration::from_millis(ms))
        })
        .transpose()?;
    if let Some(revision) = &input.from_checkout {
        branch(&revision.branch)?;
        commit(&revision.head)?;
        if !(input.lock_worktree || lock_file.is_some())
            || !input.recreate
            || input.clean
            || input.destructive == LocalChanges::Discard
            || input.reset.is_some()
            || input.detach.is_some()
            || input.add.is_some()
            || input.remove == Removal::Drop
            || input
                .start
                .as_deref()
                .is_none_or(|start| commit(start).is_err())
        {
            return Err(invalid(
                "from_checkout needs a locked recreation at a full commit",
            ));
        }
    }
    if input.lock_worktree
        && (input.account.is_none()
            || input.at.is_some()
            || input.add.is_some()
            || input.remove == Removal::Drop)
    {
        return Err(invalid(
            "worktree lock requires an existing host checkout account",
        ));
    }
    let _hold = if input.lock_worktree {
        Some(checkout_lock(&tree, lock_wait)?)
    } else if let Some(lock_path) = &lock_file {
        Some(checkout_file_lock(lock_path, lock_wait)?)
    } else {
        None
    };
    let user;
    let system = if let Some(host_user) = &input.user {
        if input.add.is_some() || input.remove == Removal::Drop {
            return Err(invalid(
                "user goes only with checkout of an existing work tree",
            ));
        }
        user = host_user.apply(system, input.at.as_ref())?;
        &user
    } else {
        system
    };
    if let Some(done) = special(system, input, &tree)? {
        return Ok(done);
    }
    let wanted = branch(
        input
            .branch
            .as_deref()
            .ok_or_else(|| invalid("branch is required"))?,
    )?;
    let start = input.start.as_deref().map(start_revision).transpose()?;
    let rename_from = input.rename_from.as_deref().map(branch).transpose()?;
    let reset = input.reset.as_deref().map(commit).transpose()?;
    let excludes_file = row_two(input)?;
    if (reset.is_some() || input.clean) && input.destructive == LocalChanges::Keep {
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
    // No step runs while another repository sits anywhere below the work tree's root.
    nested_repositories(system, &tree)?;
    // `recreate` reads its destination and its start before anything changes.
    let recreated = recreate_plan(system, &tree, input, wanted, start, reset)?;
    if let Some(revision) = &input.from_checkout {
        let plan = recreated
            .as_ref()
            .ok_or_else(|| invalid("from_checkout needs recreate"))?;
        check_checkout_revision(system, &tree, revision, wanted, plan)?;
    }
    if reset.is_some() || input.clean {
        guard_index(system, &tree)?;
    }
    if let Some(reset) = reset {
        // The reset's target is checked before the switch moves anything.
        guard_tree(system, &tree, reset)?;
    }
    let expected = reset.or_else(|| recreated.as_ref().map(|plan| plan.commit.as_str()));
    let changes = match &recreated {
        Some(plan) => recreate(system, &tree, wanted, plan)?,
        None => switch(system, &tree, wanted, start, rename_from)?,
    };
    after_switch(system, &tree, wanted, reset, expected, input, changes)
}

fn check_checkout_revision(
    system: &NodeSystem,
    tree: &Path,
    revision: &CheckoutRevision,
    wanted: &str,
    plan: &Recreate,
) -> Result<(), Failure> {
    let branch = head_branch(system, CODE, tree)?;
    let head = system.text(CODE, tree, &["rev-parse", "--verify", "HEAD"])?;
    let matches_previous =
        branch.as_deref() == Some(revision.branch.as_str()) && head.trim_end() == revision.head;
    let matches_desired = branch.as_deref() == Some(wanted) && head.trim_end() == plan.commit;
    if !(matches_previous || matches_desired) {
        return Err(Failure::new(
            "git.checkout_changed",
            "the work tree revision changed after inspection",
        ));
    }
    if dirty(system, tree)? {
        return Err(Failure::new(
            "git.checkout_changed",
            "the work tree has tracked changes",
        ));
    }
    Ok(())
}

/// Resets and cleans after the switch, then reads the branch back.
fn after_switch(
    system: &NodeSystem,
    tree: &Path,
    wanted: &str,
    reset: Option<&str>,
    expected: Option<&str>,
    input: &CheckoutInput,
    mut changes: u32,
) -> Result<CheckedOut, Failure> {
    if let Some(reset) = reset {
        if head(system, tree)?.as_deref() != Some(reset) || dirty(system, tree)? {
            guard_tree(system, tree, reset)?;
            system.text(
                CODE,
                tree,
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
        if dirty(system, tree)? {
            return Err(Failure::new(CODE, "tracked files differ after the reset"));
        }
    }
    if input.clean && untracked(system, tree)? > 0 {
        system.text(CODE, tree, &["clean", "--quiet", "--force", "-d", "--"])?;
        if untracked(system, tree)? > 0 {
            return Err(Failure::new(CODE, "untracked files remain after clean"));
        }
        changes += 1;
    }
    let after = head_branch(system, CODE, tree)?;
    let head = head(system, tree)?.ok_or_else(|| Failure::new(CODE, "the branch has no commit"))?;
    if after.as_deref() != Some(wanted)
        || resolve(system, CODE, tree, &format!("refs/heads/{wanted}"))?.as_deref()
            != Some(head.as_str())
        || expected.is_some_and(|commit| commit != head)
    {
        return Err(Failure::new(
            CODE,
            "the work tree does not read back as asked",
        ));
    }
    Ok(CheckedOut {
        branch: Some(wanted.to_owned()),
        head: Some(head),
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

/// What `recreate` read before any change: the start as given, its commit, and whether the order is a repeat.
struct Recreate {
    start: String,
    commit: String,
    repeat: bool,
}

/// Without `recreate`, nothing. Otherwise reads `recreate`'s destination ref first, whichever branch is current: a symbolic one, dangling or not, refuses
/// `git.ref_symbolic`. Then peels `start`, a full ref or an object id, to its commit, and refuses a `reset` to any other
/// commit with `git.input_invalid`.
fn recreate_plan(
    system: &NodeSystem,
    tree: &Path,
    input: &CheckoutInput,
    wanted: &str,
    start: Option<&str>,
    reset: Option<&str>,
) -> Result<Option<Recreate>, Failure> {
    let (true, Some(start)) = (input.recreate, start) else {
        return Ok(None);
    };
    let destination = resolve(system, CODE, tree, &format!("refs/heads/{wanted}"))?;
    if start.starts_with("refs/") {
        resolve(system, CODE, tree, start)?
            .ok_or_else(|| Failure::new(CODE, "start names no ref"))?;
    }
    let peeled = format!("{start}^{{commit}}");
    let ran = system.git(
        LOCAL_SECONDS,
        tree,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &peeled,
        ],
    )?;
    if ran.code != Some(0) {
        return Err(Failure::new(CODE, "start names no commit"));
    }
    let commit = String::from_utf8_lossy(&ran.stdout).trim().to_owned();
    if reset.is_some_and(|reset| reset != commit) {
        return Err(invalid(
            "recreate with a reset to another commit than start",
        ));
    }
    let repeat = head_branch(system, CODE, tree)?.as_deref() == Some(wanted)
        && destination.as_deref() == Some(commit.as_str());
    Ok(Some(Recreate {
        start: start.to_owned(),
        commit,
        repeat,
    }))
}

/// `recreate`: puts `HEAD` on the branch made again at `start` with `switch --force-create`, as main's `checkout -B`: no
/// `--no-track`, so a remote-tracking start sets the upstream as Git's own default does. A repeat, `HEAD` on the branch at
/// `start`'s commit, answers 0. Local changes carry over or Git refuses; nothing discards them.
fn recreate(
    system: &NodeSystem,
    tree: &Path,
    wanted: &str,
    plan: &Recreate,
) -> Result<u32, Failure> {
    if plan.repeat {
        return Ok(0);
    }
    guard_tree(system, tree, &plan.commit)?;
    system.text(
        CODE,
        tree,
        &[
            "switch",
            "--quiet",
            "--no-guess",
            "--force-create",
            wanted,
            "--end-of-options",
            &plan.start,
        ],
    )?;
    Ok(1)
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

/// `detach`, `add` or `remove`, each an order of its own. `None` when the order is a branch checkout, which then runs as
/// before.
fn special(
    system: &NodeSystem,
    input: &CheckoutInput,
    tree: &Path,
) -> Result<Option<CheckedOut>, Failure> {
    let chosen = u8::from(input.detach.is_some())
        + u8::from(input.add.is_some())
        + u8::from(input.remove == Removal::Drop);
    if chosen == 0 {
        if input.repository.is_some() {
            return Err(invalid("repository goes only with remove"));
        }
        return Ok(None);
    }
    if chosen > 1 {
        return Err(invalid("detach, add and remove are separate orders"));
    }
    if input.branch.is_some()
        || input.start.is_some()
        || input.rename_from.is_some()
        || input.reset.is_some()
        || input.clean
        || input.recreate
        || input.excludes_file.is_some()
    {
        return Err(invalid(
            "detach, add and remove take none of branch, start, rename_from, reset, clean, recreate or excludes_file",
        ));
    }
    let system = &system.targeted(input.at.as_ref(), None)?;
    if let Some(revision) = input.detach.as_deref() {
        return detach(system, tree, revision, input.destructive).map(Some);
    }
    if let Some(add) = &input.add {
        if input.repository.is_some() {
            return Err(invalid("add takes its repository inside add"));
        }
        return worktree_add(system, tree, add, input.destructive, input.at.as_ref()).map(Some);
    }
    let repository = input
        .repository
        .as_deref()
        .ok_or_else(|| invalid("remove names the repository"))?;
    worktree_remove(
        system,
        tree,
        repository,
        input.destructive,
        input.at.as_ref(),
    )
    .map(Some)
}

/// Puts `HEAD` on `revision` with no branch. A repeat, already detached at that commit, answers 0. No ref moves. With
/// `destructive`, tracked changes give way, as `checkout --force --detach` does, after the same collision guards as a
/// switch; without it a change Git cannot carry refuses and nothing moves.
fn detach(
    system: &NodeSystem,
    tree: &Path,
    revision: &str,
    local: LocalChanges,
) -> Result<CheckedOut, Failure> {
    require_repository(system, CODE, tree, crate::Kind::WorkTree)?;
    nested_repositories(system, tree)?;
    let commit = peel(system, tree, revision)?;
    let tips = ref_tips(system, tree)?;
    let already = head_branch(system, CODE, tree)?.is_none()
        && head(system, tree)?.as_deref() == Some(commit.as_str());
    let mut changes = 0;
    if already {
        if local == LocalChanges::Discard && dirty(system, tree)? {
            guard_index(system, tree)?;
            guard_tree(system, tree, &commit)?;
            reset_hard(system, tree, &commit)?;
            changes = 1;
        }
    } else {
        guard_tree(system, tree, &commit)?;
        if local == LocalChanges::Discard {
            guard_index(system, tree)?;
            system.text(
                CODE,
                tree,
                &[
                    "checkout",
                    "--quiet",
                    "--force",
                    "--detach",
                    "--no-recurse-submodules",
                    "--end-of-options",
                    &commit,
                ],
            )?;
        } else {
            system.text(
                CODE,
                tree,
                &[
                    "switch",
                    "--quiet",
                    "--detach",
                    "--no-guess",
                    "--no-recurse-submodules",
                    "--end-of-options",
                    &commit,
                ],
            )?;
        }
        changes = 1;
    }
    if head_branch(system, CODE, tree)?.is_some()
        || head(system, tree)?.as_deref() != Some(commit.as_str())
    {
        return Err(Failure::new(CODE, "HEAD is not detached at the revision"));
    }
    if ref_tips(system, tree)? != tips {
        return Err(Failure::new(CODE, "a ref moved"));
    }
    if local == LocalChanges::Discard && dirty(system, tree)? {
        return Err(Failure::new(CODE, "tracked files differ after the detach"));
    }
    Ok(CheckedOut {
        branch: None,
        head: Some(commit),
        changes,
    })
}

/// The commit `revision` names: a full ref, resolved one level and peeled, or a full object id peeled to a commit.
fn peel(system: &NodeSystem, tree: &Path, revision: &str) -> Result<String, Failure> {
    let named = if revision.starts_with("refs/") {
        let reference = full_ref(revision)?;
        resolve(system, CODE, tree, reference)?
            .ok_or_else(|| Failure::new(CODE, "the revision names no ref"))?
    } else {
        commit(revision)?.to_owned()
    };
    let peeled = format!("{named}^{{commit}}");
    let ran = system.git(
        LOCAL_SECONDS,
        tree,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &peeled,
        ],
    )?;
    if ran.code != Some(0) {
        return Err(Failure::new(CODE, "the revision names no commit"));
    }
    Ok(String::from_utf8_lossy(&ran.stdout).trim().to_owned())
}

fn reset_hard(system: &NodeSystem, tree: &Path, commit: &str) -> Result<(), Failure> {
    system.text(
        CODE,
        tree,
        &[
            "reset",
            "--quiet",
            "--hard",
            "--no-recurse-submodules",
            "--end-of-options",
            commit,
        ],
    )?;
    Ok(())
}

/// Registers `tree` as a linked work tree of `add.repository`, detached at `add.start`. An existing registration at that
/// commit answers 0 only when the live git directory is that registration's administrative directory, and the common
/// directory and registration backlink name this repository. No other work tree is added or removed, and no ref moves.
/// With `checkout`, the tracked files are populated after the same guards as a switch. A failure after this order created
/// the registration removes it when that registration can be shown to be the new one. When that recovery cannot finish
/// safely, the error names it. A failed removal is returned.
fn worktree_add(
    system: &NodeSystem,
    tree: &Path,
    add: &WorktreeAdd,
    local: LocalChanges,
    at: Option<&crate::At>,
) -> Result<CheckedOut, Failure> {
    let repository = path(&add.repository, "repository")?;
    crate::trustable(at, &repository)?;
    require_repository(system, CODE, &repository, crate::Kind::Repository)?;
    if repository == tree {
        return Err(invalid("add names a path other than the repository"));
    }
    let commit = peel(system, &repository, &add.start)?;
    let tips = ref_tips(system, &repository)?;
    let listed = worktree_list(system, &repository)?;
    let target = tree.as_os_str().as_encoded_bytes();
    let others = listed
        .iter()
        .filter(|entry| entry.path != target)
        .cloned()
        .collect::<Vec<_>>();
    let found = listed.iter().find(|entry| entry.path == target);
    let registration = if found.is_none() {
        if system.exists(CODE, tree)? {
            return Err(Failure::new(
                REFUSED,
                "the path exists and is not a work tree of the repository",
            ));
        }
        let path = tree.display().to_string();
        system.text(
            CODE,
            &repository,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                "--no-checkout",
                "--",
                &path,
                &commit,
            ],
        )?;
        Registration::Created
    } else if found.is_some_and(|entry| !at_commit(entry, &commit)) {
        return Err(Failure::new(
            REFUSED,
            "the work tree is registered at another commit or on a branch",
        ));
    } else {
        Registration::Existing
    };
    let registered = match registration {
        Registration::Created => created_registration(system, &repository, tree, &listed)?,
        Registration::Existing => found
            .map(|entry| entry.admin.clone())
            .ok_or_else(|| Failure::new(CODE, "the work tree does not read back as asked"))?,
    };
    let settled = (|| {
        let mut changes = match registration {
            Registration::Created => 1,
            Registration::Existing => 0,
        };
        prove_linked(system, &repository, tree, &registered)?;
        if add.checkout && populate_tracked(system, tree, &commit, registration, local)? {
            changes = 1;
        }
        let after = worktree_list(system, &repository)?;
        let recorded = after.iter().find(|entry| entry.path == target);
        let rest = after
            .iter()
            .filter(|entry| entry.path != target)
            .cloned()
            .collect::<Vec<_>>();
        if recorded.is_none_or(|entry| !at_commit(entry, &commit))
            || recorded.is_some_and(|entry| !same_place(system, &entry.admin, &registered))
            || rest != others
            || ref_tips(system, &repository)? != tips
        {
            return Err(Failure::new(
                CODE,
                "the work tree does not read back as asked",
            ));
        }
        if add.checkout && tracked_differs(system, tree)? {
            return Err(Failure::new(CODE, "tracked files differ after the add"));
        }
        Ok(CheckedOut {
            branch: None,
            head: Some(commit),
            changes,
        })
    })();
    match registration {
        Registration::Created => rollback_created(system, &repository, tree, &registered, settled),
        Registration::Existing => settled,
    }
}

/// Returns `settled` when it succeeded or this order created nothing. When it failed after this order created the
/// registration, removes that registration and returns the removal's failure if the removal fails.
fn rollback_created(
    system: &NodeSystem,
    repository: &Path,
    tree: &Path,
    admin: &Path,
    settled: Result<CheckedOut, Failure>,
) -> Result<CheckedOut, Failure> {
    let Err(error) = settled else {
        return settled;
    };
    remove_created(system, repository, tree, admin)?;
    Err(error)
}

/// The administrative directory of the registration this order just added at `tree`.
///
/// A read or identity failure of that registration removes it when it can be shown to be new. Older registrations stay.
/// When that recovery cannot finish safely, the error names the unfinished recovery.
fn created_registration(
    system: &NodeSystem,
    repository: &Path,
    tree: &Path,
    before: &[Listed],
) -> Result<PathBuf, Failure> {
    listed_created(system, repository, tree, before)
        .map_err(|error| recover_created(system, repository, tree, before, error))
}

/// The owner's listed record for `tree` whose administrative directory was not already registered.
fn listed_created(
    system: &NodeSystem,
    repository: &Path,
    tree: &Path,
    before: &[Listed],
) -> Result<PathBuf, Failure> {
    let target = tree.as_os_str().as_encoded_bytes();
    let mut created = worktree_list(system, repository)?
        .into_iter()
        .filter(|entry| {
            entry.path == target
                && !before
                    .iter()
                    .any(|old| same_place(system, &old.admin, &entry.admin))
        });
    match (created.next(), created.next()) {
        (Some(entry), None) => Ok(entry.admin),
        _ => Err(Failure::new(
            CODE,
            "the registration this order created cannot be read",
        )),
    }
}

/// Removes the registration this order just added after the first read failed to name it. Returns that read's failure
/// when the removal is shown. When the new registration cannot be told from an older one, or the removal cannot be
/// finished, returns that unfinished recovery.
fn recover_created(
    system: &NodeSystem,
    repository: &Path,
    tree: &Path,
    before: &[Listed],
    error: Failure,
) -> Failure {
    let admin = match fresh_admin(system, repository, tree, before) {
        Ok(admin) => admin,
        Err(blocked) => return unfinished(&blocked),
    };
    if let Err(removal) = remove_fresh(system, repository, tree, &admin, before) {
        return unfinished(&removal);
    }
    error
}

/// The failure that says recovery of the new registration could not safely finish.
fn unfinished(recovery: &Failure) -> Failure {
    Failure::new(
        CODE,
        format!(
            "recovery of the registration this order created could not safely finish: {}",
            recovery.detail
        ),
    )
}

/// The administrative directory `tree`'s gitdir file names, when it is one new registration of `repository` and the only
/// one whose backlink names `tree`.
fn fresh_admin(
    system: &NodeSystem,
    repository: &Path,
    tree: &Path,
    before: &[Listed],
) -> Result<PathBuf, Failure> {
    let admin = linked_admin(system, tree)?;
    let admin_canon = system.canonical(CODE, &admin)?;
    let folder = absolute(
        system,
        repository,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?
    .join("worktrees");
    let folder_canon = system.canonical(CODE, &folder)?;
    if admin_canon.parent() != Some(folder_canon.as_path()) {
        return Err(Failure::new(
            CODE,
            "the live gitdir is not a registration of this repository",
        ));
    }
    kept_apart(system, &admin, before)?;
    let back = admin_backlink(system, &admin)?;
    if !same_place(system, &back, &tree.join(".git")) {
        return Err(Failure::new(
            CODE,
            "the registration backlink does not name this work tree",
        ));
    }
    let owners = owners_of(system, &folder, tree)?;
    if owners.len() != 1 || !same_place(system, &owners[0], &admin) {
        return Err(Failure::new(
            CODE,
            "the registration this order created is not the only new one",
        ));
    }
    Ok(admin)
}

/// The administrative directory named by the work tree's `.git` gitdir file.
fn linked_admin(system: &NodeSystem, tree: &Path) -> Result<PathBuf, Failure> {
    let line = registration_line(system, &tree.join(".git"))?;
    let line = line.trim();
    let Some(rest) = line.strip_prefix("gitdir:") else {
        return Err(Failure::new(CODE, "the work tree has no gitdir"));
    };
    let rest = rest.trim();
    if rest.is_empty() || rest.contains('\n') || rest.contains('\0') {
        return Err(Failure::new(CODE, "the work tree has no gitdir"));
    }
    let path = Path::new(rest);
    Ok(if path.is_absolute() {
        path.to_path_buf()
    } else {
        tree.join(path)
    })
}

/// Fails when `admin` is an older registration, or an older registration cannot be compared with it.
fn kept_apart(system: &NodeSystem, admin: &Path, before: &[Listed]) -> Result<(), Failure> {
    for old in before {
        if old.admin.as_os_str().is_empty() {
            return Err(Failure::new(
                CODE,
                "an older registration could not be compared",
            ));
        }
        match (
            system.canonical(CODE, admin),
            system.canonical(CODE, &old.admin),
        ) {
            (Ok(left), Ok(right)) if left == right => {
                return Err(Failure::new(
                    CODE,
                    "the live gitdir is a registration that was already there",
                ));
            }
            (Ok(_), Ok(_)) => {}
            _ => {
                return Err(Failure::new(
                    CODE,
                    "an older registration could not be compared",
                ));
            }
        }
    }
    Ok(())
}

/// The path recorded in `admin`'s gitdir file, relative to `admin` when it is not absolute.
fn admin_backlink(system: &NodeSystem, admin: &Path) -> Result<PathBuf, Failure> {
    let back = registration_line(system, &admin.join("gitdir"))?;
    let back = back.trim();
    if back.is_empty() || back.contains('\n') || back.contains('\0') {
        return Err(Failure::new(
            CODE,
            "the registration backlink does not name this work tree",
        ));
    }
    let path = Path::new(back);
    Ok(if path.is_absolute() {
        path.to_path_buf()
    } else {
        admin.join(path)
    })
}

/// Administrative directories directly under `folder` whose gitdir names `tree`. A child that cannot be read fails the
/// scan, so an unread registration is never treated as absent.
fn owners_of(system: &NodeSystem, folder: &Path, tree: &Path) -> Result<Vec<PathBuf>, Failure> {
    let mut found = Vec::new();
    for name in system.names(CODE, folder)? {
        let admin = folder.join(std::ffi::OsStr::from_bytes(&name));
        if registration_names(system, &admin, tree)? {
            found.push(admin);
        }
    }
    Ok(found)
}

/// Whether `admin`'s gitdir names `tree`, by the recorded bytes or by the same place once links resolve.
fn registration_names(system: &NodeSystem, admin: &Path, tree: &Path) -> Result<bool, Failure> {
    let Some(path) = registration_path(system, admin)? else {
        return Err(Failure::new(
            CODE,
            "a registration of this repository could not be read",
        ));
    };
    if path.as_slice() == tree.as_os_str().as_encoded_bytes() {
        return Ok(true);
    }
    let path = PathBuf::from(std::ffi::OsStr::from_bytes(&path));
    let path = if path.is_absolute() {
        path
    } else {
        admin.join(path)
    };
    match (system.canonical(CODE, &path), system.canonical(CODE, tree)) {
        (Ok(found), Ok(asked)) => Ok(found == asked),
        _ => Err(Failure::new(
            CODE,
            "a registration of this repository could not be read",
        )),
    }
}

/// Drops the registration at `tree` whose administrative directory is `admin`. The live git directory must be `admin`
/// when the path exists. Afterwards that directory is gone and every older registration is still there.
fn remove_fresh(
    system: &NodeSystem,
    repository: &Path,
    tree: &Path,
    admin: &Path,
    before: &[Listed],
) -> Result<(), Failure> {
    if system.exists(CODE, tree)? {
        let live = absolute(system, tree, &["rev-parse", "--absolute-git-dir"])?;
        if !same_place(system, &live, admin) {
            return Err(Failure::new(
                CODE,
                "the live gitdir is not the registration this order created",
            ));
        }
    }
    let path = tree.display().to_string();
    system.text(
        CODE,
        repository,
        &["worktree", "remove", "--force", "--", &path],
    )?;
    if system.exists(CODE, admin)? {
        return Err(Failure::new(
            CODE,
            "the registration this order created is still there",
        ));
    }
    for old in before {
        if !system.exists(CODE, &old.admin)? {
            return Err(Failure::new(CODE, "an older registration is gone"));
        }
    }
    Ok(())
}

/// Populates tracked files after a work tree is registered. Answers whether anything changed. A failure returns to the
/// caller, which removes a registration this order just created and returns that removal when it fails.
fn populate_tracked(
    system: &NodeSystem,
    tree: &Path,
    commit: &str,
    registration: Registration,
    local: LocalChanges,
) -> Result<bool, Failure> {
    require_repository(system, CODE, tree, crate::Kind::WorkTree)?;
    nested_repositories(system, tree)?;
    guard_tree(system, tree, commit)?;
    if !tracked_differs(system, tree)? {
        return Ok(false);
    }
    if registration == Registration::Existing && local == LocalChanges::Keep {
        return Err(Failure::new(
            REFUSED,
            "the work tree has local changes and destructive is not set",
        ));
    }
    if registration == Registration::Created {
        system.text(
            CODE,
            tree,
            &[
                "checkout",
                "--quiet",
                "--detach",
                "--no-recurse-submodules",
                "--end-of-options",
                "HEAD",
            ],
        )?;
    } else {
        reset_hard(system, tree, commit)?;
    }
    nested_repositories(system, tree)?;
    Ok(true)
}

/// Drops the linked work tree at `tree` from `repository`. A path that is already unregistered and absent answers 0. The
/// repository's own work tree, every other registration and every branch tip stay. `destructive` removes a work tree Git
/// would otherwise keep for local changes.
fn worktree_remove(
    system: &NodeSystem,
    tree: &Path,
    repository: &str,
    local: LocalChanges,
    at: Option<&crate::At>,
) -> Result<CheckedOut, Failure> {
    let repository = path(repository, "repository")?;
    crate::trustable(at, &repository)?;
    require_repository(system, CODE, &repository, crate::Kind::Repository)?;
    if repository == tree {
        return Err(Failure::new(
            REFUSED,
            "remove does not drop the repository itself",
        ));
    }
    let tips = ref_tips(system, &repository)?;
    let listed = worktree_list(system, &repository)?;
    let target = tree.as_os_str().as_encoded_bytes();
    let others: Vec<Listed> = listed
        .iter()
        .filter(|entry| entry.path != target)
        .cloned()
        .collect();
    let Some(found) = listed.iter().find(|entry| entry.path == target) else {
        if system.exists(CODE, tree)? {
            return Err(Failure::new(
                REFUSED,
                "the path exists and is not a work tree of the repository",
            ));
        }
        return Ok(CheckedOut {
            branch: None,
            head: None,
            changes: 0,
        });
    };
    if main_worktree(system, &repository)?.is_some_and(|main| main == tree) {
        return Err(Failure::new(
            REFUSED,
            "remove does not drop the repository's own work tree",
        ));
    }
    prove_linked(system, &repository, tree, &found.admin)?;
    let path = tree.display().to_string();
    let args: &[&str] = if local == LocalChanges::Discard {
        &["worktree", "remove", "--force", "--", &path]
    } else {
        &["worktree", "remove", "--", &path]
    };
    system.text(CODE, &repository, args)?;
    let after = worktree_list(system, &repository)?;
    if after.iter().any(|entry| entry.path == target)
        || after != others
        || ref_tips(system, &repository)? != tips
    {
        return Err(Failure::new(
            CODE,
            "the work tree does not read back as removed",
        ));
    }
    Ok(CheckedOut {
        branch: None,
        head: None,
        changes: 1,
    })
}

/// Drops the registration this order just added. Its listed administrative directory must still be `admin`, and when the
/// path exists the live git directory must be that same directory. Afterwards that registration is gone. A failed check
/// or a failed removal is returned.
fn remove_created(
    system: &NodeSystem,
    repository: &Path,
    tree: &Path,
    admin: &Path,
) -> Result<(), Failure> {
    let target = tree.as_os_str().as_encoded_bytes();
    let listed = worktree_list(system, repository)?;
    let matched = listed
        .iter()
        .filter(|entry| entry.path == target)
        .collect::<Vec<_>>();
    if matched.len() != 1
        || matched
            .first()
            .is_none_or(|entry| !same_place(system, &entry.admin, admin))
    {
        return Err(Failure::new(
            CODE,
            "the registration this order created is not the one registered",
        ));
    }
    if system.exists(CODE, tree)? {
        let live = absolute(system, tree, &["rev-parse", "--absolute-git-dir"])?;
        if !same_place(system, &live, admin) {
            return Err(Failure::new(
                CODE,
                "the live gitdir is not the registration this order created",
            ));
        }
    }
    let path = tree.display().to_string();
    system.text(
        CODE,
        repository,
        &["worktree", "remove", "--force", "--", &path],
    )?;
    if system.exists(CODE, admin)? {
        return Err(Failure::new(
            CODE,
            "the registration this order created is still there",
        ));
    }
    if worktree_list(system, repository)?
        .iter()
        .any(|entry| entry.path == target || same_place(system, &entry.admin, admin))
    {
        return Err(Failure::new(
            CODE,
            "the registration this order created is still registered",
        ));
    }
    Ok(())
}

/// Whether tracked files differ from `HEAD`.
fn tracked_differs(system: &NodeSystem, tree: &Path) -> Result<bool, Failure> {
    let ran = system.git(LOCAL_SECONDS, tree, &["diff-index", "--quiet", "HEAD"])?;
    match ran.code {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => Err(Failure::new(
            CODE,
            format!("diff-index: {}", ran.stderr.trim()),
        )),
    }
}

/// Every `refs/heads` tip, so a later read can prove none moved.
fn ref_tips(system: &NodeSystem, repository: &Path) -> Result<Vec<u8>, Failure> {
    system.bytes(
        CODE,
        repository,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads",
        ],
    )
}

/// The work tree `rev-parse --show-toplevel` names, when the repository has one.
fn main_worktree(system: &NodeSystem, repository: &Path) -> Result<Option<PathBuf>, Failure> {
    let ran = system.git(LOCAL_SECONDS, repository, &["rev-parse", "--show-toplevel"])?;
    match ran.code {
        Some(0) => Ok(Some(PathBuf::from(
            String::from_utf8_lossy(&ran.stdout).trim(),
        ))),
        Some(128) => Ok(None),
        _ => Err(Failure::new(
            CODE,
            format!("rev-parse: {}", ran.stderr.trim()),
        )),
    }
}

/// One registered work tree, in `worktree list --porcelain -z` order.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Listed {
    path: Vec<u8>,
    /// The administrative directory of this registration, as the owner lists it.
    admin: PathBuf,
    recorded: Recorded,
}

/// A work tree that has a commit, or the bare repository's main record, which Git lists with `bare` and no `HEAD`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Recorded {
    Tree { head: String, detached: bool },
    Bare,
}

/// Whether `entry` is a linked work tree detached at `commit`.
fn at_commit(entry: &Listed, commit: &str) -> bool {
    matches!(
        &entry.recorded,
        Recorded::Tree {
            head,
            detached: true,
        } if head == commit
    )
}

fn worktree_list(system: &NodeSystem, repository: &Path) -> Result<Vec<Listed>, Failure> {
    let bytes = system.bytes(CODE, repository, &["worktree", "list", "--porcelain", "-z"])?;
    let mut listed = Vec::new();
    for record in bytes
        .split(|byte| *byte == 0)
        .collect::<Vec<_>>()
        .split(|field| field.is_empty())
    {
        if record.is_empty() {
            continue;
        }
        let mut path = None;
        let mut head = None;
        let mut detached = false;
        let mut bare = false;
        for field in record {
            if let Some(value) = field.strip_prefix(b"worktree ") {
                path = Some(value.to_vec());
            } else if let Some(value) = field.strip_prefix(b"HEAD ") {
                head = Some(String::from_utf8_lossy(value).into_owned());
            } else if *field == b"detached" {
                detached = true;
            } else if *field == b"bare" {
                bare = true;
            }
        }
        let Some(path) = path else {
            return Err(Failure::new(CODE, "git listed a work tree without a path"));
        };
        let recorded = match (head, bare) {
            (Some(head), false) => Recorded::Tree { head, detached },
            (None, true) => Recorded::Bare,
            _ => {
                return Err(Failure::new(
                    CODE,
                    "git listed a work tree record it could not read",
                ))
            }
        };
        listed.push(Listed {
            path,
            admin: PathBuf::new(),
            recorded,
        });
    }
    attach_admins(system, repository, &mut listed)?;
    Ok(listed)
}

/// Binds each listed record to the administrative directory the owner registered for it. The main record is the
/// repository's git directory. Each linked record is the `worktrees` child whose `gitdir` file names that path.
fn attach_admins(
    system: &NodeSystem,
    repository: &Path,
    listed: &mut [Listed],
) -> Result<(), Failure> {
    let Some((main, linked_listed)) = listed.split_first_mut() else {
        return Err(Failure::new(
            CODE,
            "git listed a work tree record it could not read",
        ));
    };
    main.admin = absolute(system, repository, &["rev-parse", "--absolute-git-dir"])?;
    let common = absolute(
        system,
        repository,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let mut linked = linked_registrations(system, &common)?;
    if linked_listed.len() != linked.len() {
        return Err(Failure::new(
            CODE,
            "git listed a work tree record it could not read",
        ));
    }
    let unread = || {
        Err(Failure::new(
            CODE,
            "git listed a work tree record it could not read",
        ))
    };
    let in_order = linked_listed
        .iter()
        .zip(&linked)
        .all(|(entry, (_, path))| entry.path == *path);
    if in_order {
        for (entry, (admin, _)) in linked_listed.iter_mut().zip(linked) {
            entry.admin = admin;
        }
        return Ok(());
    }
    if repeated(linked_listed.iter().map(|entry| entry.path.clone()))
        || repeated(linked.iter().map(|(_, path)| path.clone()))
    {
        return unread();
    }
    for entry in linked_listed.iter_mut() {
        let Some(index) = linked.iter().position(|(_, path)| path == &entry.path) else {
            return unread();
        };
        entry.admin = linked.swap_remove(index).0;
    }
    Ok(())
}

/// Linked registrations under `common`, in directory order: each administrative directory and the work tree path its
/// `gitdir` file names. A child Git cannot read is left out, as Git leaves it out of `worktree list`.
fn linked_registrations(
    system: &NodeSystem,
    common: &Path,
) -> Result<Vec<(PathBuf, Vec<u8>)>, Failure> {
    let folder = common.join("worktrees");
    let mut linked = Vec::new();
    for name in system.names(CODE, &folder)? {
        let admin = folder.join(std::ffi::OsStr::from_bytes(&name));
        let Some(path) = registration_path(system, &admin)? else {
            continue;
        };
        linked.push((admin, path));
    }
    Ok(linked)
}

/// The work tree path named by `admin`'s `gitdir` file, or `None` when that file is missing or not a work tree path.
fn registration_path(system: &NodeSystem, admin: &Path) -> Result<Option<Vec<u8>>, Failure> {
    let bytes = match system.read_file(CODE, &admin.join("gitdir"))? {
        crate::PlainRead::Bytes(bytes) => bytes,
        crate::PlainRead::Unreadable => return Ok(None),
    };
    let end = bytes
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map_or(0, |index| index + 1);
    Ok(bytes[..end]
        .strip_suffix(b"/.git")
        .filter(|path| !path.is_empty())
        .map(<[u8]>::to_vec))
}

/// One absolute path Git printed. A failure is this checkout's own, not a refusal that the path is someone else's tree.
fn absolute(system: &NodeSystem, at: &Path, args: &[&str]) -> Result<PathBuf, Failure> {
    let text = system.text(CODE, at, args)?;
    let line = text.trim();
    if line.is_empty() || line.contains('\n') {
        return Err(Failure::new(CODE, "rev-parse answered no path"));
    }
    Ok(PathBuf::from(line))
}

/// Whether `paths` names any path more than once.
fn repeated(paths: impl Iterator<Item = Vec<u8>>) -> bool {
    let mut seen = HashSet::new();
    for path in paths {
        if !seen.insert(path) {
            return true;
        }
    }
    false
}

/// The live work tree at `tree` belongs to `repository` and its git directory is `registered`, the owner's administrative
/// directory for this registration. The common directory and the registration backlink must name each other as well. A
/// missing path or another checkout refuses `git.checkout_refused` and nothing is changed.
fn prove_linked(
    system: &NodeSystem,
    repository: &Path,
    tree: &Path,
    registered: &Path,
) -> Result<(), Failure> {
    let refused = || Failure::new(REFUSED, "the path is not this repository's work tree");
    let common = git_path(
        system,
        repository,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let live_git = git_path(system, tree, &["rev-parse", "--absolute-git-dir"])?;
    let live_common = git_path(
        system,
        tree,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    if !same_place(system, &live_common, &common) {
        return Err(refused());
    }
    let git_file = tree.join(".git");
    let shown = git_file.display().to_string();
    let resolved = git_path(
        system,
        repository,
        &["rev-parse", "--resolve-git-dir", &shown],
    )?;
    if !same_place(system, &resolved, &live_git) {
        return Err(refused());
    }
    let private_common = git_path(
        system,
        &live_git,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    if !same_place(system, &private_common, &common) {
        return Err(refused());
    }
    let back = registration_line(system, &live_git.join("gitdir"))?;
    let back = back.trim();
    if back.is_empty() {
        return Err(refused());
    }
    let back = if Path::new(back).is_absolute() {
        PathBuf::from(back)
    } else {
        live_git.join(back)
    };
    if !same_place(system, &back, &git_file) {
        return Err(refused());
    }
    if !same_place(system, &live_git, registered) {
        return Err(refused());
    }
    Ok(())
}

/// One absolute path Git printed. A non-zero exit means the path is not this repository's work tree.
fn git_path(system: &NodeSystem, at: &Path, args: &[&str]) -> Result<PathBuf, Failure> {
    let ran = system.git(LOCAL_SECONDS, at, args)?;
    if ran.code != Some(0) {
        return Err(Failure::new(
            REFUSED,
            "the path is not this repository's work tree",
        ));
    }
    let text = String::from_utf8(ran.stdout)
        .map_err(|_| Failure::new(CODE, "rev-parse answered bytes that are not UTF-8"))?;
    let line = text.trim();
    if line.is_empty() || line.contains('\n') {
        return Err(Failure::new(CODE, "rev-parse answered no path"));
    }
    Ok(PathBuf::from(line))
}

/// Whether two paths are the same file or folder once every link is resolved.
fn same_place(system: &NodeSystem, left: &Path, right: &Path) -> bool {
    match (system.canonical(CODE, left), system.canonical(CODE, right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// One line of a work tree's registration file. A path that is not a plain file refuses.
fn registration_line(system: &NodeSystem, file: &Path) -> Result<String, Failure> {
    let bytes = match system.read_file(CODE, file)? {
        crate::PlainRead::Bytes(bytes) => bytes,
        crate::PlainRead::Unreadable => {
            return Err(Failure::new(
                REFUSED,
                "the path is not this repository's work tree",
            ))
        }
    };
    String::from_utf8(bytes).map_err(|_| Failure::new(CODE, "a work tree file is not UTF-8"))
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

#[cfg(test)]
mod lock_tests {
    use std::path::Path;
    use std::time::{Duration, Instant};

    use serde_json::json;

    fn git(at: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("/usr/bin/git")
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .arg("-C")
            .arg(at)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .expect("utf-8")
            .trim()
            .to_owned()
    }

    #[test]
    fn checkout_lock_releases_even_if_a_child_inherited_the_descriptor() {
        let tree = tempfile::tempdir().expect("scratch");
        let held = super::checkout_lock(tree.path(), None).expect("free lock");
        // A process forked by another thread shares this open file description until it execs.
        let _inherited = held.try_clone().expect("duplicate descriptor");
        assert_eq!(
            super::checkout_lock(tree.path(), None)
                .expect_err("held")
                .code,
            "git.checkout_busy"
        );
        drop(held);
        assert!(super::checkout_lock(tree.path(), None).is_ok());
    }

    #[test]
    fn checkout_file_lock_waits_until_holder_releases_and_serializes_checkouts() {
        let dir = tempfile::tempdir().expect("scratch");
        let tree = dir.path().join("work");
        std::fs::create_dir(&tree).expect("work");
        git(&tree, &["init", "--quiet", "-b", "main"]);
        std::fs::write(tree.join("a.txt"), "one\n").expect("write");
        git(&tree, &["add", "a.txt"]);
        git(&tree, &["commit", "--quiet", "-m", "c1"]);
        let c1 = git(&tree, &["rev-parse", "HEAD"]);
        std::fs::write(tree.join("a.txt"), "two\n").expect("write");
        git(&tree, &["add", "a.txt"]);
        git(&tree, &["commit", "--quiet", "-m", "c2"]);
        let c2 = git(&tree, &["rev-parse", "HEAD"]);
        git(&tree, &["reset", "--quiet", "--hard", &c1]);

        let lock = dir.path().join("work.lock");
        let held = super::checkout_file_lock(&lock, None).expect("first holder");

        // Without waiting, a competing checkout fails immediately with git.checkout_busy.
        let busy = git_fixture!(
            super::checkout,
            &crate::NodeSystem::new(),
            &json!({
                "worktree": tree,
                "branch": "main",
                "start": c2,
                "recreate": true,
                "lock_file": lock,
                "from_checkout": {"branch": "main", "head": c1},
            }),
        )
        .expect_err("busy");
        assert_eq!(busy.code, "git.checkout_busy");
        assert_eq!(git(&tree, &["rev-parse", "HEAD"]), c1);

        // With lock_wait_ms, the checkout waits on the flock and completes once released.
        let start = Instant::now();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            drop(held);
        });
        let done = git_fixture!(
            super::checkout,
            &crate::NodeSystem::new(),
            &json!({
                "worktree": tree,
                "branch": "main",
                "start": c2,
                "recreate": true,
                "lock_file": lock,
                "lock_wait_ms": 5000,
                "from_checkout": {"branch": "main", "head": c1},
            }),
        )
        .expect("waited checkout");
        release.join().expect("join");
        assert!(
            start.elapsed() >= Duration::from_millis(120),
            "checkout must have waited on the flock"
        );
        assert_eq!(done.branch.as_deref(), Some("main"));
        assert_eq!(done.head.as_deref(), Some(c2.as_str()));
        assert_eq!(git(&tree, &["rev-parse", "HEAD"]), c2);
    }

    #[test]
    fn from_checkout_with_lock_file_refuses_dirty_or_changed_revision() {
        let dir = tempfile::tempdir().expect("scratch");
        let tree = dir.path().join("work");
        std::fs::create_dir(&tree).expect("work");
        git(&tree, &["init", "--quiet", "-b", "main"]);
        std::fs::write(tree.join("a.txt"), "one\n").expect("write");
        git(&tree, &["add", "a.txt"]);
        git(&tree, &["commit", "--quiet", "-m", "c1"]);
        let c1 = git(&tree, &["rev-parse", "HEAD"]);
        std::fs::write(tree.join("a.txt"), "two\n").expect("write");
        git(&tree, &["add", "a.txt"]);
        git(&tree, &["commit", "--quiet", "-m", "c2"]);
        let c2 = git(&tree, &["rev-parse", "HEAD"]);
        git(&tree, &["reset", "--quiet", "--hard", &c1]);
        let lock = dir.path().join("work.lock");
        let system = crate::NodeSystem::new();

        // Wrong observed head refuses git.checkout_changed.
        let wrong = "2222222222222222222222222222222222222222";
        let err = git_fixture!(
            super::checkout,
            &system,
            &json!({
                "worktree": tree,
                "branch": "main",
                "start": c2,
                "recreate": true,
                "lock_file": lock,
                "from_checkout": {"branch": "main", "head": wrong},
            }),
        )
        .expect_err("wrong head");
        assert_eq!(err.code, "git.checkout_changed");

        // Staged-only modification (index differs from HEAD while working tree matches HEAD) refuses too.
        std::fs::write(tree.join("a.txt"), "staged\n").expect("write");
        git(&tree, &["add", "a.txt"]);
        std::fs::write(tree.join("a.txt"), "one\n").expect("restore worktree");
        let err = git_fixture!(
            super::checkout,
            &system,
            &json!({
                "worktree": tree,
                "branch": "main",
                "start": c2,
                "recreate": true,
                "lock_file": lock,
                "from_checkout": {"branch": "main", "head": c1},
            }),
        )
        .expect_err("staged dirty");
        assert_eq!(err.code, "git.checkout_changed");
        assert_eq!(git(&tree, &["rev-parse", "HEAD"]), c1);
    }
}
