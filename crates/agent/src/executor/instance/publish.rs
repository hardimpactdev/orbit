//! The host exports only committed Git objects. The guest sees no credential.

use std::path::Path;

use orbit_agent::lane::Lane;
use orbit_git::{At, BundleInput, Failure, FetchInput, NodeSystem, bundle_ensure, verify_checkout};
use orbit_proto::{
    ActionError,
    bulk::Carrier,
    instance_publish::{
        Export, FetchMergeBase, HEAD_DRIFT, MAX_BUNDLE_BYTES, TaskCheckout, UPLOAD_TIMEOUT,
    },
    object,
};
use serde_json::Value;

use super::{AGENT_UID, Context, WORKSPACE, container_name, git_at, incus, parse, project_of};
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
    let at = git_at(
        &project_of(&ctx.roles, order.instance_id)?,
        &container_name(order.instance_id),
    )?;
    checked(&system, &at, &order)?;
    Ok(Value::Null)
}

pub(in crate::executor) fn export(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let Export {
        checkout,
        object,
        base,
        carrier,
    } = parse(params)?;
    let failed = || {
        ActionError::coded(
            "tasks.bundle_failed",
            "Could not transfer the reviewed branch from its node.",
        )
    };
    let sender = Sender::of(ctx, carrier).ok_or_else(failed)?;
    let system = NodeSystem::new();
    let at = git_at(
        &project_of(&ctx.roles, checkout.instance_id)?,
        &container_name(checkout.instance_id),
    )?;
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
    sender.send(&object.to_string(), &bundle).map_err(|error| {
        tracing::warn!(%error, "send a reviewed branch to the Hub");
        failed()
    })?;
    Ok(Value::Null)
}

/// What takes a bundle from this node to the Hub.
enum Sender<'c> {
    /// This node's out-bucket.
    Nats {
        nats: &'c crate::executor::Nats,
        bucket: String,
    },
    /// The upload the Hub's artifact store expects.
    Bulk(&'c Lane),
}

impl<'c> Sender<'c> {
    /// None when this agent has no such carrier.
    fn of(ctx: &'c Context, carrier: Carrier) -> Option<Self> {
        Some(match carrier {
            Carrier::Nats => Self::Nats {
                nats: ctx.nats.as_ref()?,
                bucket: object::out_bucket(&ctx.subject_prefix, &ctx.node),
            },
            Carrier::Bulk => Self::Bulk(ctx.lane.as_ref()?),
        })
    }

    fn send(&self, name: &str, bundle: &Path) -> Result<(), String> {
        match self {
            Self::Nats { nats, bucket } => nats.runtime.block_on(async {
                let mut reader = tokio::fs::File::open(bundle)
                    .await
                    .map_err(|e| format!("open the bundle: {e}"))?;
                let js = async_nats::jetstream::new(nats.client.clone());
                tokio::time::timeout(
                    UPLOAD_TIMEOUT,
                    object::write(&js, bucket, name, &mut reader, MAX_BUNDLE_BYTES),
                )
                .await
                .map_err(|_| "the upload exceeded its deadline")?
                .map(drop)
            }),
            Self::Bulk(lane) => lane
                .upload(name, bundle, MAX_BUNDLE_BYTES, UPLOAD_TIMEOUT)
                .map(drop)
                .map_err(|e| e.to_string()),
        }
    }
}

pub(in crate::executor) fn fetch_merge_base(
    ctx: &Context,
    params: &Value,
) -> Result<Value, ActionError> {
    let order: FetchMergeBase = parse(params)?;
    let failed = || {
        ActionError::coded(
            "tasks.merge_base_unavailable",
            "Could not bring the pinned default-branch commit into the task checkout.",
        )
    };
    if !super::valid_branch(&order.base_branch) || order.base_branch == order.checkout.branch {
        return Err(failed());
    }
    let project = project_of(&ctx.roles, order.checkout.instance_id)?;
    let name = container_name(order.checkout.instance_id);
    let at = git_at(&project, &name)?;
    let system = NodeSystem::new();
    checked(&system, &at, &order.checkout)?;
    let mirror = super::mirror(&ctx.roles, order.checkout.instance_id);
    let head = super::fetch(
        &mirror,
        &order.repository_url,
        &order.base_branch,
        true,
        Some(&order.source_token),
    )
    .map_err(|_| failed())?;
    if head.as_deref() != Some(order.base.as_str()) {
        return Err(ActionError::coded(
            "tasks.merge_base_changed",
            "The default branch advanced before the merge round could start.",
        ));
    }

    let dir = tempfile::tempdir().map_err(|_| failed())?;
    let path = dir.path().join("base.bundle");
    let path = path.to_str().ok_or_else(failed)?;
    let reference = format!("refs/heads/{}", order.base_branch);
    let bundle = BundleInput::new(&mirror, &reference, path)
        .and_then(|input| input.excluding(vec![order.starting_commit.as_str().to_owned()]))
        .map_err(|_| failed())?;
    bundle_ensure(&system, &bundle).map_err(|_| failed())?;
    cancellation::checkpoint()?;
    let guest = format!("/tmp/orbit-merge-{}.bundle", uuid::Uuid::new_v4());
    incus::push_node_file(
        &project,
        &name,
        path,
        &guest,
        (AGENT_UID, AGENT_UID, "0600"),
    )
    .map_err(|_| failed())?;
    let tracking = format!("refs/remotes/origin/{}", order.base_branch);
    let fetched = FetchInput::bundle(WORKSPACE, &guest, &reference, &tracking, Some(at.clone()))
        .and_then(|input| orbit_git::fetch(&system, &input));
    incus::remove_file(&project, &name, &guest).map_err(|_| failed())?;
    if fetched.map_err(|_| failed())?.commit.as_deref() != Some(order.base.as_str()) {
        return Err(failed());
    }
    checked(&system, &at, &order.checkout)?;
    Ok(Value::Null)
}
