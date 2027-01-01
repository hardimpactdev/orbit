//! Connects the extension host to Hub resource crates.

#[cfg(test)]
use crate::db;
use crate::{AppState, api, db::projects};
use futures::future::BoxFuture;
#[cfg(test)]
use orbit_extension::Host;
#[cfg(test)]
use orbit_extension::OperationStatus;
use orbit_extension::{
    DockerProcess, GitHubContentsAccess, GitHubQueueAccess, GitHubRunner, HostResult,
    OperationFacts, ProjectFacts, Refusal, RestrictedClone, RouteCreate, Secret, StartProcess,
};
use orbit_hub_core::extension_host::{
    HubHost, Resources, db_error, operation_facts, outside_transaction,
};
use orbit_proto::instance::AgentHomeFile;
use orbit_proto::instance_check::Commit;
use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;

/// How often an extension asked core for a restricted clone under each name, for a test that proves a start clones
/// no copy twice. Keyed by the clone's unique reserved name, so tests running at once never share a count.
#[cfg(test)]
pub(crate) mod clone_calls {
    use std::{
        collections::HashMap,
        sync::{LazyLock, Mutex},
    };

    static CALLS: LazyLock<Mutex<HashMap<String, usize>>> = LazyLock::new(Mutex::default);

    pub(super) fn count(name: &str) {
        *CALLS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(name.to_owned())
            .or_default() += 1;
    }

    /// The restricted clones asked for under `name` so far.
    pub(crate) fn of(name: &str) -> usize {
        CALLS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .copied()
            .unwrap_or_default()
    }
}

pub struct HubResources {
    state: Arc<AppState>,
    github_api: orbit_github_api::GitHubApi,
}

pub fn host(
    state: Arc<AppState>,
    github_api: orbit_github_api::GitHubApi,
) -> HubHost<HubResources> {
    HubHost::new(Arc::clone(&state), HubResources { state, github_api })
}

fn github_runner_error(error: crate::github::GitHubError) -> Refusal {
    use crate::github::GitHubError;
    match error {
        GitHubError::Invalid("runner repository visibility") => Refusal::conflict(
            "github.private_repository_required",
            "Use a private GitHub repository for a managed runner.",
        ),
        GitHubError::Missing | GitHubError::NotInstalled => Refusal::conflict(
            "github.runner_access_required",
            "Install the Hub's GitHub App on the repository with Administration write access.",
        ),
        _ => Refusal::new(
            502,
            "github.unavailable",
            "GitHub runner administration is unavailable.",
        ),
    }
}

/// The Project's GitHub App repository and GitHub's ID of it, for an Actions read or a rerun.
async fn actions_repository(
    project: i64,
    repository_id: u64,
) -> HostResult<(crate::github::Repository, i64)> {
    outside_transaction()?;
    let repository = projects::get_project_by_id(project)
        .await
        .map_err(db_error)?
        .as_ref()
        .and_then(crate::github::token::project_repository)
        .ok_or_else(|| {
            Refusal::conflict(
                "source.github_app_required",
                "The Project has no GitHub App repository.",
            )
        })?;
    let id = i64::try_from(repository_id).map_err(|_| actions_unavailable(&"invalid ID"))?;
    Ok((repository, id))
}

fn actions_unavailable(error: &dyn std::fmt::Display) -> Refusal {
    Refusal::new(
        502,
        "github.unavailable",
        format!("Could not use GitHub Actions: {error}."),
    )
}

fn project_facts(project: projects::Project) -> ProjectFacts {
    let github_repository = crate::github::token::project_repository(&project)
        .map(|repository| format!("{}/{}", repository.owner, repository.name));
    ProjectFacts {
        // A task copy inherits the Project's root: at the checkout root `.` it runs no FrankenPHP and has no preview.
        serves_web: orbit_hub_core::validation::instance::serves_web_at(
            &project.kind,
            project.root.as_deref(),
        ),
        github_repository,
        id: project.id,
        slug: project.slug,
        name: project.name,
        repository_url: project.repository_url,
        default_branch: project.default_branch,
    }
}

impl Resources for HubResources {
    fn github_api(&self) -> Option<orbit_github_api::GitHubApi> {
        Some(self.github_api.clone())
    }

    fn github_queue_access(&self, project: i64) -> BoxFuture<'_, HostResult<GitHubQueueAccess>> {
        Box::pin(async move {
            outside_transaction()?;
            let repository = projects::get_project_by_id(project)
                .await
                .map_err(db_error)?
                .as_ref()
                .and_then(crate::github::token::project_repository)
                .ok_or_else(|| {
                    Refusal::conflict(
                        "source.github_app_required",
                        "The Project has no GitHub App repository.",
                    )
                })?;
            let api = self.state.github_api.as_ref();
            let unavailable = |error: crate::github::GitHubError| {
                Refusal::new(
                    502,
                    "github.unavailable",
                    format!("Could not get merge-queue access: {error}."),
                )
            };
            // Every pull request of a reconciliation pass asks again: the cached token spares the App's rate limit.
            let (token, app_slug) = crate::github::read_cache::resolve()
                .await
                .map_err(unavailable)?
                .merge_queue_token(api, &repository)
                .await
                .map_err(unavailable)?;
            Ok(GitHubQueueAccess {
                api: api.to_owned(),
                repository: format!("{}/{}", repository.owner, repository.name),
                app_slug,
                token: Secret::new(token),
            })
        })
    }

    fn refresh_github_queue_access(
        &self,
        project: i64,
    ) -> BoxFuture<'_, HostResult<GitHubQueueAccess>> {
        Box::pin(async move {
            outside_transaction()?;
            let repository = projects::get_project_by_id(project)
                .await
                .map_err(db_error)?;
            // A refused token must not be reused: the next access resolves the installation and mints again.
            if let Some(repository) = repository
                .as_ref()
                .and_then(crate::github::token::project_repository)
                && let Ok(cache) = crate::github::read_cache::resolve().await
            {
                cache.forget(&repository);
            }
            Resources::github_queue_access(self, project).await
        })
    }

    fn github_contents_access(
        &self,
        project: i64,
    ) -> BoxFuture<'_, HostResult<GitHubContentsAccess>> {
        Box::pin(async move {
            use crate::github::{read_cache, token};
            outside_transaction()?;
            let repository = projects::get_project_by_id(project)
                .await
                .map_err(db_error)?
                .as_ref()
                .and_then(token::project_repository)
                .ok_or_else(|| {
                    Refusal::conflict(
                        "source.github_app_required",
                        "The Project has no GitHub App repository.",
                    )
                })?;
            let name = format!("{}/{}", repository.owner, repository.name);
            let api = self.state.github_api.as_ref();
            let unavailable = |error: crate::github::GitHubError| {
                Refusal::new(
                    502,
                    "github.unavailable",
                    format!("Could not get repository read access: {error}."),
                )
            };
            let public = !crate::db::source_visibility::is_private(&name)
                .await
                .map_err(db_error)?
                && async {
                    let credentials = crate::github::Credentials::stored().await?;
                    crate::github::is_public(api, &credentials, &repository).await
                }
                .await
                .map_err(unavailable)?;
            if !public {
                return Err(Refusal::conflict(
                    "source.protected",
                    "The Project's repository is not public, so Orbit does not read it at GitHub.",
                ));
            }
            // Every request from here on names the repository.
            let token = read_cache::resolve()
                .await
                .map_err(unavailable)?
                .token(api, &repository, read_cache::Permission::Contents)
                .await
                .map_err(unavailable)?;
            Ok(GitHubContentsAccess {
                api: api.to_owned(),
                repository: name,
                token: Secret::new(token),
            })
        })
    }

    fn github_review_evidence(
        &self,
        project: i64,
        repository_id: u64,
        head: orbit_proto::instance_check::Commit,
        checks: Vec<orbit_extension::ActionCheck>,
    ) -> BoxFuture<'_, HostResult<String>> {
        Box::pin(async move {
            outside_transaction()?;
            let unavailable = || {
                Refusal::conflict(
                    "github.unavailable",
                    "The current Actions attempt is incomplete or unavailable.",
                )
            };
            let repository = projects::get_project_by_id(project)
                .await
                .map_err(db_error)?
                .as_ref()
                .and_then(crate::github::token::project_repository)
                .ok_or_else(unavailable)?;
            crate::github::actions::review_evidence(
                &self.state.github_api,
                &repository,
                i64::try_from(repository_id).map_err(|_| unavailable())?,
                head.as_str(),
                checks,
            )
            .await
            .map_err(|_| unavailable())
        })
    }

    fn github_failed_attempt(
        &self,
        project: i64,
        repository_id: u64,
        head: Commit,
        run: u64,
        checks: Vec<orbit_extension::ci::FailedCheckRun>,
    ) -> BoxFuture<'_, HostResult<orbit_extension::ci::FailedAttempt>> {
        Box::pin(async move {
            let (repository, id) = actions_repository(project, repository_id).await?;
            crate::github::actions::failures::attempt(
                &self.state.github_api,
                &repository,
                id,
                head.as_str(),
                run,
                &checks,
            )
            .await
            .map_err(|error| actions_unavailable(&error))
        })
    }

    fn github_failure_history(
        &self,
        project: i64,
        repository_id: u64,
        query: orbit_extension::ci::FailureHistoryQuery,
    ) -> BoxFuture<'_, HostResult<orbit_extension::ci::FailureHistory>> {
        Box::pin(async move {
            let (repository, id) = actions_repository(project, repository_id).await?;
            crate::github::actions::failures::history(
                &self.state.github_api,
                &repository,
                id,
                &query,
            )
            .await
            .map_err(|error| actions_unavailable(&error))
        })
    }

    fn github_rerun_failed_jobs(
        &self,
        project: i64,
        repository_id: u64,
        rerun: orbit_extension::ci::FailedJobsRerun,
    ) -> BoxFuture<'_, HostResult<orbit_extension::ci::RerunOutcome>> {
        Box::pin(async move {
            let (repository, id) = actions_repository(project, repository_id).await?;
            crate::github::actions::failures::rerun(&self.state.github_api, &repository, id, &rerun)
                .await
                .map_err(|error| actions_unavailable(&error))
        })
    }

    fn github_job_log_tail(
        &self,
        project: i64,
        repository_id: u64,
        job: u64,
        max_bytes: usize,
    ) -> BoxFuture<'_, HostResult<String>> {
        Box::pin(async move {
            outside_transaction()?;
            let repository = projects::get_project_by_id(project)
                .await
                .map_err(db_error)?
                .as_ref()
                .and_then(crate::github::token::project_repository)
                .ok_or_else(|| {
                    Refusal::conflict(
                        "source.github_app_required",
                        "The Project has no GitHub App repository.",
                    )
                })?;
            let unavailable = |error: &dyn std::fmt::Display| {
                Refusal::new(
                    502,
                    "github.unavailable",
                    format!("Could not read the job log: {error}."),
                )
            };
            let id = |value: u64| i64::try_from(value).map_err(|_| unavailable(&"invalid ID"));
            crate::github::actions::repository_job_log_tail(
                &self.state.github_api,
                &repository,
                id(repository_id)?,
                id(job)?,
                max_bytes,
            )
            .await
            .map_err(|error| unavailable(&error))
        })
    }

    fn commit_is_ancestor<'a>(
        &'a self,
        project: i64,
        ancestor: &'a str,
        descendant: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<bool>>> {
        Box::pin(async move {
            outside_transaction()?;
            let Some(project) = projects::get_project_by_id(project)
                .await
                .map_err(db_error)?
            else {
                return Ok(None);
            };
            // A lookup that hangs answers "cannot tell", as one GitHub refused.
            Ok(tokio::time::timeout(
                crate::github::release::CHECK_TIMEOUT,
                orbit_hub_projects::source::is_ancestor(
                    &self.state,
                    &project,
                    ancestor,
                    descendant,
                ),
            )
            .await
            .ok()
            .flatten())
        })
    }

    fn hub_release_projects(&self) -> BoxFuture<'_, HostResult<Vec<i64>>> {
        Box::pin(async move {
            let release = crate::hub_release::service().await.map_err(db_error)?;
            let rows = orbit_hub_core::db::sql(
                "SELECT id, repository_identity FROM projects
                 WHERE source_access = 'github_app' AND repository_identity LIKE 'github.com/%'
                 ORDER BY id",
            )
            .map_err(db_error)?
            .select()
            .await
            .map_err(db_error)?;
            let mut matching = Vec::new();
            for row in rows {
                let identity: String = row.try_get(1).map_err(db_error)?;
                if identity
                    .strip_prefix("github.com/")
                    .is_some_and(|repository| release.source.matches_repository(repository))
                {
                    matching.push(row.try_get(0).map_err(db_error)?);
                }
            }
            Ok(matching)
        })
    }

    fn hub_release_rolled_out<'a>(
        &'a self,
        project: i64,
        commit: &'a str,
    ) -> BoxFuture<'a, HostResult<orbit_extension::HubReleaseRollout>> {
        Box::pin(async move {
            outside_transaction()?;
            let release = crate::hub_release::service().await.map_err(db_error)?;
            let needs = tokio::time::timeout(
                crate::github::release::CHECK_TIMEOUT,
                release.source.needs(&self.state.github_api, commit),
            )
            .await
            .unwrap_or(Err(crate::github::GitHubError::Unavailable))
            .unwrap_or_else(|error| {
                tracing::debug!(%error, commit, "could not read what a merge needs deployed");
                None
            });
            let awaited = match crate::hub_release::automation::awaited_rollouts(needs)
                .await
                .map_err(db_error)?
            {
                crate::hub_release::automation::AwaitedRollouts::Commits(awaited) => awaited,
                crate::hub_release::automation::AwaitedRollouts::Waiting => {
                    return Ok(orbit_extension::HubReleaseRollout::Waiting);
                }
                crate::hub_release::automation::AwaitedRollouts::Untracked => {
                    return Ok(orbit_extension::HubReleaseRollout::Untracked);
                }
            };
            for rollout in &awaited {
                if self.commit_is_ancestor(project, commit, rollout).await? != Some(true) {
                    return Ok(orbit_extension::HubReleaseRollout::Waiting);
                }
            }
            Ok(orbit_extension::HubReleaseRollout::RolledOut)
        })
    }

    fn github_runner_registration<'a>(
        &'a self,
        repository: &'a str,
    ) -> BoxFuture<'a, HostResult<Secret>> {
        Box::pin(async move {
            outside_transaction()?;
            let repository =
                crate::github::Repository::parse(repository).map_err(github_runner_error)?;
            crate::github::runners::registration(&self.state.github_api, &repository)
                .await
                .map_err(github_runner_error)
        })
    }

    fn github_runner<'a>(
        &'a self,
        repository: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<GitHubRunner>>> {
        Box::pin(async move {
            outside_transaction()?;
            let repository =
                crate::github::Repository::parse(repository).map_err(github_runner_error)?;
            crate::github::runners::find(&self.state.github_api, &repository, name)
                .await
                .map_err(github_runner_error)
        })
    }

    fn github_runner_remove<'a>(
        &'a self,
        repository: &'a str,
        id: i64,
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            outside_transaction()?;
            let repository =
                crate::github::Repository::parse(repository).map_err(github_runner_error)?;
            crate::github::runners::remove(&self.state.github_api, &repository, id)
                .await
                .map_err(github_runner_error)
        })
    }

    fn refresh_routes<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            outside_transaction()?;
            api::routes::converge(&self.state, node)
                .await
                .map(|_| ())
                .map_err(|_| {
                    Refusal::conflict(
                        "route.converge_failed",
                        "The node could not refresh its Routes.",
                    )
                })
        })
    }

    fn project<'a>(&'a self, slug: &'a str) -> BoxFuture<'a, HostResult<Option<ProjectFacts>>> {
        Box::pin(async move {
            Ok(projects::get_project(slug)
                .await
                .map_err(db_error)?
                .map(project_facts))
        })
    }

    fn projects_by_id<'a>(
        &'a self,
        ids: &'a [i64],
    ) -> BoxFuture<'a, HostResult<Vec<ProjectFacts>>> {
        Box::pin(async move {
            Ok(projects::get_projects_by_id(ids)
                .await
                .map_err(db_error)?
                .into_iter()
                .map(project_facts)
                .collect())
        })
    }

    fn projects(&self) -> BoxFuture<'_, HostResult<Vec<ProjectFacts>>> {
        Box::pin(async move {
            Ok(projects::get_projects()
                .await
                .map_err(db_error)?
                .into_iter()
                .map(project_facts)
                .collect())
        })
    }

    fn project_by_id(&self, id: i64) -> BoxFuture<'_, HostResult<Option<ProjectFacts>>> {
        Box::pin(async move {
            Ok(projects::get_project_by_id(id)
                .await
                .map_err(db_error)?
                .map(project_facts))
        })
    }

    fn sync_task_head(
        &self,
        id: i64,
        delivered: Commit,
        published: Commit,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::task_publish::sync_head(&self.state, id, delivered, published).await
        })
    }

    fn prepare_task_merge(
        &self,
        id: i64,
        round: orbit_proto::instance_check::MergeRound,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::task_publish::prepare_merge(&self.state, id, round).await
        })
    }

    fn export_task_branch(&self, id: i64, commit: Commit) -> BoxFuture<'_, HostResult<Vec<u8>>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::task_publish::export(&self.state, id, commit).await
        })
    }

    fn preserve_task_branch(
        &self,
        id: i64,
        commit: Commit,
    ) -> BoxFuture<'_, HostResult<orbit_extension::TaskBranchBundle>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::task_publish::preserve(&self.state, id, commit).await
        })
    }

    fn push_task_branch(
        &self,
        id: i64,
        commit: Commit,
        expected_head: Option<Commit>,
        bundle: Vec<u8>,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::task_publish::push(&self.state, id, commit, expected_head, bundle).await
        })
    }

    fn prove_base_update(
        &self,
        project: i64,
        update: orbit_extension::task_merge::BaseUpdate,
    ) -> BoxFuture<'_, HostResult<orbit_extension::task_merge::BaseUpdateVerdict>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::task_publish::prove_base_update(&self.state, project, update).await
        })
    }

    fn ready_task_pull_request(
        &self,
        id: i64,
        review: orbit_extension::ReviewedPullRequest,
    ) -> BoxFuture<'_, HostResult<orbit_extension::PublishedPullRequest>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::task_publish::ready(&self.state, id, review).await
        })
    }

    fn check_linux_task_placement<'a>(
        &'a self,
        project: i64,
        name: &'a str,
        excluded: Option<&'a str>,
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            Ok(
                api::instances::check_linux_task_placement(&self.state, project, name, excluded)
                    .await?,
            )
        })
    }

    fn other_linux_task_node<'a>(
        &'a self,
        project: i64,
        node: &'a str,
    ) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(async move {
            Ok(api::instances::other_linux_task_node(&self.state, project, node).await?)
        })
    }

    fn instance_clone(
        &self,
        clone: RestrictedClone,
    ) -> BoxFuture<'_, HostResult<(i64, OperationFacts)>> {
        Box::pin(async move {
            outside_transaction()?;
            #[cfg(test)]
            clone_calls::count(&clone.name);
            let owner = crate::db::instances::RestrictedGuestOwner::Task;
            let (id, operation) =
                api::instances::clone_restricted(&self.state, owner, clone).await?;
            Ok((id, operation_facts(operation)))
        })
    }

    fn instance_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<Option<OperationFacts>>> {
        Box::pin(async move {
            outside_transaction()?;
            Ok(api::instances::destroy_instance(&self.state, id)
                .await?
                .map(operation_facts))
        })
    }

    fn instance_wake(&self, id: i64, files: Vec<AgentHomeFile>) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            outside_transaction()?;
            Ok(api::instances::wake_for_task(&self.state, id, files).await?)
        })
    }

    fn instance_sleep_frozen(&self, id: i64) -> BoxFuture<'_, HostResult<Option<OperationFacts>>> {
        Box::pin(async move {
            outside_transaction()?;
            Ok(api::instances::sleep_for_task(&self.state, id)
                .await?
                .map(operation_facts))
        })
    }

    fn process_create(&self, process: DockerProcess) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            outside_transaction()?;
            Ok(operation_facts(
                api::processes::create_docker(&self.state, process).await?,
            ))
        })
    }

    fn docker_process_control(
        &self,
        id: i64,
        target: StartProcess,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            outside_transaction()?;
            Ok(operation_facts(
                api::processes::control_docker(&self.state, id, target).await?,
            ))
        })
    }

    fn process_update_image(
        &self,
        id: i64,
        image: String,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            outside_transaction()?;
            Ok(operation_facts(
                api::processes::update_docker_image(&self.state, id, image).await?,
            ))
        })
    }

    fn process_reconcile_docker(
        &self,
        id: i64,
        process: DockerProcess,
    ) -> BoxFuture<'_, HostResult<Option<OperationFacts>>> {
        Box::pin(async move {
            outside_transaction()?;
            Ok(api::processes::reconcile_docker(&self.state, id, process)
                .await?
                .map(operation_facts))
        })
    }

    fn process_reconcile_starts<'a>(
        &'a self,
        id: i64,
        process: &'a DockerProcess,
    ) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(async move {
            outside_transaction()?;
            Ok(api::processes::reconcile_starts(id, process).await?)
        })
    }

    fn process_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            outside_transaction()?;
            Ok(operation_facts(
                api::processes::destroy_operation(&self.state, &id.to_string(), None).await?,
            ))
        })
    }

    fn route_create(&self, route: RouteCreate) -> BoxFuture<'_, HostResult<(i64, OperationFacts)>> {
        Box::pin(async move {
            outside_transaction()?;
            let (id, operation) = api::routes::create_for_extension(&self.state, route).await?;
            Ok((id, operation_facts(operation)))
        })
    }

    fn route_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            outside_transaction()?;
            Ok(operation_facts(
                api::routes::destroy_for_extension(&self.state, id).await?,
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use axum::http::{Method, StatusCode};
    use chrono::Utc;
    use laravel::Application;
    use orbit_extension::{RoutePublication, RouteTarget, StartProcess};
    use serde_json::json;

    use super::*;
    use crate::api::tests::{call, state};

    #[laravel::test(app = crate::app::testing)]
    async fn github_contents_access_reuses_the_internal_read_grant(app: Application) {
        use orbit_hub_test_support::github::{TEST_KEY, project, store_app};

        store_app(TEST_KEY).await;
        let shop = project("shop", "SHO", "a/shop", "github_app").await;
        let host = app.resolve::<dyn Host>().await;
        let learn = async |private: bool, updated_at: &str| {
            let body = json!({"repository": {
                "full_name": "A/Shop", "private": private, "updated_at": updated_at,
            }});
            crate::db::source_visibility::learn(body.to_string().as_bytes())
                .await
                .unwrap();
        };
        let expires_at = (Utc::now() + chrono::TimeDelta::minutes(55)).to_rfc3339();
        // GitHub as it lists the repositories of the App. Any request that names one is stray.
        let granted = |token: &str, permission: &str| json!({"token": token, "permissions": {permission: "read"}, "expires_at": expires_at});
        let listing =
            |rows: serde_json::Value| {
                laravel::http::client::fake()
                .with(
                    "*/app/installations?*",
                    json!([{
                        "id": 5, "app_id": 77, "account": {"login": "A", "type": "Organization"},
                        "repository_selection": "all", "suspended_at": null,
                    }]),
                )
                .with(
                    "*/app/installations/5/access_tokens",
                    laravel::http::client::sequence()
                        .push(granted("ghs_listing", "metadata"))
                        .push(granted("ghs_contents", "contents"))
                        .push(granted("ghs_listing", "metadata")),
                )
                .with("*/installation/repositories?*", json!({"repositories": rows}))
                .prevent_stray_requests()
            };
        let protected = async |rows: serde_json::Value, sent: usize| {
            let http = listing(rows);
            let refused = host.github_contents_access(shop.id).await.err().unwrap();
            assert_eq!((refused.status, refused.code), (409, "source.protected"));
            http.assert_sent_count(sent);
        };
        // What a webhook said of a public repository is no proof: it can be private since, or gone from the App.
        learn(false, "2027-01-01T10:00:00Z").await;
        for rows in [
            json!([{"full_name": "a/shop", "private": true}]),
            json!([{"full_name": "a/shop", "private": false, "visibility": "internal"}]),
            json!([{"full_name": "a/shop-2", "private": false}]),
            json!([]),
        ] {
            protected(rows, 3).await;
        }
        // Of a private one nobody has to ask, and a late delivery of the time before changes nothing.
        let public = json!([{"full_name": "a/shop", "private": false, "visibility": "public"}]);
        learn(true, "2027-01-01T11:00:00Z").await;
        learn(false, "2027-01-01T10:30:00Z").await;
        protected(public.clone(), 0).await;
        learn(false, "2027-01-01T12:00:00Z").await;
        let http = listing(public).with(
            "*/repos/a/shop/installation",
            json!({"id": 5, "permissions": {"contents": "read"}}),
        );
        for _ in 0..2 {
            let access = host.github_contents_access(shop.id).await.unwrap();
            assert_eq!(access.repository, "a/shop");
        }
        // Each asks anew whether it is public, which takes three requests. The grant is asked for once.
        http.assert_sent_count(2 * 3 + 2);
        let named = http.sent().into_iter().take(3);
        assert!(
            named
                .into_iter()
                .all(|request| !request.url().to_string().contains("shop"))
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn typed_mutations_share_http_admission_and_refusal_details(app: Application) {
        let s = state(&app).await;
        let host = app.resolve::<dyn Host>().await;
        let docker = host
            .process_create(DockerProcess {
                node: "edge".into(),
                name: "workload".into(),
                image: "redis:latest".into(),
                environment: BTreeMap::new(),
                ports: Vec::new(),
                volumes: Vec::new(),
                restart_policy: None,
                health_check: None,
                startup: None,
                start: StartProcess::Running,
            })
            .await
            .unwrap_err();
        let http = call(
            &s,
            Method::POST,
            "/api/v1/processes",
            Some(json!({
                "target_type": "node", "target_id": "edge", "name": "workload",
                "runtime": "docker", "image": "redis:latest"
            })),
        )
        .await;
        assert_eq!(http, (StatusCode::UNPROCESSABLE_ENTITY, docker.body()));

        let route = host
            .route_create(RouteCreate {
                domain: "workload.orbit".into(),
                publication: RoutePublication::Private,
                target: RouteTarget::Proxy {
                    node: "edge".into(),
                    upstream: "file:///tmp".into(),
                },
            })
            .await
            .unwrap_err();
        let http = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({
                "domain": "workload.orbit", "publication": "private",
                "node": "edge", "upstream": "file:///tmp"
            })),
        )
        .await;
        assert_eq!(http, (StatusCode::UNPROCESSABLE_ENTITY, route.body()));
        assert_eq!(crate::api::tests::operation_count().await, 0);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn extension_claims_share_the_hub_lock_map_and_settled_operations_wake_waiters(
        app: Application,
    ) {
        let host = app.resolve::<dyn Host>().await;
        let claim = host.try_lock("probe", "resource").unwrap();
        assert_eq!(
            host.try_lock("probe", "resource").unwrap_err().code,
            "extension.busy"
        );
        assert!(host.try_lock("another", "resource").is_ok());
        drop(claim);
        assert!(host.try_lock("probe", "resource").is_ok());

        db::insert_node("edge", "10.1.2.3", &[], Utc::now())
            .await
            .unwrap();
        let mut op = crate::operations::record("edge", "probe.test", json!({}))
            .await
            .unwrap();
        let timeout = host
            .wait_operation(op.id, Duration::ZERO)
            .await
            .unwrap_err();
        assert_eq!(timeout.code, "operation.running");

        let wait = host.wait_operation(op.id, Duration::from_secs(2));
        let finish = async {
            op.status = db::Status::Succeeded;
            op.finished_at = Some(Utc::now());
            db::finish_operation(&op).await.unwrap();
        };
        let (settled, ()) = tokio::join!(wait, finish);
        assert_eq!(settled.unwrap().status, OperationStatus::Succeeded);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn extension_transactions_trip_the_host_outside_transaction_guards(app: Application) {
        let host = app.resolve::<dyn Host>().await;
        assert!(host.nats().is_ok());

        let refusal = orbit_extension::transaction(db_error, async {
            assert!(crate::locks::in_transaction());
            host.nats().map(drop)
        })
        .await
        .unwrap_err();
        assert_eq!(refusal.code, "extension.transaction_open");

        // A plain `Connection::transaction` is invisible to the guard, so clippy refuses it outside tests.
        #[expect(
            clippy::disallowed_methods,
            reason = "shows the untracked transaction that clippy.toml refuses"
        )]
        let untracked = laravel::db::default_connection()
            .unwrap()
            .transaction(async |_| Ok(host.nats().is_ok()))
            .await
            .unwrap();
        assert!(untracked);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn extension_transactions_return_refusals_unchanged_and_roll_back(app: Application) {
        app.resolve::<dyn Host>().await;
        let db = laravel::db::default_connection().unwrap();
        db.query("CREATE TABLE extension_transaction_rows (id INTEGER PRIMARY KEY)")
            .statement()
            .await
            .unwrap();
        let rows = async || {
            db.query("SELECT count(*) FROM extension_transaction_rows")
                .scalar::<i64>()
                .await
                .unwrap()
        };

        let refused = Refusal::conflict("test.refused", "Roll back.").with_details(json!({"n": 1}));
        let result: HostResult<()> = orbit_extension::transaction(db_error, async {
            db.query("INSERT INTO extension_transaction_rows (id) VALUES (1)")
                .statement()
                .await
                .map_err(db_error)?;
            Err(refused.clone())
        })
        .await;
        assert_eq!(result.unwrap_err(), refused);
        assert_eq!(rows().await, Some(0));

        let id = orbit_extension::transaction(db_error, async {
            db.query("INSERT INTO extension_transaction_rows (id) VALUES (2)")
                .statement()
                .await
                .map_err(db_error)?;
            Ok(2)
        })
        .await
        .unwrap();
        assert_eq!(id, 2);
        assert_eq!(rows().await, Some(1));
    }
}
