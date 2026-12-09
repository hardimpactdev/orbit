//! Task publication services exposed only through the typed extension Host.

use orbit_extension::{HostResult, Refusal, ReviewedPullRequest, TaskPullRequest};
use orbit_proto::{
    action,
    instance_check::Commit,
    instance_publish::{Export, HEAD_DRIFT, MAX_BUNDLE_BYTES, TaskCheckout, UPLOAD_TIMEOUT},
};
use uuid::Uuid;

use crate::{
    AppState,
    api::ApiError,
    db::{github as gdb, instances},
    github::{Repository, git_push, task_pr},
    objects,
    operations::{self, instances as operations_instances},
};

struct Target {
    node: String,
    base_commit: Commit,
    base_branch: String,
    repository: Repository,
    checkout: TaskCheckout,
}

async fn target(id: i64, commit: Commit) -> HostResult<Target> {
    let unavailable = || {
        Refusal::conflict(
            "tasks.instance_unavailable",
            "Publication needs an active restricted Instance and its task branch.",
        )
    };
    let (instance, project) = operations_instances::load(id)
        .await
        .map_err(|_| unavailable())?;
    if instance.is_production()
        || instance.status != instances::status::ACTIVE
        || instance.power != instances::power::AWAKE
        || !instances::restricted_guest(id)
            .await
            .map_err(ApiError::from)?
    {
        return Err(unavailable());
    }
    let repository = project
        .repository_identity
        .as_deref()
        .filter(|_| project.source_access == "github_app")
        .and_then(|identity| Repository::parse(identity).ok())
        .ok_or_else(|| {
            Refusal::conflict(
                "tasks.github_app_required",
                "Publication requires a GitHub App repository.",
            )
        })?;
    let branch = instance.branch.ok_or_else(unavailable)?;
    let base_branch = match project.default_branch {
        Some(branch) => branch,
        None => {
            let seed = instance.source_instance_id.ok_or_else(unavailable)?;
            instances::get(seed)
                .await
                .map_err(ApiError::from)?
                .and_then(|seed| seed.branch)
                .ok_or_else(unavailable)?
        }
    };
    if branch != instance.name || branch == base_branch {
        return Err(unavailable());
    }
    Ok(Target {
        node: instance.node,
        base_commit: instance
            .starting_commit
            .as_deref()
            .and_then(Commit::parse)
            .ok_or_else(unavailable)?,
        base_branch,
        repository,
        checkout: TaskCheckout {
            instance_id: u64::try_from(id).map_err(|_| unavailable())?,
            branch,
            commit,
        },
    })
}

fn node_failure(error: operations::JobError) -> Refusal {
    let code = match error.code() {
        HEAD_DRIFT => HEAD_DRIFT,
        orbit_proto::rpc::CANCELLED => orbit_proto::rpc::CANCELLED,
        "node.offline" => "node.offline",
        _ => "tasks.bundle_failed",
    };
    Refusal::conflict(code, orbit_redact::redact_credentials(error.message()))
}

pub(crate) async fn export(state: &AppState, id: i64, commit: Commit) -> HostResult<Vec<u8>> {
    let target = target(id, commit).await?;
    let failure = || {
        Refusal::new(
            502,
            "tasks.bundle_failed",
            "Could not transfer the reviewed branch from its node.",
        )
    };
    operations::require_online(state, &target.node)
        .await
        .map_err(node_failure)?;
    objects::ensure_out_bucket(state, &target.node)
        .await
        .map_err(|_| failure())?;
    let object = Uuid::new_v4();
    let result = operations::send_action(
        state,
        &target.node,
        action::INSTANCE_TASK_EXPORT,
        serde_json::json!(Export {
            checkout: target.checkout,
            base: target.base_commit,
            object
        }),
    )
    .await;
    let name = object.to_string();
    if let Err(error) = result {
        objects::delete(state, objects::Place::Out(&target.node), &name).await;
        return Err(node_failure(error));
    }
    match tokio::time::timeout(
        UPLOAD_TIMEOUT,
        objects::take_node_object(state, &target.node, &name, MAX_BUNDLE_BYTES),
    )
    .await
    {
        Ok(Ok(bytes)) => Ok(bytes),
        _ => {
            objects::delete(state, objects::Place::Out(&target.node), &name).await;
            Err(failure())
        }
    }
}

pub(crate) async fn push(
    state: &AppState,
    id: i64,
    commit: Commit,
    bundle: Vec<u8>,
) -> HostResult<()> {
    let target = target(id, commit).await?;
    task_pr::with_token(&state.github_api, &target.repository, async |token| {
        let url = format!(
            "https://github.com/{}/{}.git",
            target.repository.owner, target.repository.name
        );
        let remote = git_push::Remote::GitHub { url: &url, token };
        #[cfg(test)]
        let remote = state
            .task_git_remote
            .as_deref()
            .map_or(remote, git_push::Remote::Local);
        git_push::push(
            &bundle,
            &target.base_commit,
            &target.checkout,
            remote,
            async || {
                operations::require_online(state, &target.node)
                    .await
                    .map_err(node_failure)?;
                operations::send_action(
                    state,
                    &target.node,
                    action::INSTANCE_TASK_VERIFY,
                    serde_json::json!(target.checkout),
                )
                .await
                .map_err(node_failure)?;
                Ok(())
            },
        )
        .await
    })
    .await
}

pub(crate) async fn ready(
    state: &AppState,
    id: i64,
    review: ReviewedPullRequest,
) -> HostResult<TaskPullRequest> {
    let target = target(id, review.commit.clone()).await?;
    let app = gdb::app().await.map_err(ApiError::from)?.ok_or_else(|| {
        Refusal::conflict(
            "tasks.github_app_required",
            "The Gateway has no GitHub App.",
        )
    })?;
    task_pr::with_token(&state.github_api, &target.repository, async |token| {
        let branch = task_pr::Branch {
            repository: &target.repository,
            head: &target.checkout.branch,
            base: &target.base_branch,
            app_slug: &app.identity.slug,
        };
        task_pr::ready(&state.github_api, token, branch, review).await
    })
    .await
}
