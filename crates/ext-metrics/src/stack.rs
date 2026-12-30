use std::{net::SocketAddr, time::Duration};

use laravel::db::Connection;
use orbit_extension::{
    Host, HostResult, OperationFacts, OperationStatus, Refusal, RouteCreate, RouteFacts,
    RoutePublication, RouteTarget,
};

use crate::{
    SLUG, exporters, grafana, scrape, store,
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
    // First, so a refusal leaves the stack ready as it was.
    scrape::refresh(host, db, &placement).await?;
    for workload in Workload::ALL {
        // An exporter is recorded either before Prometheus asks for its way, or after its Process is on record: no one that
        // Prometheus finds keeps it out.
        let publishing = if matches!(workload, Workload::Prometheus) {
            let publishing = exporters::publishing(host).await?;
            if let Err(error) = exporters::open_to_scraper(host, db, &placement.node).await {
                if first {
                    store::remove_stack(db).await?;
                }
                return Err(error);
            }
            if !first && placement.readiness == Readiness::Ready {
                store::set_readiness(db, Readiness::Initializing).await?;
            }
            Some(publishing)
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
        // Nobody takes the rule between the configuration and the record of the Process that holds it.
        let rule = scrape::lock(host).await?;
        let targets = scrape::targets(db).await?;
        let process = workload.spec(&placement, hub, host.name_prefix(), &targets);
        let started = host.process_create(process).await?;
        drop(rule);
        drop(publishing);
        settled(host, started).await?;
        if matches!(workload, Workload::Prometheus) && scrape::targets(db).await? != targets {
            // A node took it while the image was on the way.
            scrape::refresh(host, db, &placement).await?;
        }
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
    store::remove_stack(db).await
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
