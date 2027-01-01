//! Task publication services exposed only through the typed extension Host.

use orbit_extension::{
    HostResult, PublishedPullRequest, Refusal, ReviewedPullRequest, TaskBranchBundle,
    task_merge::{BaseUpdate, BaseUpdateVerdict},
};
use orbit_proto::{
    action,
    instance_check::{Commit, MergeRound},
    instance_publish::{
        CHECKOUT_DIRTY, Export, FetchMergeBase, HEAD_DRIFT, MAX_BUNDLE_BYTES, SyncTaskHead,
        TaskCheckout, UPLOAD_TIMEOUT,
    },
};
use uuid::Uuid;

use crate::{
    AppState,
    api::ApiError,
    api::instances::schedule_runs::verify_clean,
    bulk::{self, Carrier, Kind},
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
        CHECKOUT_DIRTY => CHECKOUT_DIRTY,
        orbit_proto::rpc::CANCELLED => orbit_proto::rpc::CANCELLED,
        "node.offline" => "node.offline",
        // The node refused the Hub's ticket for its upload.
        code => bulk::ticket_refusal(code).unwrap_or("tasks.bundle_failed"),
    };
    Refusal::conflict(code, orbit_redact::redact_credentials(error.message()))
}

async fn read_token(state: &AppState, target: &Target) -> HostResult<String> {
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
            "Could not read the Project's repository.",
        )
    })?;
    Ok(token.token)
}

pub(crate) async fn sync_head(
    state: &AppState,
    id: i64,
    delivered: Commit,
    published: Commit,
) -> HostResult<()> {
    let target = target(id, delivered).await?;
    let order = SyncTaskHead {
        source_token: read_token(state, &target).await?,
        checkout: target.checkout,
        published,
        starting_commit: target.base_commit,
        repository_url: target.repository.https_url(),
    };
    operations::send_action(
        state,
        &target.node,
        action::INSTANCE_TASK_SYNC,
        serde_json::json!(order),
    )
    .await
    .map_err(node_failure)?;
    Ok(())
}

pub(crate) async fn prepare_merge(state: &AppState, id: i64, round: MergeRound) -> HostResult<()> {
    let target = target(id, round.head).await?;
    if target.base_branch != round.base_branch {
        return Err(Refusal::conflict(
            "tasks.merge_base_changed",
            "The pull request no longer targets the Project's default branch.",
        ));
    }
    let order = FetchMergeBase {
        source_token: read_token(state, &target).await?,
        checkout: target.checkout,
        base: round.base,
        base_branch: round.base_branch,
        starting_commit: target.base_commit,
        repository_url: target.repository.https_url(),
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
    let carrier = bulk::hub_carrier(state, &target.node)
        .await
        .map_err(|error| match error.code() {
            bulk::PIN_MISMATCH => Refusal::conflict(bulk::PIN_MISMATCH, error.message()),
            bulk::NO_ENDPOINT => Refusal::new(503, bulk::NO_ENDPOINT, error.message()),
            _ => failure(),
        })?;
    let object = Uuid::new_v4();
    let name = object.to_string();
    // Over NATS the bundle comes back in the bucket of who the node is now.
    let _held = orbit_hub_core::node_wire::hold(state, &target.node)
        .await
        .map_err(node_failure)?;
    objects::expect_from_node(
        state,
        carrier,
        &target.node,
        &name,
        Kind::TaskBundle,
        MAX_BUNDLE_BYTES,
        false,
    )
    .await
    .map_err(|_| failure())?;
    let result = operations::send_action(
        state,
        &target.node,
        action::INSTANCE_TASK_EXPORT,
        serde_json::json!(Export {
            checkout: target.checkout,
            base: target.base_commit,
            object,
            carrier,
        }),
    )
    .await;
    let place = objects::Place::Out(&target.node);
    if let Err(error) = result {
        objects::discard(state, carrier, place, &name).await;
        return Err(node_failure(error));
    }
    let taken = async {
        match carrier {
            Carrier::Nats => {
                objects::take_node_object(state, &target.node, &name, MAX_BUNDLE_BYTES).await
            }
            Carrier::Bulk => {
                let id = orbit_hub_core::node_wire::identity(&target.node).await;
                let id = id.map_err(|error| error.to_string())?;
                let taken = state.artifacts.take(&id, &name, MAX_BUNDLE_BYTES);
                taken
                    .await
                    .map(|(bytes, _)| bytes)
                    .map_err(|error| error.to_string())
            }
        }
    };
    if let Ok(Ok(bytes)) = tokio::time::timeout(UPLOAD_TIMEOUT, taken).await {
        Ok(bytes)
    } else {
        objects::discard(state, carrier, place, &name).await;
        Err(failure())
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

/// Exports the task branch at `commit` and proves that the bundle restores it onto the repository's default branch. The
/// token is read-only and nothing is pushed: work nobody reviewed never reaches a branch that CI or a merge looks at.
pub(crate) async fn preserve(
    state: &AppState,
    id: i64,
    commit: Commit,
) -> HostResult<TaskBranchBundle> {
    let bundle = export(state, id, commit.clone()).await?;
    let target = target(id, commit).await?;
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
    let token = zeroize::Zeroizing::new(token.token);
    let url = target.repository.https_url();
    let remote = git_push::Remote::GitHub {
        url: &url,
        token: &token,
    };
    #[cfg(test)]
    let remote = state
        .task_git_remote
        .as_deref()
        .map_or(remote, git_push::Remote::Local);
    git_push::recovery::prove(
        &bundle,
        &target.base_commit,
        &target.base_branch,
        &target.checkout,
        remote,
    )
    .await?;
    Ok(TaskBranchBundle {
        repository: url,
        branch: target.checkout.branch,
        base_branch: target.base_branch,
        base: target.base_commit,
        bundle,
    })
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
/// run's commit is not pushed again, and the pull request that is open on it is updated in place. Another commit is
/// replaced only while the Hub's own pull request is open on it and it is the last one published ([`grouped::step`]).
/// Every other branch or pull request is refused and stays as it is.
pub(crate) async fn publish_run(
    state: &AppState,
    run: &Publication,
) -> HostResult<PublishedPullRequest> {
    let commit = |text: &str| Commit::parse(text).ok_or_else(unavailable);
    let head = commit(&run.head_commit)?;
    let published = run.published.as_deref().and_then(Commit::parse);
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
        let open = task_pr::owned(api, token, &branch).await.map_err(foreign)?;
        let found = grouped::head(&run.branch, remote).await?;
        let step = grouped::step(found, &head, published.as_ref(), open.is_some())?;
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
                async || {
                    let checkout = TaskCheckout {
                        instance_id: target.checkout.instance_id,
                        branch: target.checkout.branch.clone(),
                        commit: head.clone(),
                    };
                    verify_clean(state, &target.node, checkout)
                        .await
                        .map_err(node_failure)
                },
            )
            .await?;
        }
        let review = ReviewedPullRequest {
            draft: false,
            preserve_body: false,
            commit: head.clone(),
            title: run.title.clone(),
            body: run.body.clone(),
            // The one just seen, so that none replaces it when it closes in between.
            pull_request: open,
        };
        task_pr::ready_for_review(api, token, branch, review)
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

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use laravel::Application;
    use orbit_proto::ActionResult;
    use serde_json::{Value, json};

    use super::*;
    use crate::api::tests::{TestState, state};
    use crate::bus::{Bus, fake::Agent};
    use crate::db;
    use orbit_hub_core::testing::instance_on;

    const NODE: &str = "dev";

    /// A node that sends its bundle up the bulk lane, and fails an export over NATS after it was asked.
    fn exporting_app() -> Application {
        crate::app::testing_with(|s| {
            let store = s.artifacts.clone();
            let agent = Agent::new_asked(move |asked, kind, params| {
                assert_eq!((asked.node, kind), (NODE, action::INSTANCE_TASK_EXPORT));
                let export: Export = serde_json::from_value(params.clone()).unwrap();
                if export.carrier == Carrier::Nats {
                    return ActionResult::failure(Uuid::nil(), "the bucket is gone");
                }
                store.uploaded(asked.wire, &export.object.to_string(), b"bundle");
                ActionResult::success(Uuid::nil(), Value::Null)
            });
            s.bus =
                std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
        })
    }

    /// A node that is asked for an upload and never makes it.
    fn silent_app() -> Application {
        crate::app::testing_with(|s| {
            let agent = Agent::new(|_, _| Ok(Value::Null));
            s.bus =
                std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
        })
    }

    /// A restricted task Instance on `NODE`, and the commit its peer reviewed.
    async fn task_instance(s: &TestState) -> (i64, Commit) {
        let now = Utc::now();
        db::insert_node(NODE, "10.0.0.5", &["app-dev".into()], now)
            .await
            .unwrap();
        let key = s.bus.agent().unwrap().seal_key(NODE);
        db::record_seal_key(NODE, &key).await.unwrap();
        crate::presence::test_seen(NODE, "0.1.0", now)
            .await
            .unwrap();
        let id = instance_on(NODE, "shop", "laravel-app", "active").await;
        let base = "b".repeat(40);
        instances::set_container(id, "instance-1", "10.253.0.20", "task-1", &base, now)
            .await
            .unwrap();
        db::sql("UPDATE instances SET name = 'task-1' WHERE id = ?1")
            .unwrap()
            .bind(id)
            .statement()
            .await
            .unwrap();
        instances::restrict_guest(id, instances::RestrictedGuestOwner::Task)
            .await
            .unwrap();
        (id, Commit::parse(&"c".repeat(40)).unwrap())
    }

    /// The upload's place on the Hub's disk holds no bytes any more.
    async fn left(s: &TestState, run: usize) -> bool {
        let name = s.bus.agent().unwrap().runs()[run].params["object"]
            .as_str()
            .unwrap()
            .to_owned();
        let node = orbit_hub_core::testing::wire(NODE).await;
        s.artifacts.open(objects::Place::Out(&node), &name).is_ok()
    }

    #[laravel::test(app = exporting_app)]
    async fn an_export_takes_the_way_its_node_is_ready_for(app: Application) {
        let s = state(&app).await;
        let (id, commit) = task_instance(&s).await;
        let agent = s.bus.agent().unwrap().clone();

        bulk::test_ready(&s, &[NODE]).await;
        let bundle = export(&s, id, commit.clone()).await.unwrap();
        assert_eq!(bundle, b"bundle");
        assert_eq!(agent.runs()[0].params["carrier"], "bulk");
        assert!(!left(&s, 0).await);
        assert!(agent.object_moves().is_empty());

        // Upgraded, but not converged since.
        bulk::test_report(&s, NODE, true, None);
        let error = export(&s, id, commit.clone()).await.unwrap_err();
        assert!(format!("{error:?}").contains("tasks.bundle_failed"));
        assert!(agent.runs()[1].params.get("carrier").is_none());

        // Another Hub's key: no order, and no bucket.
        let moves = agent.object_moves();
        bulk::test_report(&s, NODE, true, Some(&"A".repeat(43)));
        let error = export(&s, id, commit).await.unwrap_err();
        assert!(
            format!("{error:?}").contains(bulk::PIN_MISMATCH),
            "{error:?}"
        );
        assert_eq!(agent.runs().len(), 2);
        assert_eq!(agent.object_moves(), moves);
    }

    /// An upload that never came whole leaves its name used and nothing to read.
    #[laravel::test(app = silent_app)]
    async fn an_export_without_an_upload_fails_and_leaves_nothing(app: Application) {
        let s = state(&app).await;
        let (id, commit) = task_instance(&s).await;
        bulk::test_ready(&s, &[NODE]).await;
        let error = export(&s, id, commit).await.unwrap_err();
        assert!(format!("{error:?}").contains("tasks.bundle_failed"));
        assert!(!left(&s, 0).await);
        let run = &s.bus.agent().unwrap().runs()[0];
        let name = run.params["object"].as_str().unwrap();
        let node = orbit_hub_core::testing::wire(NODE).await;
        let again = s.artifacts.expect(&node, name, Kind::TaskBundle, 9, false);
        assert_eq!(again.unwrap_err().code(), Some("bulk.write_once"));
        assert!(s.bus.agent().unwrap().object_moves().is_empty());
        assert_eq!(run.params["carrier"], json!("bulk"));
    }

    /// A node that refuses the Hub's ticket for the Instance's bundle, on a Hub whose lane then has no address.
    fn distrusting_app() -> Application {
        crate::app::testing_with(|s| {
            let agent = Agent::new(|_, _| {
                Err(orbit_proto::ActionError::from_parts(
                    "bulk.ticket_invalid: the Hub did not sign the ticket".into(),
                    Some("bulk.ticket_invalid".into()),
                    None,
                ))
            });
            s.bus =
                std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
        })
    }

    /// A refused ticket reaches the publication's caller as that, not as a failed bundle, and leaves no upload. A Hub
    /// without an address for its lane says so before it sends an order. Neither uses NATS.
    #[laravel::test(app = distrusting_app)]
    async fn an_export_names_a_refused_ticket_and_a_missing_address(app: Application) {
        let s = state(&app).await;
        let (id, commit) = task_instance(&s).await;
        bulk::test_ready(&s, &[NODE]).await;
        let agent = s.bus.agent().unwrap().clone();
        let error = export(&s, id, commit.clone()).await.unwrap_err();
        assert_eq!(error.code, "bulk.ticket_invalid", "{error:?}");
        assert!(error.message.contains("did not sign"), "{error:?}");
        assert!(!left(&s, 0).await);

        let mut closed = (*s).clone();
        closed.bulk.endpoint = None;
        let error = export(&closed, id, commit).await.unwrap_err();
        assert_eq!(error.code, bulk::NO_ENDPOINT, "{error:?}");
        assert_eq!(agent.runs().len(), 1);
        assert!(agent.object_moves().is_empty());
    }
}
