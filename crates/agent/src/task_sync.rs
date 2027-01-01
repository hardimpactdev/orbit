//! Fast-forward a proven push in the task guest. Both executors run the same
//! hardened Git commands as the guest account. Only the host talks to GitHub.

use orbit_proto::{
    ActionError,
    instance_publish::{CHECKOUT_DIRTY, HEAD_DRIFT, SyncTaskHead},
};
use serde_json::Value;

/// Validate before using the branch in a refspec. Never report the order's read grant.
pub fn order(params: &Value) -> Result<SyncTaskHead, ActionError> {
    let invalid = || ActionError::coded("validation.failed", "Invalid task sync order.");
    let order: SyncTaskHead = serde_json::from_value(params.clone()).map_err(|_| invalid())?;
    if !orbit_proto::is_valid_branch(&order.checkout.branch)
        || order.checkout.commit == order.published
    {
        return Err(invalid());
    }
    Ok(order)
}

pub fn unavailable() -> ActionError {
    ActionError::coded(
        "tasks.bundle_failed",
        "Could not transfer the published task branch to the checkout.",
    )
}

pub fn drift() -> ActionError {
    ActionError::coded(
        HEAD_DRIFT,
        "The task branch cannot fast-forward from the delivery to the published commit.",
    )
}

/// Arguments are the bundle (absolute or relative to the guest home), branch, delivery and published commit.
/// Import objects without updating any refs. Even a retry at the published head must prove ancestry and cleanliness.
pub const APPLY: &str = r#"
bundle=$1
case "$bundle" in /*) ;; *) bundle="$(cd ~ && pwd)/$bundle" ;; esac
[ -f "$bundle" ] && [ ! -L "$bundle" ] || exit 1
ref="refs/heads/$2"
orbit_git bundle verify --quiet -- "$bundle"
pin=$(orbit_git bundle list-heads -- "$bundle" "$ref")
[ "$pin" = "$4 $ref" ] || exit 10
orbit_git_with_protocol file -c gc.auto=0 -c maintenance.auto=false fetch --quiet --no-tags --no-write-fetch-head --no-recurse-submodules -- "$bundle" "$ref"
orbit_git merge-base --is-ancestor "$3" "$4" || exit 10
clean() {
    branch=$(orbit_git symbolic-ref --quiet HEAD) || exit 10
    [ "$branch" = "$ref" ] || exit 10
    changes=$(orbit_git status --porcelain --untracked-files=all --ignore-submodules=none)
    [ -z "$changes" ] || exit 11
}
clean
head=$(orbit_git rev-parse --verify HEAD)
if [ "$head" = "$3" ]; then
    orbit_git merge --quiet --ff-only --no-autostash --no-overwrite-ignore -- "$4" || exit 10
    clean
fi
[ "$(orbit_git rev-parse --verify HEAD)" = "$4" ] || exit 10
"#;

/// The Incus command runs in the task checkout under its owning uid.
#[must_use]
pub fn linux_argv(order: &SyncTaskHead, bundle: &str) -> Vec<String> {
    vec![
        "/bin/bash".into(),
        "-ec".into(),
        orbit_git::HardenedGit::script(APPLY),
        "orbit-sync".into(),
        bundle.into(),
        order.checkout.branch.clone(),
        order.checkout.commit.as_str().into(),
        order.published.as_str().into(),
    ]
}

pub fn result(code: i64) -> Result<Value, ActionError> {
    match code {
        0 => Ok(Value::Null),
        10 => Err(drift()),
        11 => Err(ActionError::coded(
            CHECKOUT_DIRTY,
            "The task checkout has uncommitted or untracked changes.",
        )),
        _ => Err(unavailable()),
    }
}
