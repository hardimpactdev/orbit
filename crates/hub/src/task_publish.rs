//! Task publication services exposed only through the typed extension Host.

use orbit_extension::{
    HostResult, PublishedPullRequest, Refusal, ReviewedPullRequest,
    task_merge::{BaseUpdate, BaseUpdateVerdict},
};
use orbit_proto::{
    action,
    instance_check::{Commit, MergeRound},
    instance_publish::{
        Export, FetchMergeBase, HEAD_DRIFT, MAX_BUNDLE_BYTES, TaskCheckout, UPLOAD_TIMEOUT,
    },
};
use uuid::Uuid;

use crate::{
    AppState,
    api::ApiError,
    db::{github as gdb, instances, schedules::workflow::Publication},
    github::{
        Repository,
        git_push::{self, grouped},
        task_pr,
    },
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

fn unavailable() -> Refusal {
    Refusal::conflict(
        "tasks.instance_unavailable",
        "Publication needs an active restricted Instance and its task branch.",
    )
}

/// The publication target of an Instance the node can read now.
async fn target(id: i64, commit: Commit) -> HostResult<Target> {
    let (awake, target) = located(id, commit).await?;
    if awake {
        Ok(target)
    } else {
        Err(unavailable())
    }
}

/// The publication target, and whether its Instance is awake.
async fn located(id: i64, commit: Commit) -> HostResult<(bool, Target)> {
    let (instance, project) = operations_instances::load(id)
        .await
        .map_err(|_| unavailable())?;
    if instance.is_production()
        || instance.status != instances::status::ACTIVE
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
    let awake = instance.power == instances::power::AWAKE;
    let target = Target {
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
    };
    Ok((awake, target))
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

pub(crate) async fn prepare_merge(state: &AppState, id: i64, round: MergeRound) -> HostResult<()> {
    let target = target(id, round.head).await?;
    if target.base_branch != round.base_branch {
        return Err(Refusal::conflict(
            "tasks.merge_base_changed",
            "The pull request no longer targets the Project's default branch.",
        ));
    }
    operations::require_online(state, &target.node)
        .await
        .map_err(node_failure)?;
    let token = crate::github::token::repository_token(
        &state.github_api,
        &target.repository,
        crate::github::Access::Read,
    )
    .await
    .map_err(|_| {
        Refusal::conflict(
            "tasks.github_token_unavailable",
            "Could not read the Project's default branch.",
        )
    })?;
    let order = FetchMergeBase {
        checkout: target.checkout,
        base: round.base,
        base_branch: round.base_branch,
        starting_commit: target.base_commit,
        repository_url: target.repository.https_url(),
        source_token: token.token,
    };
    operations::send_action(
        state,
        &target.node,
        action::INSTANCE_TASK_MERGE_BASE,
        serde_json::json!(order),
    )
    .await
    .map_err(|error| {
        let code = match error.code() {
            "tasks.merge_base_changed" => "tasks.merge_base_changed",
            "tasks.merge_base_unavailable" => "tasks.merge_base_unavailable",
            _ => return node_failure(error),
        };
        Refusal::conflict(code, orbit_redact::redact_credentials(error.message()))
    })?;
    Ok(())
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

/// Refuses a checkout that no longer has the commit on its branch.
async fn verify(state: &AppState, target: &Target) -> HostResult<()> {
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
}

pub(crate) async fn push(
    state: &AppState,
    id: i64,
    commit: Commit,
    expected_head: Option<Commit>,
    bundle: Vec<u8>,
) -> HostResult<()> {
    let target = target(id, commit).await?;
    task_pr::with_token(&state.github_api, &target.repository, async |token| {
        let url = target.repository.https_url();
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
            expected_head.as_ref(),
            remote,
            async || verify(state, &target).await,
        )
        .await
    })
    .await
}

/// Proves a task pull request's update from objects fetched with a read-only token, never from its Instance.
pub(crate) async fn prove_base_update(
    state: &AppState,
    project: i64,
    update: BaseUpdate,
) -> HostResult<BaseUpdateVerdict> {
    let unavailable = || {
        Refusal::conflict(
            "tasks.base_update_unavailable",
            "Could not read the pull request update from GitHub.",
        )
    };
    let repository = crate::db::projects::get_project_by_id(project)
        .await
        .map_err(|_| unavailable())?
        .as_ref()
        .and_then(crate::github::token::project_repository)
        .ok_or_else(unavailable)?;
    let token = crate::github::token::repository_token(
        &state.github_api,
        &repository,
        crate::github::Access::Read,
    )
    .await
    .map_err(|_| unavailable())?;
    let token = zeroize::Zeroizing::new(token.token);
    let url = repository.https_url();
    let remote = git_push::Remote::GitHub {
        url: &url,
        token: &token,
    };
    #[cfg(test)]
    let remote = state
        .task_git_remote
        .as_deref()
        .map_or(remote, git_push::Remote::Local);
    git_push::base_update::prove(&update, remote).await
}

async fn app() -> HostResult<gdb::App> {
    gdb::app()
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| Refusal::conflict("tasks.github_app_required", "The Hub has no GitHub App."))
}

pub(crate) async fn ready(
    state: &AppState,
    id: i64,
    review: ReviewedPullRequest,
) -> HostResult<PublishedPullRequest> {
    // Only GitHub changes: a parked Instance need not wake for its pull request's text.
    let (_, target) = located(id, review.commit.clone()).await?;
    let app = app().await?;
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

/// Tries once to publish the commit of a `workflow` run as the one pull request of its branch.
///
/// Whatever an earlier try left counts, so a try after a crash never opens a second pull request: a branch that has the
/// run's commit is not pushed again, and the pull request that is open on it is updated in place. A branch or a pull
/// request that the Hub did not leave there is refused and stays as it is.
pub(crate) async fn publish_run(
    state: &AppState,
    run: &Publication,
) -> HostResult<PublishedPullRequest> {
    let commit = |text: &str| Commit::parse(text).ok_or_else(unavailable);
    let head = commit(&run.head_commit)?;
    let published: Vec<Commit> = run
        .published
        .iter()
        .filter_map(|text| Commit::parse(text))
        .collect();
    // An adoption changes GitHub alone. Only a push needs the Instance awake.
    let (_, target) = located(run.instance_id, head.clone()).await?;
    if run.branch == target.base_branch {
        return Err(Refusal::conflict(
            "workflow.publish_branch_default",
            "The publish branch is the Project's default branch.",
        ));
    }
    let base = commit(&run.base_commit)?;
    let app = app().await?;
    let api = &state.github_api;
    task_pr::with_token(api, &target.repository, async |token| {
        let branch = task_pr::Branch {
            repository: &target.repository,
            head: &run.branch,
            base: &target.base_branch,
            app_slug: &app.identity.slug,
        };
        let url = target.repository.https_url();
        let remote = git_push::Remote::GitHub { url: &url, token };
        #[cfg(test)]
        let remote = state
            .task_git_remote
            .as_deref()
            .map_or(remote, git_push::Remote::Local);
        task_pr::check_owned(api, token, &branch)
            .await
            .map_err(foreign)?;
        let found = grouped::head(&run.branch, remote).await?;
        let step = grouped::step(found, &head, &published)?;
        grouped::check_base(&base, &target.base_branch, remote).await?;
        if let grouped::Step::Push(replaced) = step {
            let bundle = export(state, run.instance_id, head.clone()).await?;
            grouped::push(
                &bundle,
                &base,
                &target.checkout,
                &run.branch,
                replaced.as_ref(),
                remote,
                async || verify(state, &target).await,
            )
            .await?;
        }
        let review = ReviewedPullRequest {
            draft: false,
            commit: head.clone(),
            title: run.title.clone(),
            body: run.body.clone(),
            pull_request: None,
        };
        task_pr::ready(api, token, branch, review)
            .await
            .map_err(foreign)
    })
    .await
}

/// A pull request that is not the Hub's is a conflict of the publish branch.
fn foreign(refusal: Refusal) -> Refusal {
    match refusal.code {
        task_pr::UNOWNED | task_pr::AMBIGUOUS => grouped::conflict(),
        _ => refusal,
    }
}
