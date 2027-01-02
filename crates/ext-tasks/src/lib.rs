//! Task records, ordered objectives and the todo brief contract.
//!
//! - Routes, relative to `/api/v1`: `GET /tasks` (`task:list`), `POST /tasks` (`task:create`), `GET /tasks/{task}`
//!   (`task:show`), `PATCH /tasks/{task}` (`task:update`) and `DELETE /tasks/{task}` (`task:destroy`).
//! - Annotation batches: `POST /tasks/annotator-batches` (`task:annotator-batch:create`, HTTP only); see
//!   [`annotator_batch`].
//! - Archive: `POST /tasks/{task}/archive` (`task:archive`) deletes an ended task's temporary conversation history and
//!   keeps its results; see [`archive`].
//! - Agents: `GET /tasks/{task}/agents` (`task:agent:list`).
//! - History: `GET /tasks/{task}/history` (`task:history`) pages a task's attempts with their temporary conversation
//!   history and its availability; see [`evidence::history`].
//! - Role models: `PUT /tasks/{task}/models/{role}` (`task:model-set`); see [`roles`].
//! - Lifecycle: `POST /tasks/{task}/start`, `/cancel`, `/complete`, `/request-changes` (`task:request-changes`),
//!   `/resolve-conflicts` (`task:resolve-conflicts`) and `/wake` (`task:wake`).
//! - CI runners, delivery insights, dependencies and Project maintenance; see [`maintenance`].
//! - MCP exposes the same routes and JSON.
//! - Project settings: `task_models`, `task_check`, `task_execution`, `task_runner`, `auto_merge` and `maintenance`, shown by
//!   `project:show` and set with `project:update`.
//! - A Project with tasks that have not ended cannot be destroyed (`project.has_task_groups`), nor one with CI
//!   runners (`ci.project_has_runners`); otherwise its task history goes with it.

mod annotation;
mod annotator_batch;
mod archive;
/// The migration that creates `task_attention_events`, for the tests of its backfill.
#[cfg(test)]
#[expect(dead_code, reason = "the tests run only its backfill again")]
#[expect(
    clippy::duplicate_mod,
    reason = "the tests read the backfill from the migration itself, which `tasks_migrations` also loads"
)]
#[path = "../database/migrations/2026_12_18_950700_create_task_attention_events_and_touchless.rs"]
mod attention_migration;
mod brief;
mod brief_review;
/// The migration that creates the brief version tables, for the tests of its backfill.
#[cfg(test)]
#[expect(dead_code, reason = "the tests run only its backfill again")]
#[expect(
    clippy::duplicate_mod,
    reason = "the tests read the backfill from the migration itself, which `tasks_migrations` also loads"
)]
#[path = "../database/migrations/2026_12_19_960000_create_task_brief_reviews.rs"]
mod brief_review_migration;
mod capture;
mod check;
mod conflict;
mod conversations;
mod correction;
/// The migration that makes a correction's approval nullable, for the test that it keeps every round.
#[cfg(test)]
#[expect(dead_code, reason = "the test runs only its statements again")]
#[expect(
    clippy::duplicate_mod,
    reason = "the test reads the statements from the migration itself, which `tasks_migrations` also loads"
)]
#[path = "../database/migrations/2026_12_20_990000_nullable_task_correction_approval.rs"]
mod correction_approval_migration;
mod counts;
mod dashboard;
mod defects;
mod deliveries;
/// The migration that creates the outbox, for the test of its backfill.
#[cfg(test)]
#[expect(dead_code, reason = "the test runs only its backfill again")]
#[expect(
    clippy::duplicate_mod,
    reason = "the test reads the backfill from the migration itself, which `tasks_migrations` also loads"
)]
#[path = "../database/migrations/2026_12_31_950000_create_task_deliveries.rs"]
mod deliveries_migration;
mod dependencies;
mod evidence;
mod failover;
mod feedback;
/// The migration that separates a recorded CI repair from a counted one, for the test that rebuilds the table.
#[cfg(test)]
#[expect(dead_code, reason = "the test runs only its statements again")]
#[expect(
    clippy::duplicate_mod,
    reason = "the test reads the statements from the migration itself, which `tasks_migrations` also loads"
)]
#[path = "../database/migrations/2026_12_28_950000_add_task_feedback_fixups_ci_charge.rs"]
mod feedback_ci_charge_migration;
/// The migration that makes a fix-up's subtask nullable, for the test that it keeps every fix-up.
#[cfg(test)]
#[expect(dead_code, reason = "the test runs only its statements again")]
#[expect(
    clippy::duplicate_mod,
    reason = "the test reads the statements from the migration itself, which `tasks_migrations` also loads"
)]
#[path = "../database/migrations/2026_12_20_995000_nullable_task_feedback_fixup_subtask.rs"]
mod feedback_fixup_migration;
/// The migration that records the first production release of each merge, for the test that it gives no merge a time.
#[cfg(test)]
#[expect(dead_code, reason = "the test runs only its statements again")]
#[expect(
    clippy::duplicate_mod,
    reason = "the test reads the statements from the migration itself, which `tasks_migrations` also loads"
)]
#[path = "../database/migrations/2026_12_31_960000_create_task_first_releases.rs"]
mod first_releases_migration;
mod groups;
mod interventions;
mod lifecycle;
mod maintenance;
/// The migration to the `manual` and `autopilot` modes, for the test that every task keeps the mode it ran in.
#[cfg(test)]
#[expect(dead_code, reason = "the test runs only its statements again")]
#[expect(
    clippy::duplicate_mod,
    reason = "the test reads the statements from the migration itself, which `tasks_migrations` also loads"
)]
#[path = "../database/migrations/2026_12_30_960000_manual_task_mode.rs"]
mod manual_mode_migration;
mod merge;
mod merged;
mod metrics;
mod model;
/// The migration that numbers the tasks, for the test of its backfill.
#[cfg(test)]
#[expect(dead_code, reason = "the test runs only its backfill again")]
#[expect(
    clippy::duplicate_mod,
    reason = "the test reads the backfill from the migration itself, which `tasks_migrations` also loads"
)]
#[path = "../database/migrations/2026_12_24_950000_number_tasks.rs"]
mod number_migration;
mod objective;
mod orchestrator;
mod owner;
mod park;
mod pricing;
mod problem;
mod publish;
/// The migration that drops the publish modes, for the test that it keeps every publication.
#[cfg(test)]
#[expect(dead_code, reason = "the test runs only its statements again")]
#[expect(
    clippy::duplicate_mod,
    reason = "the test reads the statements from the migration itself, which `tasks_migrations` also loads"
)]
#[path = "../database/migrations/2026_12_19_990000_drop_task_publish_modes.rs"]
mod publish_modes_migration;
/// The migration that creates the published revision log, for the test of its backfill.
#[cfg(test)]
#[expect(dead_code, reason = "the test runs only its statements again")]
#[expect(
    clippy::duplicate_mod,
    reason = "the test reads the statements from the migration itself, which `tasks_migrations` also loads"
)]
#[path = "../database/migrations/2026_12_20_996000_create_task_published_revisions.rs"]
mod published_revisions_migration;
mod pulls;
mod queue;
mod receipt;
mod recovery;
mod relay;
mod reservation;
mod retries;
mod roles;
mod runner;
mod scheduled;
/// The migration that creates the start queue, for the tests of its backfill.
#[cfg(test)]
#[expect(dead_code, reason = "the tests run only its backfill again")]
#[expect(
    clippy::duplicate_mod,
    reason = "the tests read the backfill from the migration itself, which `tasks_migrations` also loads"
)]
#[path = "../database/migrations/2026_12_22_970000_create_task_start_queue.rs"]
mod start_queue_migration;
mod store;
mod task_checks;
mod tasks;
mod teardown;
mod turn_failures;
mod validation;
mod wake;
mod workflow;

use std::collections::HashMap;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension as RequestExtension, Json, body::Bytes};
use chrono::Utc;
use futures::future::BoxFuture;
use laravel::{
    container::{Inject, Registrar},
    db::Migrations,
};
use orbit_extension::{
    Api, Caller, Extension, Host, HostResult, Refusal, Registry, ScheduledWork, TaskName,
};
use serde_json::{Map, Value, json};

pub use brief_review::{BriefVerdict, VerdictSubmission, submit as submit_brief_verdict};
pub use model::{AttentionReason, TaskMode};
pub use pulls::PullRequestReactions;

use orbit_github_repository as github;

const SLUG: &str = "tasks";

laravel::db::migrations!(fn tasks_migrations = "database/migrations");

#[derive(Debug)]
struct Tasks;

impl Extension for Tasks {
    fn slug(&self) -> &'static str {
        SLUG
    }

    fn description(&self) -> &'static str {
        "Tasks with ordered objectives, reservations, checks and review, delivery insights, CI runners and Project maintenance."
    }

    fn dependencies(&self) -> &'static [&'static str] {
        &["ai-router"]
    }

    fn configure(&self, config: &mut laravel::config::Config, env: &laravel::config::Env) {
        config.set(pulls::TrustedReviewers::from_env(env));
    }

    fn live_event_types(&self) -> orbit_extension::live::EventTypes {
        orbit_extension::live::EventTypes {
            fleet: &[tasks::CREATED, tasks::UPDATED, tasks::DELETED],
            ..Default::default()
        }
    }

    fn routes(&self, route: &mut Api<'_>) {
        route.get("task:list", "/tasks", list_route);
        route.post("task:create", "/tasks", create_route);
        route.post(
            "task:annotator-batch:create",
            "/tasks/annotator-batches",
            annotator_batch_route,
        );
        route.http_only("task:annotator-batch:create");
        route.get("task:show", "/tasks/{task}", show_route);
        route.get("task:agent:list", "/tasks/{task}/agents", agents_route);
        route.get("task:history", "/tasks/{task}/history", history_route);
        route.patch("task:update", "/tasks/{task}", update_route);
        route.delete("task:destroy", "/tasks/{task}", destroy_route);
        route.post("task:archive", "/tasks/{task}/archive", archive_route);
        route.post(
            "task:brief-review",
            "/tasks/{task}/brief-reviews",
            brief_review_route,
        );
        route.post("task:start", "/tasks/{task}/start", start_route);
        route.post("task:turn", "/tasks/{task}/turns", turn_route);
        route.post("task:finish", "/tasks/{task}/finish", finish_route);
        route.post("task:cancel", "/tasks/{task}/cancel", cancel_route);
        route.post("task:complete", "/tasks/{task}/complete", complete_route);
        route.get(
            "task:recovery-bundle",
            "/tasks/{task}/recovery-bundle",
            recovery_bundle_route,
        );
        route.post(
            "task:request-changes",
            "/tasks/{task}/request-changes",
            request_changes_route,
        );
        route.post(
            "task:resolve-conflicts",
            "/tasks/{task}/resolve-conflicts",
            resolve_conflicts_route,
        );
        route.post("task:wake", "/tasks/{task}/wake", wake_route);
        route.post("task:step", "/tasks/{task}/step", step_route);
        route.post("task:park", "/tasks/{task}/park", park_route);
        route.put(
            "task:model-set",
            "/tasks/{task}/models/{role}",
            model_set_route,
        );
        route.get(
            "task-orchestrator:show",
            "/task-orchestrator",
            task_orchestrator_show,
        );
        route.patch(
            "task-orchestrator:update",
            "/task-orchestrator",
            task_orchestrator_update,
        );
        route.get("task-models:show", "/task-models", task_models_show);
        route.patch("task-models:update", "/task-models", task_models_update);
        route.get("model-price:list", "/model-prices", pricing::list);
        route.post("model-price:create", "/model-prices", pricing::create);
        maintenance::routes(route);
    }

    fn conn_instances(&self) -> BoxFuture<'_, HostResult<Vec<i64>>> {
        Box::pin(async { Ok(store::conn_instances().await?) })
    }

    fn annotation_attempt_exists(
        &self,
        task_id: Option<i64>,
        attempt_id: i64,
    ) -> BoxFuture<'_, HostResult<bool>> {
        Box::pin(conversations::attempt_exists(task_id, attempt_id))
    }

    fn annotation_root_thread(
        &self,
        instance_id: i64,
    ) -> BoxFuture<'_, HostResult<Option<orbit_extension::AnnotationRootThread>>> {
        Box::pin(conversations::annotation_root_thread(instance_id))
    }

    fn task_names<'a>(
        &'a self,
        ids: &'a [i64],
    ) -> BoxFuture<'a, HostResult<HashMap<i64, TaskName>>> {
        Box::pin(async move { Ok(store::names(ids).await?) })
    }

    fn observe_conn<'a>(
        &'a self,
        observation: &'a orbit_proto::conn::Observation,
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            let host = laravel::resolve::<dyn Host>()
                .await
                .map_err(database_error)?;
            Box::pin(workflow::observe(host.into(), observation)).await
        })
    }

    fn conn_servers_returned<'a>(
        &'a self,
        environments: &'a [String],
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            let sent = deliveries::returned(environments).await;
            sent.and(orchestrator::returned(environments).await)
        })
    }

    fn reconcile_runtime(&self) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async {
            let reconciled = reconcile_tasks().await;
            // Maintenance recovers on its own: neither failure holds up the other.
            let maintained = maintenance::reconcile().await;
            if let (Err(_), Err(error)) = (&reconciled, &maintained) {
                tracing::warn!(code = error.code, "Could not reconcile maintenance rounds");
            }
            reconciled.and(maintained)
        })
    }

    fn copy_admission_may_have_reopened(&self, project: i64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            let host: std::sync::Arc<dyn Host> = laravel::resolve::<dyn Host>()
                .await
                .map_err(database_error)?
                .into();
            // The queue first: a resumed start can wait for whoever holds its task.
            queue::wake_linux(&host).await;
            let resumed =
                lifecycle::resume_waiting(&host, Some(project), lifecycle::Claim::Wait).await;
            // A create or deploy of the default can have moved its checkout to another commit.
            maintenance::observe::source_changed(project).await?;
            resumed
        })
    }

    fn vm_templates(&self) -> BoxFuture<'_, HostResult<Vec<String>>> {
        Box::pin(async { Ok(store::runner_templates().await?) })
    }

    fn provider_template_turn<'a>(
        &'a self,
        nodes: &'a [orbit_extension::NodeFacts],
        operation: &'a str,
    ) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(store::provider_template_turn(nodes, operation))
    }

    fn provider_template_idle<'a>(
        &'a self,
        node: &'a orbit_extension::NodeFacts,
    ) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(store::provider_template_idle(node))
    }

    fn vm_capacity_raised<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            let host: std::sync::Arc<dyn Host> = laravel::resolve::<dyn Host>()
                .await
                .map_err(database_error)?
                .into();
            store::reconcile_parked_slots(Some(node)).await?;
            queue::wake(&host).await;
            Ok(())
        })
    }

    fn scheduled_work(&self) -> &'static [ScheduledWork] {
        static WORK: [ScheduledWork; 9] = [
            ScheduledWork {
                period: workflow::ACTIVE_TURN_RECONCILE_PERIOD,
                tick: || Box::pin(workflow::reconcile_active_turns_tick()),
                while_disabled: false,
            },
            ScheduledWork {
                period: retries::PERIOD,
                tick: || Box::pin(retries::scheduled()),
                while_disabled: false,
            },
            ScheduledWork {
                // Read every open task pull request, and with `auto_merge` every open pull request, again. Webhooks
                // drive every live change; this safety net picks up a dropped webhook, a mergeability GitHub computed
                // later or a missed `merge_group.destroyed` within ten minutes, so it spends little of the App's
                // hourly GitHub rate limit.
                period: pulls::RECONCILE_PERIOD,
                tick: || Box::pin(PullRequestReactions.reconcile_tick()),
                while_disabled: false,
            },
            ScheduledWork {
                period: std::time::Duration::from_hours(1),
                tick: || Box::pin(maintenance::observe::tick()),
                while_disabled: false,
            },
            ScheduledWork {
                // Check the durable week slot on the same cadence as observation.
                period: std::time::Duration::from_hours(1),
                tick: || Box::pin(maintenance::routine::tick()),
                while_disabled: false,
            },
            ScheduledWork {
                period: metrics::REFRESH_PERIOD,
                tick: || Box::pin(workflow::refresh_active_turns_tick()),
                while_disabled: false,
            },
            ScheduledWork {
                period: std::time::Duration::from_mins(1),
                tick: || Box::pin(minute_tick()),
                while_disabled: false,
            },
            ScheduledWork {
                period: maintenance::findings::PERIOD,
                tick: || Box::pin(maintenance::findings::tick()),
                while_disabled: false,
            },
            ScheduledWork {
                period: maintenance::facts::PERIOD,
                tick: || Box::pin(maintenance::facts::tick()),
                while_disabled: false,
            },
        ];
        &WORK
    }

    fn linux_task_capacity_changed(&self) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            let host: std::sync::Arc<dyn Host> = laravel::resolve::<dyn Host>()
                .await
                .map_err(database_error)?
                .into();
            queue::wake_linux(&host).await;
            Ok(())
        })
    }

    fn claimed_linux_wakes<'a>(&'a self, node: &'a str) -> BoxFuture<'a, Vec<i64>> {
        Box::pin(wake::claimed_on(node))
    }

    fn deferred_linux_wake_nodes(&self) -> BoxFuture<'_, HostResult<Vec<String>>> {
        Box::pin(wake::reserved_nodes())
    }

    fn node_converged<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            let host: std::sync::Arc<dyn Host> = laravel::resolve::<dyn Host>()
                .await
                .map_err(database_error)?
                .into();
            let nodes = host.linux_task_nodes().await?;
            if queue::is_eligible_linux_task_node(&nodes, node) {
                // `node.converge` awaits this hook while it holds its node locks, and a deferred wake's `instance.wake`
                // can queue behind them: the hook only signals the queue, so the Operation ends and frees the nodes.
                queue::wake_linux(&host).await;
            }
            Ok(())
        })
    }

    /// A node's agent is back, online or updated: reconcile active turns and look at parking again
    /// (`task/park-and-wake`). A sleep the agent refused while it was old or away may succeed now. The automatic retries
    /// that wait for the node, such as a macOS start that failed while it was offline, run now ([`retries`]).
    fn node_agent_returned<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            let host: std::sync::Arc<dyn Host> = laravel::resolve::<dyn Host>()
                .await
                .map_err(database_error)?
                .into();
            if host.extension_enabled(SLUG).await? {
                if let Err(error) = maintenance::observe::deployed::returned(node).await {
                    tracing::warn!(
                        code = error.code,
                        "Could not retry the dependency inventories of a node"
                    );
                }
                if host
                    .node(node)
                    .await?
                    .is_some_and(|facts| facts.platform == "macos")
                {
                    queue::wake(&host).await;
                }
                workflow::reconcile_on_node(&host, node).await?;
                retries::tick_for_node(&host, node).await?;
            }
            Ok(())
        })
    }

    fn deployment_settled<'a>(
        &'a self,
        event: &'a orbit_extension::DeploymentSettled,
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            let host: std::sync::Arc<dyn Host> = laravel::resolve::<dyn Host>()
                .await
                .map_err(database_error)?
                .into();
            merged::deployment_settled(&*host, event).await
        })
    }

    fn instance_deployed<'a>(
        &'a self,
        event: &'a orbit_extension::InstanceDeployed,
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(maintenance::observe::deployed::deployed(event))
    }

    /// A destroyed task Instance frees its host's VM slot and wakes the Mac FIFO (`task/slot-release`). This covers a
    /// standalone `instance:destroy` of a clone whose rollback destroy failed and left its slot held.
    fn teardown_instance(&self, instance: i64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            let host: std::sync::Arc<dyn Host> = laravel::resolve::<dyn Host>()
                .await
                .map_err(database_error)?
                .into();
            let Some(facts) = host.instance(instance).await? else {
                return Ok(());
            };
            let released = tasks::transaction(async {
                Ok(
                    store::release_destroyed_slot(facts.project_id, &facts.name, &facts.node)
                        .await?,
                )
            })
            .await?;
            if released {
                queue::wake(&host).await;
            }
            Ok(())
        })
    }

    fn migrations(&self) -> Migrations {
        tasks_migrations()
    }

    fn services(&self, services: &mut Registrar) {
        services.instance(queue::Queues::default());
        services.instance(lifecycle::Starts::default());
        services.instance(wake::WakeState::default());
        services.instance(park::ParkState::default());
        services.instance(deliveries::Dispatcher::default());
        services.instance_as::<dyn orbit_extension::task_groups::TaskGroups>(std::sync::Arc::new(
            groups::Groups,
        ));
        services.instance_as::<dyn orbit_extension::task_merge::TaskReviews>(std::sync::Arc::new(
            merge::Reviews,
        ));
        services.instance_as::<dyn orbit_extension::task_pull_requests::TaskPullRequests>(
            std::sync::Arc::new(merged::PullRequests),
        );
        // The only `TaskMergeQueue`: the Hub's webhook dispatch, publication, conflict rounds and wakes all reach it.
        services.instance_as::<dyn orbit_extension::task_merge::TaskMergeQueue>(
            std::sync::Arc::new(PullRequestReactions),
        );
        services.instance_as::<dyn orbit_extension::insights::TaskItemsSource>(
            std::sync::Arc::new(dashboard::Source),
        );
        services.instance_as::<dyn orbit_extension::insights::PullRequestWaitsSource>(
            std::sync::Arc::new(dashboard::Source),
        );
        maintenance::services(services);
    }

    fn project_settings(&self) -> &'static [&'static str] {
        &[
            roles::PROJECT_SETTING,
            check::SETTING,
            runner::EXECUTION,
            runner::PROJECT_SETTING,
            maintenance::settings::AUTO_MERGE,
            maintenance::settings::MAINTENANCE,
            maintenance::settings::TASK_MODE,
        ]
    }

    fn show_project_settings(&self, project: i64) -> BoxFuture<'_, HostResult<Map<String, Value>>> {
        Box::pin(async move {
            let placement = runner::project(project).await?;
            let mut settings = maintenance::settings::show(project).await?;
            settings.extend([
                (
                    roles::PROJECT_SETTING.to_owned(),
                    roles::project_view(project).await?,
                ),
                (
                    check::SETTING.to_owned(),
                    json!(check::command(project).await?),
                ),
                (
                    runner::EXECUTION.to_owned(),
                    json!(placement.execution.map(model::Execution::as_str)),
                ),
                (
                    runner::PROJECT_SETTING.to_owned(),
                    runner::view(placement.runner.as_ref()),
                ),
            ]);
            Ok(settings)
        })
    }

    fn update_project_settings(
        &self,
        project: i64,
        changes: Map<String, Value>,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            if let Some(value) = changes.get(roles::PROJECT_SETTING) {
                roles::set_project(project, value).await?;
            }
            if let Some(value) = changes.get(check::SETTING) {
                check::set_command(project, value).await?;
            }
            runner::set_project(project, &changes).await?;
            if changes.contains_key(maintenance::settings::AUTO_MERGE)
                || changes.contains_key(maintenance::settings::MAINTENANCE)
                || changes.contains_key(maintenance::settings::TASK_MODE)
            {
                maintenance::settings::update(project, &changes).await?;
                if changes.contains_key(maintenance::settings::AUTO_MERGE) {
                    owner::resume_after_commit().await?;
                }
            }
            if changes.contains_key(runner::EXECUTION)
                || changes.contains_key(runner::PROJECT_SETTING)
            {
                let host: std::sync::Arc<dyn Host> = laravel::resolve::<dyn Host>()
                    .await
                    .map_err(database_error)?
                    .into();
                laravel::db::after_commit(move || async move {
                    queue::wake(&host).await;
                    Ok(())
                })
                .await
                .map_err(database_error)?;
            }
            Ok(())
        })
    }

    /// Waits for queued starts, wakes, park checks and pull request follow-ups for this application.
    fn background_settled(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            lifecycle::starts_settled().await;
            wake::settled_claims().await;
            queue::settled().await;
            park::settled().await;
            maintenance::observe::settled().await;
        })
    }

    fn destroying_project(&self, project: i64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            if store::open_tasks(project).await? > 0 {
                return Err(Refusal::conflict(
                    "project.has_task_groups",
                    "The Project still has tasks that have not ended. Cancel or complete them first.",
                ));
            }
            maintenance::refuse_with_runners(project).await?;
            maintenance::settings::remove(project).await?;
            // A task of another Project that waits for one of these finds its blocker gone once the deletion commits.
            dependencies::project_deleting(project).await?;
            // The Project foreign keys cascade the deletion of task history and settings.
            for task in store::project_task_ids(project).await? {
                tasks::publish(tasks::DELETED, task).await?;
            }
            Ok(())
        })
    }

    /// A Project's ended tasks and settings carry over to the repository Project; open tasks hold it.
    fn converting_project(&self, project: i64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            if store::open_tasks(project).await? > 0 {
                return Err(Refusal::conflict(
                    "project.type_in_use",
                    "The Project still has tasks that have not ended. Cancel or complete them before converting it.",
                ));
            }
            Ok(())
        })
    }
}

/// What the scheduler looks at every minute: gates that waited long enough to park, inactive agent turns, events for an owner
/// thread that may be sent again, advisory feeds that are due, and deployed Instances whose dependencies could not be read yet.
/// A failure of one holds up no other.
async fn minute_tick() -> HostResult<()> {
    let now = Utc::now();
    let parked = park::idle_gates().await;
    let told = deliveries::long_turns(now, deliveries::LONG_TURN).await;
    let sent = deliveries::retry_due(now).await;
    let retried = orchestrator::retry_unavailable().await;
    for error in [&told, &sent, &retried]
        .into_iter()
        .filter_map(|done| done.as_ref().err())
    {
        tracing::warn!(
            code = error.code,
            "Could not look at the owners' task events"
        );
    }
    if let Err(error) = maintenance::advisories::refresh().await {
        tracing::warn!(
            code = error.code,
            "Could not have the advisory feeds checked"
        );
    }
    if let Err(error) = maintenance::observe::deployed::tick().await {
        tracing::warn!(
            code = error.code,
            "Could not look at the dependency inventories of deployed Instances"
        );
    }
    parked.and(told).and(sent).and(retried)
}

/// Recovers what a Hub restart, or a switch that was off, held up in the task workflow.
async fn reconcile_tasks() -> HostResult<()> {
    let host: std::sync::Arc<dyn Host> = laravel::resolve::<dyn Host>()
        .await
        .map_err(database_error)?
        .into();
    if host.extension_enabled(SLUG).await? {
        // Before any workflow step pulls usage to price.
        pricing::sync_approved().await?;
        store::reconcile_parked_slots(None).await?;
        workflow::gate::adopt_all(&*host).await?;
        workflow::reconcile(&host).await?;
        // A running task a restart cut off before its first turn was saved waits for `task:start`.
        lifecycle::flag_stranded(&*host).await?;
        // A merge recorded before the restart ends its task now, also one whose end the restart cut off.
        merged::reconcile().await?;
        // A shared repair whose task ended while the Hub was down ends now.
        PullRequestReactions.reconcile_repairs().await?;
        // A release that settled while no Hub listened (`hub.release` swaps this very process) verifies
        // or flags the merged tasks it concerns now, in the background: it asks GitHub.
        let deployments = std::sync::Arc::clone(&host);
        laravel::task::spawn(async move {
            if let Err(error) = merged::reconcile_deployments(&*deployments).await {
                tracing::warn!(
                    code = error.code,
                    "Could not reconcile merged tasks with settled releases"
                );
            }
        });
        tasks::recover_requested().await?;
        // A blocker that ended while no Hub listened, or whose release a restart cut off, releases or
        // flags the tasks that wait for it now; a blocked task holds its start.
        dependencies::recover(&host).await?;
        // A task that entered `todo` just before a restart, before its start was queued, queues now.
        lifecycle::queue_unqueued(&*host).await?;
        // Requested starts that waited across, or were cut off by, a Hub restart try again once; admission decides
        // whether they wait on.
        lifecycle::resume_waiting(&host, None, lifecycle::Claim::Try).await?;
        orchestrator::retry_unavailable().await?;
        // The shared Mac FIFO drains once, so a wake a restart lost still runs.
        queue::wake_queued(&host).await?;
    }
    relay::invalidate(&*host).await
}

/// Adds the tasks extension to the Hub's registry.
pub fn register(registry: &mut Registry) {
    registry.register(Tasks);
}

/// Marks a task as needing attention and records the reason.
/// A new reason preserves the time the task first needed attention.
/// Returns false unless the ID identifies a top-level task.
///
/// # Errors
///
/// A database failure.
pub async fn flag_attention(
    task: i64,
    reason: AttentionReason,
    message: Option<&str>,
) -> HostResult<bool> {
    tasks::transaction(async {
        let changed = store::flag(task, reason, message, Utc::now()).await?;
        if changed {
            tasks::publish(tasks::UPDATED, task).await?;
        }
        Ok(changed)
    })
    .await
}

/// [`flag_attention`] with `turn_failed` for a turn whose prompt never reached Conn, and why.
pub(crate) async fn flag_turn_failed(
    task: i64,
    message: &str,
    failure: &turn_failures::TurnFailure,
) -> HostResult<()> {
    tasks::transaction(async {
        if store::flag(task, AttentionReason::TurnFailed, Some(message), Utc::now()).await? {
            turn_failures::flagged(task, None, failure, Utc::now()).await?;
            tasks::publish(tasks::UPDATED, task).await?;
        }
        Ok(())
    })
    .await
}

/// The input a task's Operation records: the task's ID only, so `operation:show` and a restart that interrupts it name
/// the task (`operation.interrupted`). It never holds a prompt, command, credential or other secret.
pub(crate) fn operation_input(task: i64) -> Value {
    json!({ "task_id": task })
}

/// Clears a task's `needs_attention`. Returns whether it needed attention.
///
/// # Errors
///
/// A database failure.
pub async fn clear_attention(task: i64) -> HostResult<bool> {
    tasks::transaction(async {
        let changed = store::clear(task, Utc::now()).await?;
        if changed {
            tasks::publish(tasks::UPDATED, task).await?;
            owner::resume_after_commit().await?;
        }
        Ok(changed)
    })
    .await
}

// ---- HTTP ----

fn data(value: Value) -> Json<Value> {
    Json(Value::Object(Map::from_iter([("data".to_owned(), value)])))
}

/// Removes the whitespace characters that the task text contract treats as blank.
fn trim_text(value: &str) -> &str {
    value.trim_matches([' ', '\t', '\n', '\r', '\0', '\x0B'])
}

fn validation(message: impl Into<String>) -> Refusal {
    Refusal::new(422, "validation_failed", message)
}

fn database_error(_: laravel::Error) -> Refusal {
    Refusal::new(500, "internal", "Could not access task records.")
}

async fn list_route(
    RequestExtension(caller): RequestExtension<Caller>,
    host: Inject<dyn Host>,
    query: Result<Query<Map<String, Value>>, QueryRejection>,
) -> Result<Json<Value>, Refusal> {
    let Query(query) = query.map_err(|e| validation(e.body_text()))?;
    Ok(Json(
        tasks::list(
            tasks::Reader {
                host: &*host,
                caller: &caller,
            },
            &tasks::ListArgs::parse(&query)?,
        )
        .await?,
    ))
}

/// `task:create` knows its caller: a Backlog draft's submission ID is scoped to it, and a draft with a source link needs
/// its Hub access.
async fn create_route(
    RequestExtension(caller): RequestExtension<Caller>,
    host: Inject<dyn Host>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, Refusal> {
    let Json(body) = body.map_err(|e| validation(e.body_text()))?;
    let by = tasks::Reader {
        host: &*host,
        caller: &caller,
    };
    Ok((
        StatusCode::CREATED,
        data(tasks::create(Some(by), &body).await?),
    )
        .into_response())
}

/// `task:annotator-batch:create` knows its caller: a thread's batch needs its environment access and Hub access.
async fn annotator_batch_route(
    RequestExtension(caller): RequestExtension<Caller>,
    host: Inject<dyn Host>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, Refusal> {
    let Json(body) = body.map_err(|e| validation(e.body_text()))?;
    let host: std::sync::Arc<dyn Host> = host.into();
    let (created, answer) = annotator_batch::create(&host, &caller, &body).await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, data(answer)).into_response())
}

async fn show_route(
    RequestExtension(caller): RequestExtension<Caller>,
    host: Inject<dyn Host>,
    Path(task): Path<String>,
) -> HostResult<Json<Value>> {
    // A read reports stored records only: it never pulls metrics, wakes the task instance or opens a Conn session.
    let id = tasks::task_id(&json!(task))?;
    Ok(data(
        tasks::read(
            tasks::Reader {
                host: &*host,
                caller: &caller,
            },
            id,
        )
        .await?,
    ))
}

async fn agents_route(Path(task): Path<String>) -> HostResult<Json<Value>> {
    Ok(data(workflow::list(tasks::task_id(&json!(task))?).await?))
}

/// `task:history` reads stored records only, after the caller's Hub access is checked.
async fn history_route(
    RequestExtension(caller): RequestExtension<Caller>,
    host: Inject<dyn Host>,
    Path(task): Path<String>,
    query: Result<Query<Map<String, Value>>, QueryRejection>,
) -> HostResult<Json<Value>> {
    let id = tasks::task_id(&json!(task))?;
    let Query(query) = query.map_err(|e| validation(e.body_text()))?;
    let args = evidence::history::Args::parse(&query)?;
    let authorized = evidence::history::authorize(&*host, &caller).await?;
    Ok(Json(evidence::history::read(authorized, id, &args).await?))
}

async fn recovery_bundle_route(
    RequestExtension(caller): RequestExtension<Caller>,
    host: Inject<dyn Host>,
    Path(task): Path<String>,
    query: Result<Query<Map<String, Value>>, QueryRejection>,
    headers: HeaderMap,
) -> HostResult<Response> {
    let id = tasks::task_id(&json!(task))?;
    let Query(query) = query.map_err(|e| validation(e.body_text()))?;
    recovery::download(&*host, &caller, id, &query, &headers).await
}

async fn update_route(
    Path(task): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Json<Value>, Refusal> {
    let Json(body) = body.map_err(|e| validation(e.body_text()))?;
    let task = tasks::task_id(&json!(task))?;
    Ok(data(tasks::update(task, &body).await?))
}

async fn destroy_route(Path(task): Path<String>) -> Result<Json<Value>, Refusal> {
    Ok(data(tasks::destroy(tasks::task_id(&json!(task))?).await?))
}

/// `task:archive` answers the archived task as `task:show` does.
async fn archive_route(
    RequestExtension(caller): RequestExtension<Caller>,
    host: Inject<dyn Host>,
    Path(task): Path<String>,
) -> HostResult<Json<Value>> {
    let id = tasks::task_id(&json!(task))?;
    archive::archive(&*host, id).await?;
    Ok(data(
        tasks::read(
            tasks::Reader {
                host: &*host,
                caller: &caller,
            },
            id,
        )
        .await?,
    ))
}

/// `task:brief-review` records a verdict on the task's current brief version and answers the task as `task:show` does.
async fn brief_review_route(
    RequestExtension(caller): RequestExtension<Caller>,
    host: Inject<dyn Host>,
    Path(task): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> HostResult<Json<Value>> {
    let id = tasks::task_id(&json!(task))?;
    let Json(body) = body.map_err(|e| validation(e.body_text()))?;
    brief_review::submit(id, brief_review::VerdictSubmission::parse(&body)?).await?;
    Ok(data(
        tasks::read(
            tasks::Reader {
                host: &*host,
                caller: &caller,
            },
            id,
        )
        .await?,
    ))
}

async fn start_route(
    host: Inject<dyn Host>,
    Path(task): Path<String>,
    body: Bytes,
) -> HostResult<Response> {
    lifecycle::start(
        host.into(),
        tasks::task_id(&json!(task))?,
        lifecycle::Start::parse(&body)?,
    )
    .await
}

async fn turn_route(
    host: Inject<dyn Host>,
    Path(task): Path<String>,
    body: Bytes,
) -> HostResult<Response> {
    lifecycle::turn(
        host.into(),
        tasks::task_id(&json!(task))?,
        workflow::InteractiveTurnInput::parse(&body)?,
    )
    .await
}

async fn finish_route(
    host: Inject<dyn Host>,
    Path(task): Path<String>,
    body: Bytes,
) -> HostResult<Response> {
    lifecycle::finish_interactive(
        host.into(),
        tasks::task_id(&json!(task))?,
        workflow::InteractiveFinishInput::parse(&body)?,
    )
    .await
}

/// `task:step` takes the next step of a manual task from the gate it is paused at.
async fn step_route(
    host: Inject<dyn Host>,
    Path(task): Path<String>,
    body: Bytes,
) -> HostResult<Response> {
    lifecycle::step(
        host.into(),
        tasks::task_id(&json!(task))?,
        workflow::gate::StepInput::parse(&body)?,
    )
    .await
}

/// `task:park` puts the awake task instance of an idle manual task to sleep and frees its slot.
async fn park_route(
    host: Inject<dyn Host>,
    Path(task): Path<String>,
    body: Bytes,
) -> HostResult<Response> {
    lifecycle::park(
        host.into(),
        tasks::task_id(&json!(task))?,
        workflow::gate::parse_park(&body)?,
    )
    .await
}

async fn cancel_route(
    host: Inject<dyn Host>,
    Path(task): Path<String>,
    body: Bytes,
) -> HostResult<Response> {
    lifecycle::end(
        host.into(),
        tasks::task_id(&json!(task))?,
        lifecycle::End::Cancel,
        teardown::EndInput::parse(&body)?,
    )
    .await
}

async fn complete_route(
    host: Inject<dyn Host>,
    Path(task): Path<String>,
    body: Bytes,
) -> HostResult<Response> {
    lifecycle::end(
        host.into(),
        tasks::task_id(&json!(task))?,
        lifecycle::End::Complete,
        teardown::EndInput::parse(&body)?,
    )
    .await
}

/// `task:request-changes` checks its caller's Hub access before it reads a replay or records anything.
async fn request_changes_route(
    RequestExtension(caller): RequestExtension<Caller>,
    host: Inject<dyn Host>,
    Path(task): Path<String>,
    body: Bytes,
) -> HostResult<Response> {
    correction::authorize(&*host, &caller).await?;
    let task = tasks::task_id(&json!(task))?;
    correction::request(host.into(), task, correction::Input::parse(&body)?).await
}

async fn task_orchestrator_show() -> HostResult<Json<Value>> {
    Ok(data(orchestrator::show().await?))
}

async fn task_orchestrator_update(
    host: Inject<dyn Host>,
    body: Result<Json<Value>, JsonRejection>,
) -> HostResult<Json<Value>> {
    let Json(body) = body.map_err(|e| validation(e.body_text()))?;
    Ok(data(
        tasks::transaction(orchestrator::update(&*host, &body)).await?,
    ))
}

async fn task_models_show() -> HostResult<Json<Value>> {
    Ok(data(tasks::transaction(roles::hub_view()).await?))
}

async fn task_models_update(body: Result<Json<Value>, JsonRejection>) -> HostResult<Json<Value>> {
    let Json(body) = body.map_err(|e| validation(e.body_text()))?;
    Ok(data(tasks::transaction(update_hub_models(&body)).await?))
}

async fn update_hub_models(body: &Value) -> HostResult<Value> {
    roles::set_hub(body).await?;
    roles::hub_view().await
}

async fn model_set_route(
    host: Inject<dyn Host>,
    Path((task, role)): Path<(String, String)>,
    body: Result<Json<Value>, JsonRejection>,
) -> HostResult<Json<Value>> {
    let task = tasks::task_id(&json!(task))?;
    let role = roles::role(&role)?;
    let Json(body) = body.map_err(|e| validation(e.body_text()))?;
    let input = roles::SetInput::parse(&body)?;
    let _lock = host.try_lock(SLUG, &task.to_string())?;
    Ok(data(roles::set(task, role, input).await?))
}

async fn resolve_conflicts_route(
    host: Inject<dyn Host>,
    Path(task): Path<String>,
) -> HostResult<Response> {
    conflict::request(host.into(), tasks::task_id(&json!(task))?).await
}

async fn wake_route(
    RequestExtension(caller): RequestExtension<Caller>,
    host: Inject<dyn Host>,
    Path(task): Path<String>,
    body: Bytes,
) -> HostResult<Response> {
    let task = tasks::task_id(&json!(task))?;
    wake::explicit(host.into(), &caller, task, wake::Input::parse(&body)?).await
}

#[cfg(test)]
mod tests {
    mod provider_template;
    use laravel::Application;
    use laravel::config::{Env, database::ConnectionConfig};

    use super::*;

    laravel::db::migrations!(fn test_migrations = "database/test_migrations");

    fn private_dir() -> tempfile::Builder<'static, 'static> {
        use std::os::unix::fs::PermissionsExt as _;

        let mut builder = tempfile::Builder::new();
        builder.permissions(std::fs::Permissions::from_mode(0o700));
        builder
    }

    fn migrated_database() -> Vec<u8> {
        let dir = private_dir().tempdir().unwrap();
        let path = dir.path().join("template.db");
        let app = builder(ConnectionConfig::new("sqlite::memory:").max_connections(1)).create();
        laravel::testing::__run(app.scope(async || {
            laravel::db::migrate().await.unwrap();
            store::sql("VACUUM INTO ?1")
                .unwrap()
                .bind(path.to_str().unwrap())
                .statement()
                .await
                .unwrap();
        }));
        std::fs::read(path).unwrap()
    }

    /// Each application owns a writable copy of the Tasks schema and its test Project columns.
    pub(crate) fn app() -> Application {
        app_with(|_| {})
    }

    /// [`app`] with the test's own services bound too, such as a Host.
    pub(crate) fn app_with(services: fn(&mut laravel::container::Registrar)) -> Application {
        use laravel::config::database::{SqliteJournalMode, SqliteOptions, SqliteSynchronous};

        // Remove even copies held by a retained application when the test thread exits.
        thread_local! {
            static ROOT: tempfile::TempDir = private_dir().tempdir().unwrap();
        }
        static TEMPLATE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
        // Keep the migration runtime separate from the caller's Tokio runtime.
        let template =
            TEMPLATE.get_or_init(|| std::thread::spawn(migrated_database).join().unwrap());
        let dir = ROOT.with(|root| private_dir().tempdir_in(root).unwrap());
        let path = dir.path().join("tasks.db");
        std::fs::write(&path, template).unwrap();
        let database = ConnectionConfig::sqlite(
            SqliteOptions::new()
                .filename(path)
                .journal_mode(SqliteJournalMode::Wal)
                .synchronous(SqliteSynchronous::Normal)
                .busy_timeout(std::time::Duration::from_secs(5)),
        )
        .max_connections(1);
        builder(database)
            .with_services(move |registrar| {
                registrar.instance(dir);
            })
            .with_services(services)
            .create()
    }

    fn builder(database: ConnectionConfig) -> laravel::foundation::ApplicationBuilder {
        let mut migrations = test_migrations();
        migrations.add(Tasks.migrations());
        Application::configure()
            .replace_env(Env::from_iter([
                ("APP_ENV", "testing".to_owned()),
                // Seals the AI Router credentials a test records.
                (
                    "APP_KEY",
                    laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc),
                ),
            ]))
            .with_config(move |config, _| {
                config.database.add_connection("tasks", database);
                config.database.default = "tasks".into();
            })
            .with_migrations(migrations)
            .with_services(orbit_extension::testing::register)
            .with_services(|services| {
                services.instance(maintenance::observe::Refreshes::default());
            })
    }

    async fn task(parent: Option<(i64, i64)>) -> i64 {
        store::insert(
            &store::New {
                objectives: None,
                project_id: 1,
                parent,
                title: "t",
                brief: "b",
                status: "backlog",
                issue: None,
                runner: None,
                mode: None,
                owner: None,
                ready_at: None,
            },
            Utc::now(),
        )
        .await
        .unwrap()
    }

    #[laravel::test(app = app)]
    async fn attention_is_flagged_with_a_reason_and_cleared(_app: Application) {
        laravel::db::default_connection()
            .unwrap()
            .query("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
            .statement()
            .await
            .unwrap();
        let id = task(None).await;
        let subtask = task(Some((id, 1))).await;

        assert!(
            store::flag(
                id,
                AttentionReason::AgentQuestion,
                Some("Which table?"),
                Utc::now()
            )
            .await
            .unwrap()
        );
        let first = store::get(id).await.unwrap().unwrap().attention.unwrap();
        assert_eq!(first.reason, AttentionReason::AgentQuestion);
        assert_eq!(first.message.as_deref(), Some("Which table?"));

        // A new reason keeps the time the task first needed attention.
        assert!(
            store::flag(id, AttentionReason::TurnFailed, None, Utc::now())
                .await
                .unwrap()
        );
        let second = store::get(id).await.unwrap().unwrap().attention.unwrap();
        assert_eq!(second.reason, AttentionReason::TurnFailed);
        assert_eq!(second.message, None);
        assert_eq!(second.since, first.since);

        // Attention is the task's, never a subtask's.
        assert!(
            !store::flag(subtask, AttentionReason::Approval, None, Utc::now())
                .await
                .unwrap()
        );
        assert!(store::clear(id, Utc::now()).await.unwrap());
        assert!(store::get(id).await.unwrap().unwrap().attention.is_none());
        assert!(!store::clear(id, Utc::now()).await.unwrap());
    }

    /// Each task's `task_attention_events`, oldest first: reason, message, and whether it is still open.
    async fn attention_events(task: i64) -> Vec<(String, Option<String>, bool)> {
        store::sql(
            "SELECT reason, message, cleared_at IS NULL FROM task_attention_events WHERE task_id = ?1 ORDER BY id",
        )
        .unwrap()
        .bind(task)
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| {
            (
                row.try_get(0).unwrap(),
                row.try_get(1).unwrap(),
                row.try_get(2).unwrap(),
            )
        })
        .collect()
    }

    #[laravel::test(app = app)]
    async fn attention_flags_are_kept_as_events_that_open_and_close_with_the_flag(
        _app: Application,
    ) {
        laravel::db::default_connection()
            .unwrap()
            .query("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
            .statement()
            .await
            .unwrap();
        let id = task(None).await;
        let subtask = task(Some((id, 1))).await;
        let event = |reason: &str, message: Option<&str>, open: bool| {
            (reason.to_owned(), message.map(str::to_owned), open)
        };

        store::flag(
            id,
            AttentionReason::AgentQuestion,
            Some("Which?"),
            Utc::now(),
        )
        .await
        .unwrap();
        // The same reason again opens no second event; its message follows the flag.
        store::flag(
            id,
            AttentionReason::AgentQuestion,
            Some("Which table?"),
            Utc::now(),
        )
        .await
        .unwrap();
        assert_eq!(
            attention_events(id).await,
            [event("agent_question", Some("Which table?"), true)]
        );

        // Another reason closes the open event and opens its own.
        store::flag(id, AttentionReason::TurnFailed, None, Utc::now())
            .await
            .unwrap();
        assert_eq!(
            attention_events(id).await,
            [
                event("agent_question", Some("Which table?"), false),
                event("turn_failed", None, true)
            ]
        );
        assert!(store::clear(id, Utc::now()).await.unwrap());
        assert!(attention_events(id).await.iter().all(|(_, _, open)| !open));

        // A clear on a held merge shows `pull_request_merged` again, as an open event of its own.
        store::sql("UPDATE tasks SET merge_held_at = ?2 WHERE id = ?1")
            .unwrap()
            .bind(id)
            .bind(store::ts(Utc::now()))
            .statement()
            .await
            .unwrap();
        store::flag(id, AttentionReason::AgentQuestion, None, Utc::now())
            .await
            .unwrap();
        assert!(store::clear(id, Utc::now()).await.unwrap());
        let events = attention_events(id).await;
        assert_eq!(
            events[2..],
            [
                event("agent_question", None, false),
                event("pull_request_merged", Some(crate::merged::HELD), true)
            ]
        );
        // The merge's own flag stays through a clear, and its event stays open.
        assert!(!store::clear(id, Utc::now()).await.unwrap());
        assert_eq!(attention_events(id).await.len(), 4);

        // The end of the task closes it. A subtask has no attention and no events.
        store::end(id, crate::model::TaskStatus::Completed, Utc::now())
            .await
            .unwrap();
        assert!(attention_events(id).await.iter().all(|(_, _, open)| !open));
        assert!(
            !store::flag(subtask, AttentionReason::Approval, None, Utc::now())
                .await
                .unwrap()
        );
        assert_eq!(attention_events(subtask).await, Vec::new());
    }

    /// Each event's reason and when it was cleared.
    async fn attention_clears(task: i64) -> Vec<(String, Option<String>)> {
        store::sql(
            "SELECT reason, cleared_at FROM task_attention_events WHERE task_id = ?1 ORDER BY id",
        )
        .unwrap()
        .bind(task)
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| (row.try_get(0).unwrap(), row.try_get(1).unwrap()))
        .collect()
    }

    async fn run(statement: &'static str, task: i64, at: &str) {
        store::sql(statement)
            .unwrap()
            .bind(task)
            .bind(at)
            .statement()
            .await
            .unwrap();
    }

    #[laravel::test(app = app)]
    async fn task_review_boundary_historical_failed_task_closes_attention(_app: Application) {
        laravel::db::default_connection()
            .unwrap()
            .query("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
            .statement()
            .await
            .unwrap();
        let ended = "2026-12-18 10:00:00+00:00";
        let reason =
            |reason: &str, cleared: Option<&str>| (reason.to_owned(), cleared.map(str::to_owned));

        // An end that leaves the reason in place closes its event at `ended_at`.
        let only_ended = task(None).await;
        store::flag(only_ended, AttentionReason::TurnFailed, None, Utc::now())
            .await
            .unwrap();
        run(
            "UPDATE tasks SET ended_at = ?2, status = 'failed' WHERE id = ?1",
            only_ended,
            ended,
        )
        .await;
        assert_eq!(tasks::show(only_ended).await.unwrap()["status"], "failed");
        let status = tasks::status_of(&tasks::find(only_ended).await.unwrap()).unwrap();
        assert!(status.ended());
        assert_eq!(serde_json::to_value(status).unwrap(), "failed");
        assert_eq!(
            status.as_str().parse::<model::TaskStatus>().unwrap(),
            status
        );
        assert_eq!(
            attention_clears(only_ended).await,
            [reason("turn_failed", Some(ended))]
        );

        // A new reason in the statement that ends the task is recorded closed at once.
        let changed = task(None).await;
        store::flag(changed, AttentionReason::TurnFailed, None, Utc::now())
            .await
            .unwrap();
        run(
            "UPDATE tasks SET ended_at = ?2, attention_reason = 'check_failed', updated_at = ?2 WHERE id = ?1",
            changed,
            ended,
        )
        .await;
        assert_eq!(
            attention_clears(changed).await,
            [
                reason("turn_failed", Some(ended)),
                reason("check_failed", Some(ended))
            ]
        );
        // So is a reason raised on a task that already ended, and the same reason again opens nothing.
        run(
            "UPDATE tasks SET attention_reason = 'agent_question', updated_at = ?2 WHERE id = ?1",
            changed,
            ended,
        )
        .await;
        run(
            "UPDATE tasks SET attention_message = 'again', updated_at = ?2 WHERE id = ?1",
            changed,
            ended,
        )
        .await;
        assert_eq!(
            attention_clears(changed).await.last(),
            Some(&reason("agent_question", Some(ended)))
        );
        assert_eq!(attention_clears(changed).await.len(), 3);

        // A task recorded already ended and flagged gets a closed event.
        let inserted: i64 = store::sql(
            "INSERT INTO tasks (project_id, number, title, brief, status, attention_reason, attention_since, ended_at,
                                created_at, updated_at)
             VALUES (1, 100, 't', 'b', 'failed', 'check_failed', ?1, ?1, ?1, ?1) RETURNING id",
        )
        .unwrap()
        .bind(ended)
        .scalar()
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            attention_clears(inserted).await,
            [reason("check_failed", Some(ended))]
        );

        // The backfill: a flagged open task's event is open, an ended one's closed at its end, a subtask has none.
        let open = task(None).await;
        let subtask = task(Some((open, 1))).await;
        store::flag(open, AttentionReason::AgentQuestion, None, Utc::now())
            .await
            .unwrap();
        run(
            "UPDATE tasks SET attention_reason = 'approval', updated_at = ?2 WHERE id = ?1",
            subtask,
            ended,
        )
        .await;
        store::sql("DELETE FROM task_attention_events")
            .unwrap()
            .statement()
            .await
            .unwrap();
        store::sql(crate::attention_migration::BACKFILL)
            .unwrap()
            .statement()
            .await
            .unwrap();
        assert_eq!(
            attention_clears(open).await,
            [reason("agent_question", None)]
        );
        assert_eq!(
            attention_clears(inserted).await,
            [reason("check_failed", Some(ended))]
        );
        assert_eq!(
            attention_clears(only_ended).await,
            [reason("turn_failed", Some(ended))]
        );
        assert_eq!(attention_clears(subtask).await, Vec::new());
    }

    #[laravel::test(app = app)]
    async fn tasks_created_after_the_migration_are_tracked_for_touchless(_app: Application) {
        laravel::db::default_connection()
            .unwrap()
            .query("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
            .statement()
            .await
            .unwrap();
        let id = task(None).await;
        let tracked: (bool, bool) = {
            let row = store::sql(
                "SELECT track_touchless = 1, external_commit = 1 FROM tasks WHERE id = ?1",
            )
            .unwrap()
            .bind(id)
            .select_one()
            .await
            .unwrap()
            .unwrap();
            (row.try_get(0).unwrap(), row.try_get(1).unwrap())
        };
        assert_eq!(tracked, (true, false));
    }

    /// A `todo` task with a requested start, as a macOS start that asked for its copy is.
    async fn requested(project: i64) -> i64 {
        let id = store::insert(
            &store::New {
                parent: None,
                objectives: Some(&[crate::objective::review("look","Check totals.")]),
                project_id: project,
                title: "t",
                brief: "## Problem\n- Broken\n## Expected outcome\n- Fixed\n## Guardrails\n- Keep scope\n## Proof\n- Check results",
                status: "todo",
                issue: None,
                runner: None,
                mode: None,
                owner: None,
                ready_at: None,
            },
            Utc::now(),
        )
        .await
        .unwrap();
        store::reserve_instance(id, &format!("task-{id}"))
            .await
            .unwrap();
        store::request_start(id, Utc::now()).await.unwrap();
        id
    }

    #[laravel::test(app = app)]
    async fn linux_fifo_queue_preserves_queued_at_orders_fifo_and_isolates_from_requested_starts(
        _app: Application,
    ) {
        use orbit_extension::INSTANCE_TASK_CAPACITY_REACHED;

        laravel::db::default_connection()
            .unwrap()
            .query("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p1', 'p1', 'PP1', 'github_app'), (2, 'p2', 'p2', 'PP2', 'github_app')")
            .statement()
            .await
            .unwrap();
        let a = requested(1).await;
        let b = requested(2).await;
        let seed_wait = requested(1).await;

        let t1 = Utc::now();
        let t2 = t1 + chrono::Duration::seconds(5);
        let third = t1 + chrono::Duration::seconds(10);

        store::wait_linux_capacity(a, INSTANCE_TASK_CAPACITY_REACHED, "full", t1)
            .await
            .unwrap();
        store::wait_linux_capacity(b, INSTANCE_TASK_CAPACITY_REACHED, "full", t2)
            .await
            .unwrap();
        store::wait(seed_wait, "instance.default_seed_in_flight", "seed", t1)
            .await
            .unwrap();

        assert_eq!(store::linux_queued_starts().await.unwrap(), vec![a, b]);
        assert!(store::has_linux_queued_starts().await.unwrap());
        assert_eq!(store::position(a).await.unwrap(), Some(1));
        assert_eq!(store::position(b).await.unwrap(), Some(2));
        assert_eq!(store::position(seed_wait).await.unwrap(), None);
        // Linux capacity waiters are drained only by the FIFO queue, never by `requested_starts`.
        assert_eq!(
            store::requested_starts(None).await.unwrap(),
            vec![seed_wait]
        );

        // Re-waiting preserves original `queued_at` and FIFO order.
        let before_a: Option<String> =
            store::sql("SELECT queued_at FROM task_instances WHERE task_id = ?1")
                .unwrap()
                .bind(a)
                .scalar()
                .await
                .unwrap();
        store::wait_linux_capacity(a, INSTANCE_TASK_CAPACITY_REACHED, "still full", third)
            .await
            .unwrap();
        let after_a: Option<String> =
            store::sql("SELECT queued_at FROM task_instances WHERE task_id = ?1")
                .unwrap()
                .bind(a)
                .scalar()
                .await
                .unwrap();
        assert_eq!(after_a, before_a);
        assert_eq!(store::linux_queued_starts().await.unwrap(), vec![a, b]);

        // Clearing wait on admission removes `a` from the Linux queue so `b` moves to position 1.
        assert!(store::clear_wait(a).await.unwrap());
        assert_eq!(store::linux_queued_starts().await.unwrap(), vec![b]);
        assert_eq!(store::position(a).await.unwrap(), None);
        assert_eq!(store::position(b).await.unwrap(), Some(1));
    }

    fn mac(name: &str) -> orbit_extension::NodeFacts {
        orbit_extension::NodeFacts {
            id: orbit_extension::testing::node_id(name),
            name: name.into(),
            platform: "macos".into(),
            online: true,
            private_address: None,
            wireguard_peer: false,
            wireguard_address: None,
            serves_routes: false,
            roles: vec![],
            task_vm_count: 0,
            vm_templates: vec![],
            running_vm_templates: vec![],
            ready_templates: None,
            task_priority: 0,
            max_concurrent_vms: 1,
            task_instances: None,
            task_slots: None,
        }
    }

    #[laravel::test(app = app)]
    async fn mac_placement_breaks_priority_ties_by_held_slots_then_limit_then_name(
        _app: Application,
    ) {
        store::sql("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
            .unwrap().statement().await.unwrap();
        let runner = crate::runner::Runner::from_columns(None, None, Some("base".into())).unwrap();
        let mut nodes = [mac("studio"), mac("nick")];
        for node in &mut nodes {
            node.task_instances = Some(true);
            node.vm_templates.push("base".into());
        }
        nodes[0].max_concurrent_vms = 2;
        for expected in ["studio", "studio", "nick"] {
            let id = requested(1).await;
            assert_eq!(
                store::admit(id, &runner, &nodes, Utc::now()).await.unwrap(),
                store::Admission::Slot(expected.into())
            );
            nodes[1].max_concurrent_vms = 2;
        }
        store::sql("UPDATE task_instances SET slot_taken_at = NULL, host = NULL")
            .unwrap()
            .statement()
            .await
            .unwrap();
        let id = requested(1).await;
        assert_eq!(
            store::admit(id, &runner, &nodes, Utc::now()).await.unwrap(),
            store::Admission::Slot("nick".into())
        );
    }

    #[laravel::test(app = app)]
    async fn mac_fifo_keeps_hostless_waiters_in_order_across_requeues(_app: Application) {
        use store::Admission::{Queued, Slot};
        laravel::db::default_connection()
            .unwrap()
            .query("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
            .statement()
            .await
            .unwrap();
        let now = Utc::now();
        let [a, b, c, other] = [
            requested(1).await,
            requested(1).await,
            requested(1).await,
            requested(1).await,
        ];

        let runner = crate::runner::Runner::from_columns(
            Some(orbit_extension::testing::node_id("nick")),
            Some("nick".into()),
            Some("base".into()),
        )
        .unwrap();
        let other_runner = crate::runner::Runner::from_columns(
            Some(orbit_extension::testing::node_id("studio")),
            Some("studio".into()),
            Some("other".into()),
        )
        .unwrap();
        store::sql("INSERT INTO task_project_runners VALUES (1, (SELECT id FROM nodes WHERE name = 'nick'), 'base')")
            .unwrap()
            .statement()
            .await
            .unwrap();
        let mut nodes = [mac("nick"), mac("studio")];
        // One slot: the first start takes it, the others queue in the order they asked and keep their place.
        assert_eq!(
            store::admit(a, &runner, &nodes, now).await.unwrap(),
            Slot("nick".into())
        );
        assert_eq!(
            store::admit(b, &runner, &nodes, now).await.unwrap(),
            Queued { position: 1 }
        );
        assert_eq!(
            store::admit(c, &runner, &nodes, now).await.unwrap(),
            Queued { position: 2 }
        );
        assert_eq!(
            store::admit(b, &runner, &nodes, now).await.unwrap(),
            Queued { position: 1 }
        );
        // A held slot is never counted twice, and another host's slots are its own.
        assert_eq!(
            store::admit(a, &runner, &nodes, now).await.unwrap(),
            Slot("nick".into())
        );
        assert_eq!(
            store::admit(other, &other_runner, &nodes, now)
                .await
                .unwrap(),
            Slot("studio".into())
        );
        assert_eq!(queue::take_next(&nodes, &[], now).await.unwrap(), None);
        // A queued start is no requested start for the Project resume: the Mac FIFO starts it.
        assert_eq!(store::requested_starts(None).await.unwrap(), vec![a, other]);
        assert!(store::has_mac_queued_starts().await.unwrap());
        assert!(
            store::task_instance(b)
                .await
                .unwrap()
                .unwrap()
                .host
                .is_none()
        );

        // The task ends: its row and slot go together, and the oldest waiter takes the slot.
        store::end(a, crate::model::TaskStatus::Cancelled, now)
            .await
            .unwrap();
        assert_eq!(queue::take_next(&nodes, &[], now).await.unwrap(), Some(b));
        assert_eq!(queue::take_next(&nodes, &[], now).await.unwrap(), None);
        assert_eq!(store::position(c).await.unwrap(), Some(1));

        // A requeue gives the slot back and keeps the original place, ahead of a later start.
        let queued_at = |task| async move {
            store::sql("SELECT queued_at FROM task_instances WHERE task_id = ?1")
                .unwrap()
                .bind(task)
                .scalar::<String>()
                .await
                .unwrap()
        };
        let before = queued_at(b).await;
        store::requeue(b, "instance.vm_limit_reached", "full", now)
            .await
            .unwrap();
        assert_eq!(queued_at(b).await, before);
        assert_eq!(store::position(b).await.unwrap(), Some(1));
        assert_eq!(store::position(c).await.unwrap(), Some(2));
        nodes[0].max_concurrent_vms = 2;
        assert_eq!(queue::take_next(&nodes, &[], now).await.unwrap(), Some(b));
        assert!(store::give_back_slot(b).await.unwrap());
        assert!(
            store::task_instance(b)
                .await
                .unwrap()
                .unwrap()
                .host
                .is_none()
        );
        assert_eq!(store::position(b).await.unwrap(), Some(1));
        assert_eq!(queued_at(b).await, before);
        // A raised cap hands out every free slot, oldest first.
        assert_eq!(queue::take_next(&nodes, &[], now).await.unwrap(), Some(b));
        assert_eq!(queue::take_next(&nodes, &[], now).await.unwrap(), Some(c));
        assert_eq!(queue::take_next(&nodes, &[], now).await.unwrap(), None);
        // A failure that waiting cannot fix leaves the queue and frees the slot.
        // A task that already has its Instance keeps its slot, whoever asks for it back.
        store::sql("UPDATE task_instances SET instance_id = 4242 WHERE task_id = ?1")
            .unwrap()
            .bind(other)
            .statement()
            .await
            .unwrap();
        assert!(!store::drop_slot(other).await.unwrap());
        assert_eq!(
            store::admit(other, &other_runner, &nodes, now)
                .await
                .unwrap(),
            Slot("studio".into())
        );
        assert!(store::drop_slot(c).await.unwrap());
        assert_eq!(store::position(c).await.unwrap(), None);
        assert_eq!(queue::take_next(&nodes, &[], now).await.unwrap(), None);
    }

    /// A top-level task in `status`, ready at `ready_at` (seconds after `t0`).
    async fn ready_task(status: &str, ready_at: Option<i64>, t0: chrono::DateTime<Utc>) -> i64 {
        store::insert(
            &store::New {
                parent: None,
                objectives: None,
                project_id: 1,
                title: "t",
                brief: "b",
                status,
                issue: None,
                runner: None,
                mode: None,
                owner: None,
                ready_at: ready_at.map(|s| t0 + chrono::Duration::seconds(s)),
            },
            t0,
        )
        .await
        .unwrap()
    }

    #[laravel::test(app = app)]
    async fn the_hub_start_sweeps_unqueued_todo_tasks_oldest_ready_first(_app: Application) {
        laravel::db::default_connection()
            .unwrap()
            .query("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
            .statement()
            .await
            .unwrap();
        let t0 = Utc::now();
        // Ready later, but a lower id.
        let late = ready_task("todo", Some(20), t0).await;
        let early = ready_task("todo", Some(10), t0).await;
        // The same ready time as `early`: the id breaks the tie.
        let tie = ready_task("todo", Some(10), t0).await;
        let queued = ready_task("todo", Some(0), t0).await;
        store::reserve_instance(queued, "task-queued")
            .await
            .unwrap();
        store::request_start(queued, t0).await.unwrap();
        let flagged = ready_task("todo", Some(0), t0).await;
        store::flag(flagged, AttentionReason::StartFailed, None, t0)
            .await
            .unwrap();
        // A reservation whose request ended for good, without a flag, queues again.
        let ended = ready_task("todo", Some(30), t0).await;
        store::reserve_instance(ended, "task-ended").await.unwrap();
        ready_task("backlog", None, t0).await;
        // Requested backlog tasks pass through promotion before the todo sweep sees them.
        let pending = ready_task("backlog", None, t0).await;
        store::reserve_instance(pending, "task-pending")
            .await
            .unwrap();
        store::request_start(pending, t0).await.unwrap();
        // A todo subtask belongs to its task's start.
        store::sql("UPDATE tasks SET status = 'todo' WHERE id = ?1")
            .unwrap()
            .bind(task(Some((late, 1))).await)
            .statement()
            .await
            .unwrap();

        assert_eq!(
            store::unqueued_todo().await.unwrap(),
            vec![early, tie, late, ended]
        );
        // Queued starts resume oldest ready first too.
        for id in [late, early] {
            store::reserve_instance(id, &format!("task-{id}"))
                .await
                .unwrap();
            store::request_start(id, t0).await.unwrap();
        }
        assert_eq!(
            store::requested_starts(None).await.unwrap(),
            vec![queued, early, late]
        );
        assert_eq!(store::unqueued_todo().await.unwrap(), vec![tie, ended]);
        let row = store::get(pending).await.unwrap().unwrap();
        assert_eq!((row.status.as_str(), row.ready_at), ("backlog", None));
    }
}
