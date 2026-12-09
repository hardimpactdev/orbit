//! Converge the checked-out branch of one Git work tree.

use std::collections::HashSet;
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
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

/// Reads the commit ID `HEAD` points to in `worktree`, or `None` when `HEAD` is unborn.
///
/// # Errors
///
/// Returns `git.input_invalid` for an invalid work tree path or `git.checkout_failed` if Git fails.
pub fn head_commit(
    system: &NodeSystem,
    worktree: &str,
    guest: Option<crate::At>,
) -> Result<Option<String>, Failure> {
    let tree = path(worktree, "worktree")?;
    crate::trustable(guest.as_ref(), &tree)?;
    let system = &system.targeted(guest.as_ref(), None)?;
    head(system, &tree)
}

/// Initializes a development Instance's work tree before its first bundle arrives.
///
/// # Errors
///
/// Returns an error if the work tree or branch is invalid, or the guest cannot initialize it.
pub fn init_worktree(
    system: &NodeSystem,
    worktree: &str,
    initial_branch: &str,
    guest: &crate::At,
) -> Result<(), Failure> {
    let worktree = path(worktree, "worktree")?;
    branch(initial_branch)?;
    let system = system.targeted(Some(guest), Some(10_000))?;
    system.bytes(
        CODE,
        &worktree,
        &["init", "--quiet", "--initial-branch", initial_branch],
    )?;
    Ok(())
}

/// A requested change to the checked-out branch.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckoutInput {
    worktree: String,
    /// The branch the work tree must be on.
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
    /// The commit `HEAD` names afterwards.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The steps that changed something. A repeat answers zero.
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
    if input.lock_worktree && (input.account.is_none() || input.at.is_some()) {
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
        user = host_user.apply(system, input.at.as_ref())?;
        &user
    } else {
        system
    };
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
    // Capture the guest disk listing once and reuse it for every pre-switch tree guard.
    let disk = system.listing(&tree, WALK_LIMIT)?;
    nested_repositories_with(system, &tree, disk.as_ref())?;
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
        guard_tree(system, &tree, reset, disk.as_ref())?;
    }
    let expected = reset.or_else(|| recreated.as_ref().map(|plan| plan.commit.as_str()));
    let changes = match &recreated {
        Some(plan) => recreate(system, &tree, wanted, plan, disk.as_ref(), reset)?,
        None => switch(
            system,
            &tree,
            wanted,
            start,
            rename_from,
            disk.as_ref(),
            reset,
        )?,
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
            guard_tree(system, tree, reset, None)?;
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
    disk: Option<&Disk>,
    guarded_commit: Option<&str>,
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
    let resolved_start = if start.is_some_and(|start| start.starts_with("refs/")) && !exists {
        Some(
            resolve(system, CODE, tree, &target)?
                .ok_or_else(|| Failure::new(CODE, "start names no ref"))?,
        )
    } else {
        None
    };
    let already_guarded = guarded_commit
        .is_some_and(|guarded| resolved_start.as_deref() == Some(guarded) || target == guarded);
    if !already_guarded {
        guard_tree(system, tree, &target, disk)?;
    }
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
    disk: Option<&Disk>,
    guarded_commit: Option<&str>,
) -> Result<u32, Failure> {
    if plan.repeat {
        return Ok(0);
    }
    if guarded_commit != Some(plan.commit.as_str()) {
        guard_tree(system, tree, &plan.commit, disk)?;
    }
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
fn guard_tree(
    system: &NodeSystem,
    tree: &Path,
    target: &str,
    cached_disk: Option<&Disk>,
) -> Result<(), Failure> {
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
    let owned_disk;
    let disk = match cached_disk {
        Some(cached) => Some(cached),
        None => {
            owned_disk = system.listing(tree, WALK_LIMIT)?;
            owned_disk.as_ref()
        }
    };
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
        match kind(tree, disk, path)? {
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
        match kind(tree, disk, folder)? {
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
fn nested_repositories_with(
    _system: &NodeSystem,
    tree: &Path,
    disk: Option<&Disk>,
) -> Result<(), Failure> {
    if let Some(disk) = disk {
        return nested_in(disk);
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

    #[test]
    fn head_commit_reads_commit_or_none_when_unborn() {
        let dir = tempfile::tempdir().expect("scratch");
        let tree = dir.path().join("work");
        std::fs::create_dir(&tree).expect("work");
        git(&tree, &["init", "--quiet", "-b", "main"]);
        let system = crate::NodeSystem::new();
        let path = tree.to_str().expect("utf8");
        assert_eq!(
            super::head_commit(&system, path, None).expect("unborn"),
            None
        );
        std::fs::write(tree.join("a.txt"), "one\n").expect("write");
        git(&tree, &["add", "a.txt"]);
        git(&tree, &["commit", "--quiet", "-m", "c1"]);
        let c1 = git(&tree, &["rev-parse", "HEAD"]);
        assert_eq!(
            super::head_commit(&system, path, None).expect("committed"),
            Some(c1)
        );
    }
}
