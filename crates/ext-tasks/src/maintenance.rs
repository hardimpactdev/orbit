//! CI runners, delivery insights, dependency checks and Project maintenance.

mod advisories;
mod dependencies;
mod dependency;
mod insights;
pub(super) mod observe;
pub(super) mod routine;
mod runners;
pub(super) mod settings;
mod updates;

use std::sync::Arc;

use futures::future::BoxFuture;
use laravel::container::Registrar;
use orbit_extension::{
    Api, Host, HostResult, Refusal, ci_places::CiPlaces, task_groups::TaskGroupFinished,
    task_insights::TaskInsights, task_merge::TaskMergePolicy,
};

pub(super) fn routes(route: &mut Api<'_>) {
    route.get("ci:runners", "/ci/runners", runners::list);
    route.put(
        "ci:runners:reconcile",
        "/ci/runners/{node}",
        runners::configure,
    );
    route.get("task:insights", "/task-insights", insights::show);
    route.get(
        "project:dependencies:show",
        "/projects/{project}/dependencies",
        dependencies::project,
    );
    route.get(
        "instance:dependencies:show",
        "/instances/{instance}/dependencies",
        dependencies::instance,
    );
}

pub(super) fn configure(config: &mut laravel::config::Config, env: &laravel::config::Env) {
    config.set(advisories::AdvisoryUrl::from_env(env));
    config.set(updates::Registries::from_env(env));
}

pub(super) fn services(services: &mut Registrar) {
    services.instance_as::<dyn CiPlaces>(Arc::new(runners::Pool));
    services.instance_as::<dyn TaskInsights>(Arc::new(insights::Summarizer));
    services.instance_as::<dyn TaskMergePolicy>(Arc::new(settings::Policy));
    services.instance_as::<dyn TaskGroupFinished>(Arc::new(GroupFinished));
}

pub(super) async fn reconcile() -> HostResult<()> {
    runners::schedule_reconcile();
    routine::reconcile().await
}

pub(super) async fn ensure_no_runners(project: i64) -> HostResult<()> {
    let db = laravel::db::default_connection().map_err(crate::database_error)?;
    if runners::project_has_runners(&db, project).await? {
        return Err(Refusal::conflict(
            "ci.project_has_runners",
            "Remove the Project's CI runner assignments before destroying it.",
        ));
    }
    Ok(())
}

/// Closes the maintenance round a finished task group ends. Tasks ends the shared repairs of a red base branch itself.
struct GroupFinished;

impl TaskGroupFinished for GroupFinished {
    fn task_group_finished<'a>(
        &'a self,
        host: &'a dyn Host,
        project: i64,
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move { routine::finish(host, project).await })
    }
}
