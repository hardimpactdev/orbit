//! Factory Project settings and repository-scoped GitHub App API calls.

mod advisories;
mod dependencies;
mod dependency;
mod feedback;
pub mod github;
mod insights;
mod merge;
mod observe;
mod repairs;
mod routine;
mod runners;
mod settings;
mod updates;

use std::{sync::Arc, time::Duration};

use futures::future::BoxFuture;
use laravel::{container::Registrar, db::Migrations};
use orbit_extension::{
    Api, Extension, Host, HostResult, Refusal, Registry, ScheduledWork, ci_places::CiPlaces,
    task_groups::TaskGroupFinished, task_insights::TaskInsights, task_merge::TaskMergeQueue,
};
use serde_json::{Map, Value};

laravel::db::migrations!(fn factory_migrations = "database/migrations");

struct Factory;
const SLUG: &str = "factory";

impl Extension for Factory {
    fn slug(&self) -> &'static str {
        SLUG
    }

    fn description(&self) -> &'static str {
        "Factory: task delivery insights, PR auto-merge, CI runners, and Project maintenance."
    }

    fn dependencies(&self) -> &'static [&'static str] {
        &["tasks"]
    }

    fn migrations(&self) -> Migrations {
        factory_migrations()
    }

    fn routes(&self, route: &mut Api<'_>) {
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

    fn configure(&self, config: &mut laravel::config::Config, env: &laravel::config::Env) {
        config.set(feedback::TrustedReviewers::from_env(env));
        config.set(advisories::AdvisoryUrl::from_env(env));
        config.set(updates::Registries::from_env(env));
    }

    fn scheduled_work(&self) -> &'static [ScheduledWork] {
        static WORK: [ScheduledWork; 3] = [
            ScheduledWork {
                period: Duration::from_hours(1),
                tick: || Box::pin(observe::tick()),
            },
            ScheduledWork {
                // Check the durable week slot on the same cadence as observation.
                period: Duration::from_hours(1),
                tick: || Box::pin(routine::tick()),
            },
            ScheduledWork {
                // Read every open task pull request, and with `auto_merge` every open pull request, again: a dropped
                // webhook or a mergeability GitHub computed later is picked up within two minutes.
                period: Duration::from_secs(120),
                tick: || Box::pin(merge::reconcile_tick()),
            },
        ];
        &WORK
    }

    fn reconcile_runtime(&self) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async {
            laravel::task::spawn(async {
                if let Err(error) = runners::reconcile().await {
                    tracing::warn!(%error, "factory runner reconciliation failed");
                }
            });
            let rounds = routine::reconcile().await;
            repairs::reconcile().await?;
            rounds
        })
    }

    fn services(&self, services: &mut Registrar) {
        services.instance_as::<dyn CiPlaces>(Arc::new(runners::Pool));
        services.instance_as::<dyn TaskInsights>(Arc::new(insights::Summarizer));
        services.instance_as::<dyn TaskMergeQueue>(Arc::new(merge::Queue));
        services.instance_as::<dyn TaskGroupFinished>(Arc::new(GroupFinished));
    }

    fn project_settings(&self) -> &'static [&'static str] {
        &[settings::AUTO_MERGE, settings::MAINTENANCE]
    }

    fn show_project_settings(&self, project: i64) -> BoxFuture<'_, HostResult<Map<String, Value>>> {
        Box::pin(async move { settings::show(project).await })
    }

    fn update_project_settings(
        &self,
        project: i64,
        changes: Map<String, Value>,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move { settings::update(project, &changes).await })
    }

    fn destroying_project(&self, project: i64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            let host = laravel::resolve::<dyn Host>().await.map_err(|_| {
                Refusal::new(500, "internal", "Could not resolve the Factory host.")
            })?;
            if runners::project_has_runners(&host.database()?, project).await? {
                return Err(Refusal::conflict(
                    "ci.project_has_runners",
                    "Remove the Project's CI runner assignments before destroying it.",
                ));
            }
            settings::remove(project).await
        })
    }
}

/// Closes what a finished task group ends: a maintenance round and the shared repairs of a red base branch.
struct GroupFinished;

impl TaskGroupFinished for GroupFinished {
    fn task_group_finished<'a>(
        &'a self,
        host: &'a dyn Host,
        project: i64,
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            let rounds = routine::finish(host, project).await;
            // Task pull requests that waited for an ended repair are read again now, not at the next tick.
            if repairs::finish(host, project).await? {
                merge::reconcile_project_soon(project);
            }
            rounds
        })
    }
}

/// Registers Factory with the Gateway.
pub fn register(registry: &mut Registry) {
    registry.register(Factory);
}

#[cfg(test)]
mod tests {
    use laravel::Application;
    use laravel::config::{Env, database::ConnectionConfig};

    use super::*;

    laravel::db::migrations!(fn test_migrations = "database/test_migrations");

    /// An in-memory database with the extension's tables and the core keys they reference.
    pub(crate) fn app() -> Application {
        let mut migrations = test_migrations();
        migrations.add(Factory.migrations());
        Application::configure()
            .replace_env(Env::from_iter([("APP_ENV", "testing".to_owned())]))
            .with_config(|config, _| {
                config
                    .database
                    .add_connection("factory", ConnectionConfig::new("sqlite::memory:"));
                config.database.default = "factory".into();
            })
            .with_migrations(migrations)
            .with_services(orbit_extension::testing::register)
            .refresh_database()
            .create()
    }
}
