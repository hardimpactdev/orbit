//! `instance.task_verify` and `instance.task_merge_base` for a task clone.
//!
//! Git that needs a credential runs on the host. `instance.task_merge_base` fetches the pinned default-branch commit into
//! a host mirror with the Gateway's short-lived read `source_token`, bundles what the clone lacks, copies that bundle into
//! the guest with `vmpal cp` and unpacks it there, so the token never reaches the guest. Both orders keep the Linux
//! executor's error codes (`executor/instance/publish.rs`).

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
    /// Fetches `branch` of `url` into the mirror of `instance_id` and answers its commit.
    fn fetch(
        &self,
        instance_id: u64,
        url: &str,
        branch: &str,
        token: &str,
    ) -> Result<Option<String>, String>;

    /// Writes `branch` of the mirror to the bundle `file`, leaving out what `exclude` reaches.
    fn bundle(
        &self,
        instance_id: u64,
        branch: &str,
        exclude: &str,
        file: &Path,
    ) -> Result<(), String>;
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

    fn mirror(&self, instance_id: u64) -> Result<String, String> {
        self.root
            .join("instance-repositories")
            .join(format!("{instance_id}.git"))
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
        token: &str,
    ) -> Result<Option<String>, String> {
        let mirror = self.mirror(instance_id)?;
        if let Some(parent) = Path::new(&mirror).parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create mirror folder: {e}"))?;
        }
        let mut system = NodeSystem::new();
        let credential = system.blob_of(credential_line(url, token)?);
        let reference = format!("refs/heads/{branch}");
        let input = FetchInput::mirror(&mirror, url, &reference, Some(credential))
            .map_err(|e| e.to_string())?;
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
}

fn unavailable(detail: impl std::fmt::Display) -> ActionError {
    tracing::warn!(%detail, "merge base unavailable");
    ActionError::coded(
        "tasks.merge_base_unavailable",
        "Could not bring the pinned default-branch commit into the task checkout.",
    )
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
            &order.source_token,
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
        fn fetch(&self, _: u64, _: &str, _: &str, token: &str) -> Result<Option<String>, String> {
            *self.seen_token.borrow_mut() = Some(token.to_owned());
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
