//! Tasks' upkeep of its Projects and their CI capacity:
//!
//! - CI runners: `GET /ci/runners` (`ci:runners`) and `PUT /ci/runners/{node}` (`ci:runners:reconcile`); see [`runners`].
//! - Delivery insights: `GET /task-insights` (`task:insights`), whose summary Metrics also scrapes; see [`insights`]. The
//!   Metrics node computes the report from the facts that [`facts`] keeps it on.
//! - Dependencies: `GET /projects/{project}/dependencies` (`project:dependencies:show`) and
//!   `GET /instances/{instance}/dependencies` (`instance:dependencies:show`); see [`dependencies`].
//! - Public advisories: the Metrics node downloads them whole and matches locked packages in its copy; see [`advisories`].
//! - The advisory findings of every Project, deployed Instance and node, with who can reach them; see [`findings`].
//! - The inventory of every Project and what the feeds say about it ([`observe`]), that of every deployed production or default Instance
//!   ([`observe::deployed`]), and the weekly maintenance round of each one with
//!   `maintenance` on ([`routine`]).
//! - Project settings: `auto_merge` and `maintenance`; see [`settings`].

pub(crate) mod advisories;
mod dependencies;
mod dependency;
pub(crate) mod facts;
pub(crate) mod findings;
pub(crate) mod insights;
pub(super) mod observe;
pub(super) mod routine;
mod runners;
pub(super) mod settings;
mod updates;

use std::sync::Arc;

use futures::future::BoxFuture;
use laravel::container::Registrar;
use orbit_extension::{
    Api, Host, HostResult, Refusal, advisory_findings::AdvisoryFindings, ci_places::CiPlaces,
    task_groups::TaskGroupFinished, task_insights::TaskInsights, task_merge::TaskMergePolicy,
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

pub(super) fn services(services: &mut Registrar) {
    services.instance(facts::Follower::default());
    services.instance(observe::Refreshes::default());
    services.instance_as::<dyn AdvisoryFindings>(Arc::new(findings::OfTools));
    services.instance_as::<dyn CiPlaces>(Arc::new(runners::Pool));
    services.instance_as::<dyn TaskInsights>(Arc::new(insights::Rolling));
    services.instance_as::<dyn TaskMergePolicy>(Arc::new(settings::Policy));
    services.instance_as::<dyn TaskGroupFinished>(Arc::new(GroupFinished));
}

/// Restarts the CI runners in the background, closes the maintenance rounds whose tasks ended while no Hub
/// listened, and takes in the deployments from then. Does nothing while Tasks is disabled.
pub(super) async fn reconcile() -> HostResult<()> {
    runners::schedule_reconcile();
    let rounds = routine::reconcile().await;
    rounds.and(observe::deployed::reconcile().await)
}

/// Refuses while Project `project` still has CI runners assigned.
pub(super) async fn refuse_with_runners(project: i64) -> HostResult<()> {
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(crate::database_error)?;
    if runners::project_has_runners(&host.database()?, project).await? {
        return Err(Refusal::conflict(
            "ci.project_has_runners",
            "Remove the Project's CI runner assignments before destroying it.",
        ));
    }
    Ok(())
}

/// Closes the maintenance round a finished task group ends. The shared repairs of a red base branch end with
/// [`crate::PullRequestReactions::finish_repairs`].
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
