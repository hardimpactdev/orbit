//! The host exports only committed Git objects. The guest sees no credential.

use orbit_git::{At, BundleInput, Failure, NodeSystem, bundle_ensure, verify_checkout};
use orbit_proto::{
    ActionError,
    instance_publish::{Export, HEAD_DRIFT, MAX_BUNDLE_BYTES, TaskCheckout, UPLOAD_TIMEOUT},
    object,
};
use serde_json::Value;

use super::{Context, WORKSPACE, container_name, git_at, parse, project};
use crate::executor::cancellation;

fn drift() -> ActionError {
    ActionError::coded(
        HEAD_DRIFT,
        "The task checkout no longer matches the reviewed branch and commit.",
    )
}

fn git_failure(error: Failure) -> ActionError {
    if matches!(
        error.code,
        "git.bundle_head_mismatch" | "git.ref_missing" | "git.ref_symbolic"
    ) {
        return drift();
    }
    ActionError::coded(
        "tasks.bundle_failed",
        "Could not read the task checkout for publication.",
    )
}

fn checked(system: &NodeSystem, at: &At, checkout: &TaskCheckout) -> Result<(), ActionError> {
    cancellation::checkpoint()?;
    if verify_checkout(
        system,
        WORKSPACE,
        Some(at),
        &checkout.branch,
        checkout.commit.as_str(),
    )
    .map_err(git_failure)?
    {
        Ok(())
    } else {
        Err(drift())
    }
}

pub(in crate::executor) fn verify(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let order: TaskCheckout = parse(params)?;
    let system = NodeSystem::new();
    let at = git_at(&project(&ctx.roles), &container_name(order.instance_id))?;
    checked(&system, &at, &order)?;
    Ok(Value::Null)
}

pub(in crate::executor) fn export(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let Export {
        checkout,
        object,
        base,
    } = parse(params)?;
    let failed = || {
        ActionError::coded(
            "tasks.bundle_failed",
            "Could not transfer the reviewed branch from its node.",
        )
    };
    let nats = ctx.nats.as_ref().ok_or_else(failed)?;
    let system = NodeSystem::new();
    let at = git_at(&project(&ctx.roles), &container_name(checkout.instance_id))?;
    checked(&system, &at, &checkout)?;
    let directory = tempfile::tempdir().map_err(|_| failed())?;
    let bundle = directory.path().join("reviewed.bundle");
    let path = bundle.to_str().ok_or_else(failed)?;
    let input = BundleInput::from_guest(
        WORKSPACE,
        &checkout.branch,
        path,
        at.clone(),
        checkout.commit.as_str(),
    )
    .and_then(|input| input.excluding(vec![base.as_str().to_owned()]))
    .map_err(git_failure)?;
    bundle_ensure(&system, &input).map_err(git_failure)?;
    checked(&system, &at, &checkout)?;
    nats.runtime.block_on(async {
        let mut reader = tokio::fs::File::open(&bundle).await.map_err(|_| failed())?;
        let js = async_nats::jetstream::new(nats.client.clone());
        let bucket = object::out_bucket(&ctx.subject_prefix, &ctx.node);
        tokio::time::timeout(
            UPLOAD_TIMEOUT,
            object::write(
                &js,
                &bucket,
                &object.to_string(),
                &mut reader,
                MAX_BUNDLE_BYTES,
            ),
        )
        .await
        .map_err(|_| failed())?
        .map_err(|_| failed())?;
        Ok(Value::Null)
    })
}
