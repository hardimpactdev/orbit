//! Verify a task clone, fast-forward a proven push and fetch a pinned merge base.
//!
//! Git that needs a credential runs on the host. `instance.task_merge_base` fetches the pinned default-branch commit into
//! a host mirror with the Hub's short-lived read `source_token`, bundles what the clone lacks, copies that bundle into
//! the guest with `vmpal cp` and unpacks it there, so the token never reaches the guest. These orders keep the Linux
//! executor's error codes (`executor/instance/publish.rs`).
//!
//! `instance.create`'s first checkout ([`prepare_host_bundle`]) takes the same path: the base branch is fetched into the host
//! mirror, bundled whole, and checked out in the guest's `/srv/workspace` as the task branch. The guest's `origin` is
//! the plain repository URL.

use std::path::{Path, PathBuf};

use orbit_git::{BundleInput, FetchInput, NodeSystem, bundle_ensure};
use orbit_proto::ActionError;
use orbit_proto::instance_publish::{FetchMergeBase, HEAD_DRIFT, TaskCheckout};
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::guest::{GuestFile, GuestVm, SCRIPT_TIMEOUT};
use super::lifecycle::{CmdOutput, Host, describe};
use super::scratch::Scratch;

/// `symbolic-ref` names the checked-out branch (empty when HEAD is detached); `rev-parse` names the commit.
const CHECKOUT_SCRIPT: &str = r#"
ref=$(orbit_git symbolic-ref --quiet HEAD || :)
head=$(orbit_git rev-parse --verify 'HEAD^{commit}')
printf '%s\n%s\n' "$ref" "$head"
"#;

/// Unpacks the bundle `$1` (a plain name in the guest's home) into `$3`, the tracking ref of `$2`, then removes it. The
/// bundle is a plain file and its prerequisites are checked before any object lands; Git reads it through the file
/// transport only, and the guest holds no credential.
const UNPACK_SCRIPT: &str = r#"
bundle="$(cd ~ && pwd)/$1"
trap '/bin/rm -f -- "$bundle"' EXIT
[ -f "$bundle" ]
[ ! -L "$bundle" ]
orbit_git_with_protocol file -c gc.auto=0 -c maintenance.auto=false bundle verify --quiet -- "$bundle"
orbit_git_with_protocol file -c gc.auto=0 -c maintenance.auto=false fetch --quiet --no-tags --no-write-fetch-head --no-recurse-submodules --force -- "$bundle" "+$2:$3"
orbit_git rev-parse --verify "$3^{commit}"
"#;

/// Makes the workspace (`$PWD`) a checkout of the bundle `$1` (a plain name in the guest's home): `$2`, the base branch,
/// lands at its tracking ref and, unless it is the task branch, at a local branch of the same name, so `git diff
/// <base>...HEAD` reads as on Linux. The new branch `$3` starts at `$4`, the pinned commit. `origin` becomes `$5`, the
/// plain repository URL. The checkout's own `user.name` `$6` and `user.email` `$7` let the task agent commit without a
/// global Git identity in the template. Answers HEAD's commit. Every `[[ ]]` ends in `|| exit 1`: macOS bash 3.2 does not stop on a failed
/// `[[ ]]` under `-e`.
const FIRST_CHECKOUT_SCRIPT: &str = r#"
bundle="$(cd ~ && pwd)/$1"
trap '/bin/rm -f -- "$bundle"' EXIT
[[ -f "$bundle" && ! -L "$bundle" ]] || exit 1
orbit_git init --quiet
orbit_git_with_protocol file -c gc.auto=0 -c maintenance.auto=false bundle verify --quiet -- "$bundle"
orbit_git_with_protocol file -c gc.auto=0 -c maintenance.auto=false fetch --quiet --no-tags --no-write-fetch-head --no-recurse-submodules --force -- "$bundle" "+refs/heads/$2:refs/remotes/origin/$2"
orbit_git checkout --quiet -B "$3" "$4"
if [[ "$3" != "$2" ]]; then
  orbit_git update-ref "refs/heads/$2" "refs/remotes/origin/$2"
fi
orbit_git config remote.origin.url "$5"
orbit_git config remote.origin.fetch '+refs/heads/*:refs/remotes/origin/*'
orbit_git config user.name "$6"
orbit_git config user.email "$7"
head=$(orbit_git rev-parse --verify 'HEAD^{commit}')
[[ "$head" == "$4" ]] || exit 1
printf '%s\n' "$head"
"#;

pub(super) fn drift() -> ActionError {
    ActionError::coded(
        HEAD_DRIFT,
        "The task checkout no longer matches the reviewed branch and commit.",
    )
}

pub(super) fn bundle_failed(message: &str, detail: impl std::fmt::Display) -> ActionError {
    tracing::warn!(%detail, "task checkout read failed");
    ActionError::coded("tasks.bundle_failed", message)
}

/// Order params. A malformed order names the field, never a value: `instance.task_merge_base` carries a credential.
pub(super) fn parse<T: DeserializeOwned>(kind: &str, params: &Value) -> Result<T, ActionError> {
    serde_json::from_value(params.clone())
        .map_err(|_| ActionError::coded("validation.failed", format!("invalid {kind} params")))
}

/// The branch and commit the guest's HEAD names, from [`CHECKOUT_SCRIPT`]'s two lines.
fn parse_checkout(stdout: &str) -> Option<(&str, &str)> {
    let mut lines = stdout.split('\n');
    let (reference, head) = (lines.next()?, lines.next()?);
    (lines.next() == Some("") && lines.next().is_none()).then_some((reference, head))
}

/// Whether the guest still has `checkout.commit` checked out on `checkout.branch`.
///
/// # Errors
/// [`HEAD_DRIFT`] when it does not, `tasks.bundle_failed` when the checkout cannot be read.
pub(super) fn checked(guest: &GuestVm<'_>, checkout: &TaskCheckout) -> Result<(), ActionError> {
    const UNREADABLE: &str = "Could not read the task checkout for publication.";
    if !orbit_proto::is_valid_branch(&checkout.branch) {
        return Err(bundle_failed(UNREADABLE, "the branch name is invalid"));
    }
    let output = guest
        .bash(CHECKOUT_SCRIPT, &[], SCRIPT_TIMEOUT)
        .map_err(|e| bundle_failed(UNREADABLE, e))?;
    if !output.success {
        return Err(bundle_failed(UNREADABLE, describe(&output)));
    }
    let (reference, head) = parse_checkout(&output.stdout)
        .ok_or_else(|| bundle_failed(UNREADABLE, "unreadable checkout answer"))?;
    if reference == format!("refs/heads/{}", checkout.branch) && head == checkout.commit.as_str() {
        Ok(())
    } else {
        Err(drift())
    }
}

/// `instance.task_verify`: the guest still has the reviewed commit on the task branch.
///
/// # Errors
/// `validation.failed`, [`HEAD_DRIFT`] or `tasks.bundle_failed`.
pub(crate) fn verify(host: &dyn Host, params: &Value) -> Result<Value, ActionError> {
    let order: TaskCheckout = parse("instance.task_verify", params)?;
    checked(&GuestVm::new(host, order.instance_id), &order)?;
    Ok(Value::Null)
}

/// The host side of a merge-base fetch: the origin, through a mirror kept on this node.
pub(crate) trait Origin {
    /// Fetches `branch` of `url` into the mirror of `instance_id` and answers its commit. `token` is the GitHub App's
    /// read token, which a private repository needs.
    fn fetch(
        &self,
        instance_id: u64,
        url: &str,
        branch: &str,
        token: Option<&str>,
    ) -> Result<Option<String>, String>;

    /// Writes `branch` of the mirror to the bundle `file`, with its whole history.
    fn bundle_head(&self, instance_id: u64, branch: &str, file: &Path) -> Result<(), String>;

    /// Writes `branch` of the mirror to the bundle `file`, leaving out what `exclude` reaches.
    fn bundle(
        &self,
        instance_id: u64,
        branch: &str,
        exclude: &str,
        file: &Path,
    ) -> Result<(), String>;

    /// Deletes the mirror of `instance_id`, which holds the repository's data. A mirror that is not there is
    /// progress; any other failure is logged and never replaces the error of the caller's own work.
    fn remove(&self, instance_id: u64);
}

/// Mirrors under `<root>/instance-repositories/<id>.git`, through `orbit-git`: the token reaches Git only as an askpass
/// answer, never in an argument.
pub(crate) struct MirrorOrigin {
    root: PathBuf,
}

impl MirrorOrigin {
    pub(crate) fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn mirror_path(&self, instance_id: u64) -> PathBuf {
        self.root
            .join("instance-repositories")
            .join(format!("{instance_id}.git"))
    }

    pub(super) fn remove_mirror(&self, instance_id: u64) -> std::io::Result<()> {
        match std::fs::remove_dir_all(self.mirror_path(instance_id)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    fn mirror(&self, instance_id: u64) -> Result<String, String> {
        self.mirror_path(instance_id)
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| "the mirror path is not UTF-8".to_owned())
    }
}

/// The `store` credential line of a GitHub App token for `url`'s host, as `orbit-git` takes it.
fn credential_line(url: &str, token: &str) -> Result<String, String> {
    if !orbit_proto::github_credentials::valid_token(token) {
        return Err("the GitHub token is not a GitHub token".into());
    }
    let host = url
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next())
        .filter(|h| !h.is_empty())
        .ok_or("the repository URL must be an https URL")?;
    Ok(format!("https://x-access-token:{token}@{host}"))
}

impl Origin for MirrorOrigin {
    fn fetch(
        &self,
        instance_id: u64,
        url: &str,
        branch: &str,
        token: Option<&str>,
    ) -> Result<Option<String>, String> {
        let mirror = self.mirror(instance_id)?;
        if let Some(parent) = Path::new(&mirror).parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create mirror folder: {e}"))?;
        }
        let mut system = NodeSystem::new();
        let credential = token
            .map(|token| credential_line(url, token).map(|line| system.blob_of(line)))
            .transpose()?;
        let reference = format!("refs/heads/{branch}");
        let input =
            FetchInput::mirror(&mirror, url, &reference, credential).map_err(|e| e.to_string())?;
        orbit_git::fetch(&system, &input)
            .map(|fetched| fetched.commit)
            .map_err(|e| e.to_string())
    }

    fn bundle(
        &self,
        instance_id: u64,
        branch: &str,
        exclude: &str,
        file: &Path,
    ) -> Result<(), String> {
        let mirror = self.mirror(instance_id)?;
        let target = file.to_str().ok_or("the bundle path is not UTF-8")?;
        let input = BundleInput::new(&mirror, &format!("refs/heads/{branch}"), target)
            .and_then(|input| input.excluding(vec![exclude.to_owned()]))
            .map_err(|e| e.to_string())?;
        bundle_ensure(&NodeSystem::new(), &input)
            .map(drop)
            .map_err(|e| e.to_string())
    }

    fn bundle_head(&self, instance_id: u64, branch: &str, file: &Path) -> Result<(), String> {
        let mirror = self.mirror(instance_id)?;
        let target = file.to_str().ok_or("the bundle path is not UTF-8")?;
        let input = BundleInput::new(&mirror, &format!("refs/heads/{branch}"), target)
            .map_err(|e| e.to_string())?;
        bundle_ensure(&NodeSystem::new(), &input)
            .map(drop)
            .map_err(|e| e.to_string())
    }

    fn remove(&self, instance_id: u64) {
        if let Err(error) = self.remove_mirror(instance_id) {
            tracing::warn!(%error, instance_id, "cannot remove the host mirror");
        }
    }
}

fn unavailable(detail: impl std::fmt::Display) -> ActionError {
    tracing::warn!(%detail, "merge base unavailable");
    ActionError::coded(
        "tasks.merge_base_unavailable",
        "Could not bring the pinned default-branch commit into the task checkout.",
    )
}

/// Bundle only the pinned task branch on the host. The guest checks it again before merging.
pub(crate) fn sync_head(
    host: &dyn Host,
    origin: &dyn Origin,
    owner: Option<u32>,
    params: &Value,
) -> Result<Value, ActionError> {
    use orbit_agent::task_sync;
    let order = task_sync::order(params)?;
    let checkout = &order.checkout;
    let id = checkout.instance_id;
    let failed = |_| task_sync::unavailable();
    let head = origin
        .fetch(
            id,
            &order.repository_url,
            &checkout.branch,
            Some(&order.source_token),
        )
        .map_err(failed)?;
    if head.as_deref() != Some(order.published.as_str()) {
        return Err(task_sync::drift());
    }
    let scratch = Scratch::new(owner).map_err(failed)?;
    let file = GuestFile::new("sync");
    let bundle = scratch.file(file.name());
    origin
        .bundle(
            id,
            &checkout.branch,
            order.starting_commit.as_str(),
            &bundle,
        )
        .map_err(failed)?;
    scratch.share(&bundle).map_err(failed)?;
    let guest = GuestVm::new(host, id);
    let answer = guest.put(&bundle, &file).and_then(|()| {
        guest.bash(
            task_sync::APPLY,
            &[
                file.name(),
                &checkout.branch,
                checkout.commit.as_str(),
                order.published.as_str(),
            ],
            SCRIPT_TIMEOUT,
        )
    });
    guest.discard(&file);
    task_sync::result(i64::from(
        answer
            .map_err(failed)?
            .code
            .ok_or_else(task_sync::unavailable)?,
    ))
}

/// `instance.task_merge_base`: the pinned default-branch commit becomes the guest's `refs/remotes/origin/<base_branch>`.
///
/// The temporary host bundle and the guest copy are removed on every path.
///
/// # Errors
/// `tasks.merge_base_unavailable`, `tasks.merge_base_changed` (the default branch advanced), [`HEAD_DRIFT`] or
/// `tasks.bundle_failed`.
pub(crate) fn merge_base(
    host: &dyn Host,
    origin: &dyn Origin,
    owner: Option<u32>,
    params: &Value,
) -> Result<Value, ActionError> {
    let order: FetchMergeBase = parse("instance.task_merge_base", params)?;
    if !orbit_proto::is_valid_branch(&order.base_branch)
        || order.base_branch == order.checkout.branch
    {
        return Err(unavailable("the base branch is invalid"));
    }
    let guest = GuestVm::new(host, order.checkout.instance_id);
    checked(&guest, &order.checkout)?;
    let head = origin
        .fetch(
            order.checkout.instance_id,
            &order.repository_url,
            &order.base_branch,
            Some(&order.source_token),
        )
        .map_err(unavailable)?;
    if head.as_deref() != Some(order.base.as_str()) {
        return Err(ActionError::coded(
            "tasks.merge_base_changed",
            "The default branch advanced before the merge round could start.",
        ));
    }

    let scratch = Scratch::new(owner).map_err(unavailable)?;
    let file = GuestFile::new("merge");
    let bundle = scratch.file(file.name());
    origin
        .bundle(
            order.checkout.instance_id,
            &order.base_branch,
            order.starting_commit.as_str(),
            &bundle,
        )
        .map_err(unavailable)?;
    scratch.share(&bundle).map_err(unavailable)?;

    let unpacked = unpack(&guest, &bundle, &file, &order.base_branch);
    if unpacked.is_err() {
        guest.discard(&file);
    }
    let commit = unpacked.map_err(unavailable)?;
    if commit != order.base.as_str() {
        return Err(unavailable("the guest holds another commit than the pin"));
    }
    checked(&guest, &order.checkout)?;
    Ok(Value::Null)
}

/// What `instance.create` checks out in a new clone.
pub(crate) struct FirstCheckout<'a> {
    /// The plain `https` repository URL; it becomes the guest's `origin`.
    pub(crate) repository_url: &'a str,
    /// The GitHub App's read token; it stays on the host.
    pub(crate) token: Option<&'a str>,
    /// The branch the new branch starts from.
    pub(crate) base_branch: &'a str,
    /// The branch the workspace has checked out.
    pub(crate) branch: &'a str,
}

/// A plain `https` URL with a host and no user part, so `origin` never holds a credential.
fn plain_https(url: &str) -> bool {
    url.strip_prefix("https://")
        .and_then(|rest| rest.split('/').next())
        .is_some_and(|authority| !authority.is_empty() && !authority.contains('@'))
        && url.len() <= 2048
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// Owns the private scratch directory until the guest has consumed the bundle or setup fails.
/// The per-Instance mirror is separate and survives a successful create for later merge-base fetches.
pub(super) struct HostBundle<'a> {
    scratch: Scratch,
    file: GuestFile,
    commit: String,
    instance_id: u64,
    repository_url: &'a str,
    base_branch: &'a str,
    branch: &'a str,
}

/// Fetch and verify the full base branch on the host. Only this step needs the token.
pub(super) fn prepare_host_bundle<'a>(
    origin: &dyn Origin,
    owner: Option<u32>,
    instance_id: u64,
    source: &FirstCheckout<'a>,
) -> Result<HostBundle<'a>, String> {
    if !plain_https(source.repository_url) {
        return Err("repository_url must be a plain https URL".into());
    }
    for branch in [source.base_branch, source.branch] {
        if !orbit_proto::is_valid_branch(branch) {
            return Err(format!("{branch:?} is not a valid branch name"));
        }
    }
    let commit = origin
        .fetch(
            instance_id,
            source.repository_url,
            source.base_branch,
            source.token,
        )?
        .ok_or_else(|| format!("the origin has no branch {}", source.base_branch))?;

    let scratch = Scratch::new(owner)?;
    let file = GuestFile::new("checkout");
    let bundle = scratch.file(file.name());
    origin.bundle_head(instance_id, source.base_branch, &bundle)?;
    scratch.share(&bundle)?;

    Ok(HostBundle {
        scratch,
        file,
        commit,
        instance_id,
        repository_url: source.repository_url,
        base_branch: source.base_branch,
        branch: source.branch,
    })
}

/// Copy the prepared bundle into the running guest and check out its pinned commit.
pub(super) fn apply_guest_bundle(
    host: &dyn Host,
    prepared: HostBundle<'_>,
) -> Result<String, String> {
    let HostBundle {
        scratch,
        file,
        commit,
        instance_id,
        repository_url,
        base_branch,
        branch,
    } = prepared;
    let bundle = scratch.file(file.name());
    let guest = GuestVm::new(host, instance_id);
    let made = guest.exec_in_home(
        vec![
            "/bin/mkdir".into(),
            "-p".into(),
            super::guest::GUEST_WORKSPACE.into(),
        ],
        SCRIPT_TIMEOUT,
    )?;
    if !made.success {
        return Err(format!(
            "cannot make the guest workspace: {}",
            describe(&made)
        ));
    }
    let checked_out = guest.put(&bundle, &file).and_then(|()| {
        let output = guest.bash(
            FIRST_CHECKOUT_SCRIPT,
            &[
                file.name(),
                base_branch,
                branch,
                &commit,
                repository_url,
                orbit_git::DEFAULT_USER_NAME,
                orbit_git::DEFAULT_USER_EMAIL,
            ],
            SCRIPT_TIMEOUT,
        )?;
        if output.success {
            Ok(output.stdout.trim().to_owned())
        } else {
            Err(format!("guest checkout failed: {}", describe(&output)))
        }
    });
    if checked_out.is_err() {
        guest.discard(&file);
    }
    let head = checked_out?;
    if head == commit {
        Ok(commit)
    } else {
        Err("the guest checked out another commit than the origin's".into())
    }
}

/// Copies `bundle` in and unpacks it; answers the commit the guest's tracking ref now names.
fn unpack(
    guest: &GuestVm<'_>,
    bundle: &Path,
    file: &GuestFile,
    base_branch: &str,
) -> Result<String, String> {
    guest.put(bundle, file)?;
    let reference = format!("refs/heads/{base_branch}");
    let tracking = format!("refs/remotes/origin/{base_branch}");
    let output: CmdOutput = guest.bash(
        UNPACK_SCRIPT,
        &[file.name(), &reference, &tracking],
        SCRIPT_TIMEOUT,
    )?;
    if !output.success {
        return Err(format!("unpack failed: {}", describe(&output)));
    }
    Ok(output.stdout.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use serde_json::json;

    use super::super::cli::VmpalCommand;
    use super::super::guest::local::LocalGuest;
    use super::*;

    #[test]
    fn verify_accepts_the_exact_branch_and_commit_and_refuses_everything_else() {
        let guest = LocalGuest::new();
        let first = guest.repository();
        let order = |branch: &str, commit: &str| json!({"instance_id": 7, "branch": branch, "commit": commit});
        assert_eq!(
            verify(&guest, &order("task", &first)).expect("matches"),
            Value::Null
        );

        let stale = verify(&guest, &order("task", &"0".repeat(40))).expect_err("another commit");
        assert_eq!(stale.code(), HEAD_DRIFT);
        let other = verify(&guest, &order("main", &first)).expect_err("another branch");
        assert_eq!(other.code(), HEAD_DRIFT);

        guest.git(&["checkout", "-q", "--detach"]);
        let detached = verify(&guest, &order("task", &first)).expect_err("detached");
        assert_eq!(detached.code(), HEAD_DRIFT);

        let invalid = verify(&guest, &order("-bad", &first)).expect_err("option-like branch");
        assert_eq!(invalid.code(), "tasks.bundle_failed");
        let malformed = verify(&guest, &json!({"instance_id": 7})).expect_err("params");
        assert_eq!(malformed.code(), "validation.failed");
    }

    #[test]
    fn verify_reports_an_unreadable_checkout_as_bundle_failed() {
        let guest = LocalGuest::new();
        let order = json!({"instance_id": 7, "branch": "task", "commit": "a".repeat(40)});
        let error = verify(&guest, &order).expect_err("no repository");
        assert_eq!(error.code(), "tasks.bundle_failed");
    }

    /// An origin that holds one repository of its own, standing in for GitHub through its mirror.
    struct FakeOrigin {
        repository: LocalGuest,
        pinned: String,
        advanced: bool,
        seen_token: RefCell<Option<String>>,
        bundles: RefCell<Vec<PathBuf>>,
    }

    impl Origin for FakeOrigin {
        fn fetch(
            &self,
            _: u64,
            _: &str,
            _: &str,
            token: Option<&str>,
        ) -> Result<Option<String>, String> {
            *self.seen_token.borrow_mut() = token.map(str::to_owned);
            Ok(Some(if self.advanced {
                "f".repeat(40)
            } else {
                self.pinned.clone()
            }))
        }

        fn bundle(&self, _: u64, branch: &str, exclude: &str, file: &Path) -> Result<(), String> {
            self.bundles.borrow_mut().push(file.to_path_buf());
            let target = file.to_str().expect("utf8");
            self.repository.git(&[
                "bundle",
                "create",
                "--quiet",
                target,
                &format!("refs/heads/{branch}"),
                &format!("^{exclude}"),
            ]);
            Ok(())
        }

        fn remove(&self, _: u64) {}

        fn bundle_head(&self, _: u64, branch: &str, file: &Path) -> Result<(), String> {
            self.bundles.borrow_mut().push(file.to_path_buf());
            let target = file.to_str().expect("utf8");
            self.repository.git(&[
                "bundle",
                "create",
                "--quiet",
                target,
                &format!("refs/heads/{branch}"),
            ]);
            Ok(())
        }
    }

    fn merge_order(commit: &str, base: &str, starting: &str) -> Value {
        json!({
            "instance_id": 7, "branch": "task", "commit": commit,
            "base": base, "base_branch": "main", "starting_commit": starting,
            "repository_url": "https://github.com/acme/shop.git",
            "source_token": "ghs_secrettoken123"
        })
    }

    /// A guest on `task` and an origin whose `main` has one commit past the guest's seed.
    fn fixture() -> (LocalGuest, FakeOrigin, String, String) {
        let guest = LocalGuest::new();
        let seed = guest.repository();
        let origin = LocalGuest::new();
        origin.git(&[
            "clone",
            "-q",
            "--no-hardlinks",
            guest.workspace.to_str().expect("utf8"),
            ".",
        ]);
        origin.git(&["checkout", "-q", "-b", "main", "task"]);
        let pinned = origin.commit_file("later", "main moved");
        let fake = FakeOrigin {
            repository: origin,
            pinned: pinned.clone(),
            advanced: false,
            seen_token: RefCell::default(),
            bundles: RefCell::default(),
        };
        (guest, fake, seed, pinned)
    }

    fn sync_order(seed: &str, published: &str) -> Value {
        let mut order = merge_order(seed, published, seed);
        order["published"] = json!(published);
        order
    }

    #[test]
    fn push_sync_linux_command_accepts_only_the_pinned_bundle_and_a_clean_checkout() {
        use orbit_agent::task_sync;
        let (guest, origin, seed, published) = fixture();
        origin.repository.git(&["checkout", "-q", "task"]);
        origin.repository.git(&["merge", "--ff-only", &published]);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("task.bundle");
        origin.bundle(7, "task", &seed, &file).unwrap();
        let apply = |pin: &str| {
            let order = task_sync::order(&sync_order(&seed, pin)).unwrap();
            let argv = task_sync::linux_argv(&order, file.to_str().unwrap());
            let output = std::process::Command::new(&argv[0])
                .args(&argv[1..])
                .current_dir(&guest.workspace)
                .output()
                .unwrap();
            task_sync::result(i64::from(output.status.code().unwrap()))
        };
        assert_eq!(apply(&"a".repeat(40)).unwrap_err().code(), HEAD_DRIFT);
        assert_eq!(guest.git(&["rev-parse", "HEAD"]), seed);
        apply(&published).unwrap();
        apply(&published).unwrap();
        assert_eq!(guest.git(&["rev-parse", "HEAD"]), published);
        std::fs::write(guest.workspace.join("local"), "work").unwrap();
        assert_eq!(
            apply(&published).unwrap_err().code(),
            orbit_proto::instance_publish::CHECKOUT_DIRTY
        );
    }

    #[test]
    fn push_sync_fast_forwards_once_then_checks_a_merge_over_both_pins() {
        let (guest, mut origin, seed, base) = fixture();
        origin.repository.git(&["checkout", "-q", "task"]);
        let published = origin.repository.commit_file("updated", "published");
        origin.pinned.clone_from(&published);
        let order = sync_order(&seed, &published);
        for _ in 0..2 {
            sync_head(&guest, &origin, None, &order).unwrap();
            assert_eq!(guest.git(&["rev-parse", "HEAD"]), published);
            assert_eq!(guest.git(&["status", "--porcelain"]), "");
            assert_eq!(
                std::fs::read_to_string(guest.workspace.join("updated")).unwrap(),
                "published"
            );
        }
        assert_eq!(
            origin.seen_token.borrow().as_deref(),
            Some("ghs_secrettoken123")
        );
        assert!(
            guest
                .runs
                .borrow()
                .iter()
                .all(|run| !format!("{run:?}").contains("ghs_secrettoken123"))
        );
        origin.pinned.clone_from(&base);
        merge_base(
            &guest,
            &origin,
            None,
            &merge_order(&published, &base, &seed),
        )
        .unwrap();
        guest.git(&[
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "resolve",
            "refs/remotes/origin/main",
        ]);
        let candidate = guest.git(&["rev-parse", "HEAD"]);
        let checked = super::super::check::run(&guest, &json!({
            "instance_id": 7, "candidate_commit": candidate, "application": "/srv/workspace/app",
            "branch": "task", "command": "true", "merge_round": {"head": published, "base": base, "base_branch": "main"}
        })).unwrap();
        assert_eq!(checked["exit_code"], 0, "{checked}");
        origin.repository.git(&["checkout", "-q", "main"]);
        guest.git(&[
            "push",
            origin.repository.workspace.to_str().unwrap(),
            "task",
        ]);
        assert_eq!(origin.repository.git(&["rev-parse", "task"]), candidate);
    }

    #[test]
    fn push_sync_preserves_dirty_wrong_branch_divergent_and_rewritten_work() {
        use orbit_proto::instance_publish::CHECKOUT_DIRTY;
        let (guest, mut origin, seed, published) = fixture();
        origin.repository.git(&["checkout", "-q", "task"]);
        origin.repository.git(&["merge", "--ff-only", &published]);
        let order = sync_order(&seed, &published);
        let refused = |expected| {
            let before = guest.git(&["rev-parse", "HEAD"]);
            let status = guest.git(&["status", "--porcelain"]);
            assert_eq!(
                sync_head(&guest, &origin, None, &order).unwrap_err().code(),
                expected
            );
            assert_eq!(guest.git(&["rev-parse", "HEAD"]), before);
            assert_eq!(guest.git(&["status", "--porcelain"]), status);
        };
        let path = guest.workspace.join("untracked");
        std::fs::write(&path, "local").unwrap();
        refused(CHECKOUT_DIRTY);
        std::fs::remove_file(path).unwrap();
        std::fs::write(guest.workspace.join("app/version"), "local").unwrap();
        refused(CHECKOUT_DIRTY);
        guest.git(&["add", "app/version"]);
        refused(CHECKOUT_DIRTY);
        guest.git(&["commit", "-qm", "local"]);
        let local = guest.git(&["rev-parse", "HEAD"]);
        refused(HEAD_DRIFT);
        guest.git(&["checkout", "-qb", "other", &seed]);
        refused(HEAD_DRIFT);
        guest.git(&["checkout", "-q", "task"]);
        let mut rewritten = order.clone();
        rewritten["commit"] = json!(local);
        assert_eq!(
            sync_head(&guest, &origin, None, &rewritten)
                .unwrap_err()
                .code(),
            HEAD_DRIFT
        );
        origin.advanced = true;
        assert_eq!(
            sync_head(&guest, &origin, None, &order).unwrap_err().code(),
            HEAD_DRIFT
        );
        assert_eq!(guest.git(&["rev-parse", "HEAD"]), local);
    }

    #[test]
    fn merge_base_delivers_the_pin_by_bundle_without_the_token_entering_the_guest() {
        let (guest, origin, seed, pinned) = fixture();
        let order = merge_order(&seed, &pinned, &seed);
        merge_base(&guest, &origin, None, &order).expect("merge base");

        assert_eq!(
            guest.git(&["rev-parse", "refs/remotes/origin/main"]),
            pinned
        );
        assert_eq!(
            origin.seen_token.borrow().as_deref(),
            Some("ghs_secrettoken123")
        );
        // The token appears in no guest command, and every temporary file is gone.
        for run in guest.runs.borrow().iter() {
            assert!(
                !format!("{run:?}").contains("ghs_secrettoken123"),
                "{run:?}"
            );
        }
        assert!(!origin.bundles.borrow()[0].exists());
        assert!(
            std::fs::read_dir(&guest.home)
                .expect("home")
                .next()
                .is_none(),
            "the guest copy is removed"
        );
        let words: Vec<String> = guest
            .runs
            .borrow()
            .iter()
            .map(|c| c.args()[0].clone())
            .collect();
        assert_eq!(words, ["exec", "cp", "exec", "exec"]);
    }

    #[test]
    fn merge_base_refuses_an_advanced_default_branch_before_anything_is_copied() {
        let (guest, mut origin, seed, pinned) = fixture();
        origin.advanced = true;
        let error = merge_base(&guest, &origin, None, &merge_order(&seed, &pinned, &seed))
            .expect_err("advanced");
        assert_eq!(error.code(), "tasks.merge_base_changed");
        assert!(origin.bundles.borrow().is_empty());
        assert!(
            !guest
                .runs
                .borrow()
                .iter()
                .any(|c| matches!(c, VmpalCommand::Copy { .. }))
        );
    }

    #[test]
    fn merge_base_refuses_a_drifted_checkout_and_the_task_branch_as_base() {
        let (guest, origin, seed, pinned) = fixture();
        let error = merge_base(
            &guest,
            &origin,
            None,
            &merge_order(&"0".repeat(40), &pinned, &seed),
        )
        .expect_err("drift");
        assert_eq!(error.code(), HEAD_DRIFT);
        let mut same = merge_order(&seed, &pinned, &seed);
        same["base_branch"] = json!("task");
        let error = merge_base(&guest, &origin, None, &same).expect_err("same branch");
        assert_eq!(error.code(), "tasks.merge_base_unavailable");
        assert!(origin.seen_token.borrow().is_none());
    }

    #[test]
    fn a_failed_copy_or_unpack_leaves_no_host_bundle_and_no_guest_file() {
        let (guest, origin, seed, pinned) = fixture();
        *guest.copy_fails.borrow_mut() = Some("into");
        let error = merge_base(&guest, &origin, None, &merge_order(&seed, &pinned, &seed))
            .expect_err("copy refused");
        assert_eq!(error.code(), "tasks.merge_base_unavailable");
        assert!(!origin.bundles.borrow()[0].exists());

        // A bundle the guest cannot unpack: its prerequisite is missing.
        let (_, origin, seed, pinned) = fixture();
        let guest = LocalGuest::new();
        guest.git(&["init", "-q", "-b", "task"]);
        std::fs::write(guest.workspace.join("other"), "unrelated history").expect("write");
        guest.git(&["add", "-A"]);
        guest.git(&["commit", "-qm", "other"]);
        let unrelated = guest.git(&["rev-parse", "HEAD"]);
        let error = merge_base(
            &guest,
            &origin,
            None,
            &merge_order(&unrelated, &pinned, &seed),
        )
        .expect_err("missing prerequisite");
        assert_eq!(error.code(), "tasks.merge_base_unavailable");
        assert!(
            std::fs::read_dir(&guest.home)
                .expect("home")
                .next()
                .is_none()
        );
        assert!(!origin.bundles.borrow()[0].exists());
    }

    fn first_checkout(
        host: &dyn Host,
        origin: &dyn Origin,
        owner: Option<u32>,
        instance_id: u64,
        source: &FirstCheckout<'_>,
    ) -> Result<String, String> {
        let bundle = prepare_host_bundle(origin, owner, instance_id, source)?;
        apply_guest_bundle(host, bundle)
    }

    fn first(url: &str) -> FirstCheckout<'_> {
        FirstCheckout {
            repository_url: url,
            token: Some("ghs_secrettoken123"),
            base_branch: "main",
            branch: "orbit/task-7",
        }
    }

    #[test]
    fn the_first_checkout_starts_the_task_branch_at_the_base_with_a_plain_origin() {
        let (_, origin, _, pinned) = fixture();
        let guest = LocalGuest::new();
        let url = "https://github.com/acme/shop.git";
        let commit = first_checkout(&guest, &origin, None, 7, &first(url)).expect("checkout");
        assert_eq!(commit, pinned);
        assert_eq!(guest.git(&["rev-parse", "HEAD"]), pinned);
        assert_eq!(
            guest.git(&["symbolic-ref", "HEAD"]),
            "refs/heads/orbit/task-7"
        );
        assert_eq!(
            guest.git(&["rev-parse", "refs/remotes/origin/main"]),
            pinned
        );
        // The base is a local branch too, so `git diff main...HEAD` works as on Linux.
        assert_eq!(guest.git(&["rev-parse", "refs/heads/main"]), pinned);
        assert_eq!(guest.git(&["config", "remote.origin.url"]), url);
        // The task agent commits here without a global identity in the template.
        assert_eq!(guest.git(&["config", "--local", "user.name"]), "Orbit");
        assert_eq!(
            guest.git(&["config", "--local", "user.email"]),
            "orbit@orbit.test"
        );
        assert_eq!(
            origin.seen_token.borrow().as_deref(),
            Some("ghs_secrettoken123")
        );
        for run in guest.runs.borrow().iter() {
            assert!(
                !format!("{run:?}").contains("ghs_secrettoken123"),
                "{run:?}"
            );
        }
        assert!(!origin.bundles.borrow()[0].exists());
        assert!(
            std::fs::read_dir(&guest.home)
                .expect("home")
                .next()
                .is_none(),
            "the guest copy is removed"
        );
        // The checkout is what `instance.task_verify` later reads.
        verify(
            &guest,
            &json!({"instance_id": 7, "branch": "orbit/task-7", "commit": pinned}),
        )
        .expect("verified");
    }

    #[test]
    fn the_first_checkout_of_the_base_branch_itself_lands_on_the_pinned_commit() {
        let (_, origin, _, pinned) = fixture();
        let guest = LocalGuest::new();
        let mut source = first("https://github.com/acme/shop.git");
        source.branch = "main";
        let commit = first_checkout(&guest, &origin, None, 7, &source).expect("checkout");
        assert_eq!(commit, pinned);
        assert_eq!(guest.git(&["symbolic-ref", "HEAD"]), "refs/heads/main");
        assert_eq!(guest.git(&["rev-parse", "refs/heads/main"]), pinned);
        assert_eq!(
            guest.git(&["rev-parse", "refs/remotes/origin/main"]),
            pinned
        );
    }

    #[test]
    fn the_first_checkout_refuses_a_credential_url_or_bad_branches_before_fetching() {
        let (_, origin, ..) = fixture();
        let guest = LocalGuest::new();
        for url in [
            "https://x-access-token:ghs_abc@github.com/acme/shop.git",
            "http://github.com/acme/shop.git",
            "https://github.com/acme/shop.git\nx",
        ] {
            let error = first_checkout(&guest, &origin, None, 7, &first(url)).unwrap_err();
            assert!(!error.contains("ghs_abc"), "{error}");
        }
        let mut bad = first("https://github.com/acme/shop.git");
        bad.branch = "-x";
        assert!(first_checkout(&guest, &origin, None, 7, &bad).is_err());
        assert!(origin.seen_token.borrow().is_none());
        assert!(guest.runs.borrow().is_empty());
    }

    #[test]
    fn a_failed_first_checkout_leaves_no_bundle_on_either_side() {
        let (_, origin, ..) = fixture();
        let guest = LocalGuest::new();
        *guest.copy_fails.borrow_mut() = Some("into");
        assert!(
            first_checkout(
                &guest,
                &origin,
                None,
                7,
                &first("https://github.com/acme/shop.git")
            )
            .is_err()
        );
        assert!(!origin.bundles.borrow()[0].exists());
        assert!(
            std::fs::read_dir(&guest.home)
                .expect("home")
                .next()
                .is_none()
        );
    }

    #[test]
    fn a_malformed_merge_base_order_never_echoes_the_token() {
        let (guest, origin, ..) = fixture();
        let mut bad = merge_order(&"a".repeat(40), &"b".repeat(40), &"c".repeat(40));
        bad["instance_id"] = json!("ghs_secrettoken123");
        let error = merge_base(&guest, &origin, None, &bad).expect_err("params");
        assert_eq!(error.code(), "validation.failed");
        assert!(!error.message().contains("ghs_secrettoken123"));
    }

    #[test]
    fn the_credential_line_takes_only_a_token_and_an_https_host() {
        assert_eq!(
            credential_line("https://github.com/acme/shop.git", "ghs_abc").as_deref(),
            Ok("https://x-access-token:ghs_abc@github.com")
        );
        assert!(credential_line("http://github.com/x", "ghs_abc").is_err());
        assert!(credential_line("https://github.com/x", "a b").is_err());
    }
}
