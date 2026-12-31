use std::{net::SocketAddr, time::Duration};

use laravel::db::Connection;
use orbit_extension::{
    Host, HostResult, OperationFacts, OperationStatus, Refusal, RouteCreate, RouteFacts,
    RoutePublication, RouteTarget, task_insights::FactsCall,
};

use crate::{
    SLUG, exporters, grafana, store,
    store::{Readiness, Stack},
    workload::Workload,
};

// The core Docker create action can spend up to 25 minutes pulling an image and starting it.
const CHILD_TIMEOUT: Duration = Duration::from_mins(26);

pub(super) async fn route(host: &dyn Host, placement: &Stack) -> HostResult<Option<RouteFacts>> {
    let route = host.route(&placement.domain).await?;
    if let Some(route) = &route
        && (Some(route.id) != placement.route_id
            || route.node != placement.node
            || route.upstream.as_deref() != Some(&Workload::Grafana.url()))
    {
        return Err(Refusal::conflict(
            "metrics.route_taken",
            format!("The Route {} is already in use.", placement.domain),
        ));
    }
    Ok(route)
}

pub(super) async fn active(host: &dyn Host, db: &Connection) -> HostResult<Stack> {
    let missing = || {
        Refusal::conflict(
            "metrics.assignment_missing",
            "Deploy Metrics to publish Grafana.",
        )
    };
    let placement = store::stack(db).await?.ok_or_else(missing)?;
    if route(host, &placement)
        .await?
        .is_none_or(|route| route.status != "active")
    {
        return Err(missing());
    }
    Ok(placement)
}

pub(super) async fn enable(
    host: &dyn Host,
    db: &Connection,
    placement: Stack,
    hub: SocketAddr,
) -> HostResult<()> {
    let first = store::stack(db).await?.is_none();
    if first {
        store::place(db, &placement).await?;
    }
    let published = route(host, &placement)
        .await?
        .is_some_and(|route| route.status == "active");
    if published {
        host.refresh_routes(&placement.node).await?;
    }
    // First, so that a configuration that cannot be used leaves the stack ready as it was.
    converge_prometheus(host, db).await?;
    for workload in Workload::ALL {
        // An exporter is recorded either before Prometheus asks for its way, or after its Process is on record: no one that
        // Prometheus finds keeps it out.
        // The nodes of the exporters keep their access until Prometheus started, also while a former one goes.
        let publishing = if matches!(workload, Workload::Prometheus) {
            let publishing = exporters::publishing(host).await?;
            let opened = match exporters::open_to_scraper(host, db, &placement.node).await {
                Ok(opened) => opened,
                Err(error) => {
                    if first {
                        store::remove_stack(db).await?;
                    }
                    return Err(error);
                }
            };
            if !first && placement.readiness == Readiness::Ready {
                store::set_readiness(db, Readiness::Initializing).await?;
            }
            Some((publishing, opened))
        } else {
            None
        };
        if let Some(process) = host
            .process(&placement.node, &workload.name(&placement))
            .await?
        {
            let replace = matches!(workload, Workload::Grafana)
                && placement.readiness == Readiness::ReplaceGrafana;
            if Workload::running(&process) && !replace {
                continue;
            }
            settled(host, host.process_destroy(process.id).await?).await?;
        }
        let process = workload.spec(&placement, hub, host.name_prefix());
        let started = host.process_create(process).await?;
        // On record it is what an exporter opens to from now on.
        let opened = publishing.map(|(_, opened)| opened);
        settled(host, started).await?;
        drop(opened);
        if matches!(workload, Workload::Grafana) && placement.readiness == Readiness::ReplaceGrafana
        {
            store::set_readiness(db, Readiness::Initializing).await?;
        }
    }
    if !published {
        let (id, operation) = host
            .route_create(RouteCreate {
                domain: placement.domain.clone(),
                publication: RoutePublication::ExtensionPrivate(SLUG),
                target: RouteTarget::Proxy {
                    node: placement.node.clone(),
                    upstream: Workload::Grafana.url(),
                },
            })
            .await?;
        store::record_route(db, id).await?;
        settled(host, operation).await?;
    }
    grafana::initialize(host, db, &placement).await?;
    exporters::refresh_listeners(host, db, exporters::scraper(host, db).await?).await
}

/// Gives the Prometheus on record the scrape rule of this release. It checks the configuration before its container is replaced, and
/// the one from before stays when that or the replacement fails. A stopped one gets it too and stays stopped: somebody can start it
/// again at any time. After this, no Prometheus is left that would take in what is inside the Instances.
///
/// One that starts with it reads every exporter at once, so those let it in first, and their nodes keep their access until it runs.
pub(super) async fn converge_prometheus(host: &dyn Host, db: &Connection) -> HostResult<()> {
    // `metrics.enable` and any number of exporters can want it at once. Whoever holds it waits for [`exporters::publishing`] alone.
    let _lock = host.lock(SLUG, "prometheus").await?;
    let Some(placement) = store::stack(db).await? else {
        return Ok(());
    };
    let name = Workload::Prometheus.name(&placement);
    let Some(process) = host.process(&placement.node, &name).await? else {
        return Ok(());
    };
    // One on its way is made with this configuration: a Hub that restarts gives up on those of the release before.
    if process.status == "creating" {
        return Ok(());
    }
    // The answer to a create can be lost, so Docker says whether there is a container that never told of itself.
    if process.runtime_status.is_none() && host.docker_process_state(&process).await?.is_none() {
        return Ok(());
    }
    let hub = host.node_http_address().ok_or_else(|| {
        Refusal::conflict(
            "metrics.discovery_unavailable",
            "Configure the Hub's WireGuard HTTP address.",
        )
    })?;
    let desired = Workload::Prometheus.spec(&placement, hub, host.name_prefix());
    let opened = if host.process_reconcile_starts(process.id, &desired).await? {
        // An exporter that gets on record meanwhile finds this Prometheus and lets it in itself.
        let _publishing = exporters::publishing(host).await?;
        Some(exporters::open_to_scraper(host, db, &placement.node).await?)
    } else {
        None
    };
    if let Some(operation) = host.process_reconcile_docker(process.id, desired).await? {
        settled(host, operation).await?;
    }
    drop(opened);
    Ok(())
}

pub(super) async fn disable(host: &dyn Host, db: &Connection) -> HostResult<()> {
    let Some(placement) = store::stack(db).await? else {
        return Ok(());
    };
    store::set_readiness(db, Readiness::Initializing).await?;
    exporters::refresh_listeners(host, db, None).await?;
    if let Some(route) = host.route(&placement.domain).await?
        && Some(route.id) == placement.route_id
    {
        settled(host, host.route_destroy(route.id).await?).await?;
    }
    for workload in Workload::ALL.into_iter().rev() {
        if let Some(process) = host
            .process(&placement.node, &workload.name(&placement))
            .await?
        {
            settled(host, host.process_destroy(process.id).await?).await?;
        }
    }
    store::remove_stack(db).await?;
    // Tasks finds the node no more, so nothing sends the facts again. A node that is away keeps a copy that nobody asks for.
    if let Err(error) = host
        .metrics_task_facts(&placement.node_id, &FactsCall::Forget)
        .await
    {
        tracing::warn!(
            code = error.code,
            "the node that ran Metrics may still have its copy of the task facts"
        );
    }
    Ok(())
}

pub(super) async fn settled(host: &dyn Host, operation: OperationFacts) -> HostResult<()> {
    let outcome = host.wait_operation(operation.id, CHILD_TIMEOUT).await?;
    if outcome.status == OperationStatus::Succeeded {
        Ok(())
    } else {
        Err(Refusal::conflict(
            "metrics.child_failed",
            format!("{} Operation {} failed.", outcome.kind, outcome.id),
        ))
    }
}
