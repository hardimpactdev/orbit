//! The Hub's resources, none of which the AI Router asks for.

use futures::future::BoxFuture;
use orbit_extension::{
    DockerProcess, GitHubContentsAccess, GitHubQueueAccess, GitHubRunner, HostResult,
    OperationFacts, ProjectFacts, RestrictedClone, RouteCreate, Secret, StartProcess,
};
use orbit_hub_core::extension_host::Resources;
use orbit_proto::{instance::AgentHomeFile, instance_check::Commit};

pub(super) struct None;

#[expect(unused_variables, reason = "no test gets here")]
impl Resources for None {
    fn github_queue_access(&self, project: i64) -> BoxFuture<'_, HostResult<GitHubQueueAccess>> {
        unreachable!()
    }

    fn refresh_github_queue_access(
        &self,
        project: i64,
    ) -> BoxFuture<'_, HostResult<GitHubQueueAccess>> {
        unreachable!()
    }

    fn github_contents_access(
        &self,
        project: i64,
    ) -> BoxFuture<'_, HostResult<GitHubContentsAccess>> {
        unreachable!()
    }

    fn github_review_evidence(
        &self,
        project: i64,
        repository_id: u64,
        head: orbit_proto::instance_check::Commit,
        checks: Vec<orbit_extension::ActionCheck>,
    ) -> BoxFuture<'_, HostResult<String>> {
        unreachable!()
    }

    fn github_failed_attempt(
        &self,
        project: i64,
        repository_id: u64,
        head: orbit_proto::instance_check::Commit,
        run: u64,
        checks: Vec<orbit_extension::ci::FailedCheckRun>,
    ) -> BoxFuture<'_, HostResult<orbit_extension::ci::FailedAttempt>> {
        unreachable!()
    }

    fn github_failure_history(
        &self,
        project: i64,
        repository_id: u64,
        query: orbit_extension::ci::FailureHistoryQuery,
    ) -> BoxFuture<'_, HostResult<orbit_extension::ci::FailureHistory>> {
        unreachable!()
    }

    fn github_rerun_failed_jobs(
        &self,
        project: i64,
        repository_id: u64,
        rerun: orbit_extension::ci::FailedJobsRerun,
    ) -> BoxFuture<'_, HostResult<orbit_extension::ci::RerunOutcome>> {
        unreachable!()
    }

    fn github_job_log_tail(
        &self,
        project: i64,
        repository_id: u64,
        job: u64,
        max_bytes: usize,
    ) -> BoxFuture<'_, HostResult<String>> {
        unreachable!()
    }

    fn commit_is_ancestor<'a>(
        &'a self,
        project: i64,
        ancestor: &'a str,
        descendant: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<bool>>> {
        unreachable!()
    }

    fn hub_release_projects(&self) -> BoxFuture<'_, HostResult<Vec<i64>>> {
        unreachable!()
    }

    fn hub_release_rolled_out<'a>(
        &'a self,
        project: i64,
        commit: &'a str,
    ) -> BoxFuture<'a, HostResult<orbit_extension::HubReleaseRollout>> {
        unreachable!()
    }

    fn github_runner_registration<'a>(
        &'a self,
        repository: &'a str,
    ) -> BoxFuture<'a, HostResult<Secret>> {
        unreachable!()
    }

    fn github_runner<'a>(
        &'a self,
        repository: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<GitHubRunner>>> {
        unreachable!()
    }

    fn github_runner_remove<'a>(
        &'a self,
        repository: &'a str,
        id: i64,
    ) -> BoxFuture<'a, HostResult<()>> {
        unreachable!()
    }

    fn refresh_routes<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        unreachable!()
    }

    fn project<'a>(&'a self, slug: &'a str) -> BoxFuture<'a, HostResult<Option<ProjectFacts>>> {
        unreachable!()
    }

    fn project_by_id(&self, id: i64) -> BoxFuture<'_, HostResult<Option<ProjectFacts>>> {
        unreachable!()
    }

    fn projects_by_id<'a>(
        &'a self,
        ids: &'a [i64],
    ) -> BoxFuture<'a, HostResult<Vec<ProjectFacts>>> {
        unreachable!()
    }

    fn sync_task_head(
        &self,
        id: i64,
        delivered: Commit,
        published: Commit,
    ) -> BoxFuture<'_, HostResult<()>> {
        unreachable!()
    }

    fn prepare_task_merge(
        &self,
        id: i64,
        round: orbit_proto::instance_check::MergeRound,
    ) -> BoxFuture<'_, HostResult<()>> {
        unreachable!()
    }

    fn export_task_branch(&self, id: i64, commit: Commit) -> BoxFuture<'_, HostResult<Vec<u8>>> {
        unreachable!()
    }

    fn preserve_task_branch(
        &self,
        id: i64,
        commit: Commit,
    ) -> BoxFuture<'_, HostResult<orbit_extension::TaskBranchBundle>> {
        unreachable!()
    }

    fn push_task_branch(
        &self,
        id: i64,
        commit: Commit,
        expected_head: Option<Commit>,
        bundle: Vec<u8>,
    ) -> BoxFuture<'_, HostResult<()>> {
        unreachable!()
    }

    fn prove_base_update(
        &self,
        project: i64,
        update: orbit_extension::task_merge::BaseUpdate,
    ) -> BoxFuture<'_, HostResult<orbit_extension::task_merge::BaseUpdateVerdict>> {
        unreachable!()
    }

    fn ready_task_pull_request(
        &self,
        id: i64,
        review: orbit_extension::ReviewedPullRequest,
    ) -> BoxFuture<'_, HostResult<orbit_extension::PublishedPullRequest>> {
        unreachable!()
    }

    fn check_linux_task_placement<'a>(
        &'a self,
        project: i64,
        name: &'a str,
        excluded: Option<&'a str>,
    ) -> BoxFuture<'a, HostResult<()>> {
        unreachable!()
    }

    fn other_linux_task_node<'a>(
        &'a self,
        project: i64,
        node: &'a str,
    ) -> BoxFuture<'a, HostResult<bool>> {
        unreachable!()
    }

    fn instance_clone(
        &self,
        clone: RestrictedClone,
    ) -> BoxFuture<'_, HostResult<(i64, OperationFacts)>> {
        unreachable!()
    }

    fn instance_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<Option<OperationFacts>>> {
        unreachable!()
    }

    fn instance_wake(&self, id: i64, files: Vec<AgentHomeFile>) -> BoxFuture<'_, HostResult<()>> {
        unreachable!()
    }

    fn instance_sleep_frozen(&self, id: i64) -> BoxFuture<'_, HostResult<Option<OperationFacts>>> {
        unreachable!()
    }

    fn process_create(&self, process: DockerProcess) -> BoxFuture<'_, HostResult<OperationFacts>> {
        unreachable!()
    }

    fn docker_process_control(
        &self,
        id: i64,
        target: StartProcess,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        unreachable!()
    }

    fn process_update_image(
        &self,
        id: i64,
        image: String,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        unreachable!()
    }

    fn process_reconcile_docker(
        &self,
        id: i64,
        process: DockerProcess,
    ) -> BoxFuture<'_, HostResult<Option<OperationFacts>>> {
        unreachable!()
    }

    fn process_reconcile_starts<'a>(
        &'a self,
        id: i64,
        process: &'a DockerProcess,
    ) -> BoxFuture<'a, HostResult<bool>> {
        unreachable!()
    }

    fn process_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<OperationFacts>> {
        unreachable!()
    }

    fn route_create(&self, route: RouteCreate) -> BoxFuture<'_, HostResult<(i64, OperationFacts)>> {
        unreachable!()
    }

    fn route_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<OperationFacts>> {
        unreachable!()
    }
}
