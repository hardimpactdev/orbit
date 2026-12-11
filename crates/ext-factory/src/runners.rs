mod api;
mod pool;
mod store;
mod workload;

use std::time::Duration;

use orbit_extension::{
    GitHubRunner, Host, HostResult, OperationFacts, OperationStatus, ProcessFacts, Refusal,
    StartProcess,
};

use crate::SLUG;
use store::{Place, Runner};

pub(super) use api::{configure, list};
pub(super) use pool::Pool;
pub(super) use store::project_has_runners;

const CHILD_TIMEOUT: Duration = Duration::from_mins(26);

fn lock_key(node: &str) -> String {
    format!("ci-places:{node}")
}

fn disabled() -> Refusal {
    Refusal::conflict("extension.disabled", "The Factory extension is disabled.")
}

async fn process(
    host: &dyn Host,
    place: &Place,
    runner: &Runner,
) -> HostResult<Option<ProcessFacts>> {
    host.process(&place.node, &runner.name).await
}

async fn settle(host: &dyn Host, operation: OperationFacts) -> HostResult<()> {
    let outcome = host.wait_operation(operation.id, CHILD_TIMEOUT).await?;
    if outcome.status == OperationStatus::Succeeded {
        return Ok(());
    }
    Err(Refusal::conflict(
        "ci.process_failed",
        format!("{} Operation {} failed.", outcome.kind, outcome.id),
    ))
}

async fn ensure_running(host: &dyn Host, place: &Place, runner: &Runner) -> HostResult<()> {
    if let Some(process) = process(host, place, runner).await? {
        let runtime = host.docker_process_state(&process).await?;
        if process.status == "active" && runtime.as_deref() == Some("running") {
            return Ok(());
        }
        let registration = host.github_runner(&runner.repository, &runner.name).await?;
        if registration.is_some_and(|registration| registration.busy) {
            return Err(busy());
        }
        if process.status == "active" && runtime.is_some() && registration.is_some() {
            return settle(
                host,
                host.docker_process_control(process.id, StartProcess::Running)
                    .await?,
            )
            .await;
        }
        settle(host, host.process_destroy(process.id).await?).await?;
    }
    let token = host.github_runner_registration(&runner.repository).await?;
    settle(
        host,
        host.process_create(workload::spec(&place.node, runner, token))
            .await?,
    )
    .await
}

fn busy() -> Refusal {
    Refusal::conflict(
        "ci.runner_busy",
        "The runner has an active GitHub Actions job.",
    )
}

async fn teardown(host: &dyn Host, place: &Place) -> HostResult<()> {
    let Some(runner) = &place.runner else {
        return Ok(());
    };
    let registration = teardown_registration(
        place,
        host.github_runner(&runner.repository, &runner.name).await,
    )?;
    if registration.is_some_and(|registration| registration.busy) {
        return Err(busy());
    }
    if let Some(process) = process(host, place, runner).await? {
        settle(host, host.process_destroy(process.id).await?).await?;
    }
    if let Some(registration) = registration {
        host.github_runner_remove(&runner.repository, registration.id)
            .await?;
    }
    Ok(())
}

/// The GitHub App refuses runner access when the repository is gone or the App was uninstalled from it.
const GITHUB_ACCESS_GONE: &str = "github.runner_access_required";

/// Reads the runner registration a retiring place still has on GitHub.
///
/// Without repository access GitHub can no longer schedule a job on the runner, and the Gateway can neither see
/// nor remove its registration. The local container and row are then removed anyway, so a deleted repository or
/// an uninstalled App never wedges the place, its node or its Project.
fn teardown_registration(
    place: &Place,
    registration: HostResult<Option<GitHubRunner>>,
) -> HostResult<Option<GitHubRunner>> {
    match registration {
        Err(error) if error.code == GITHUB_ACCESS_GONE => {
            tracing::warn!(
                node = place.node,
                place = place.number,
                repository = place
                    .runner
                    .as_ref()
                    .map(|runner| runner.repository.as_str()),
                "GitHub runner access is gone; tearing down the local runner without removing its registration"
            );
            Ok(None)
        }
        other => other,
    }
}

/// Runs [`reconcile`] in the background, outside the caller's node lock.
fn schedule_reconcile() {
    laravel::task::spawn(async {
        if let Err(error) = reconcile().await {
            tracing::warn!(%error, "factory runner reconciliation failed");
        }
    });
}

pub(super) async fn reconcile() -> HostResult<()> {
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(|_| Refusal::new(500, "internal", "Could not resolve the Factory host."))?;
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    let db = host.database()?;
    let places = store::list(&db, None).await?;
    let mut nodes: Vec<_> = places.iter().map(|place| place.node.as_str()).collect();
    nodes.dedup();
    for node in nodes {
        let _lock = host.lock(SLUG, &lock_key(node)).await?;
        if !host.extension_enabled(SLUG).await? {
            break;
        }
        if !host.node(node).await?.is_some_and(|node| node.online) {
            continue;
        }
        for place in store::list(&db, Some(node)).await? {
            let result = if place.retiring {
                match teardown(&*host, &place).await {
                    Ok(()) => store::delete(&db, &place).await,
                    Err(error) => Err(error),
                }
            } else if let Some(runner) =
                place.runner.as_ref().filter(|_| place.proof_copy.is_none())
            {
                ensure_running(&*host, &place, runner).await
            } else {
                Ok(())
            };
            if let Err(error) = result {
                tracing::warn!(
                    node,
                    place = place.number,
                    code = error.code,
                    "CI place reconciliation failed"
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
