use std::{net::SocketAddr, time::Duration};

use laravel::db::Connection;
use orbit_extension::{
    Host, HostResult, OperationFacts, OperationStatus, Refusal, RouteCreate, RouteFacts,
    RoutePublication, RouteTarget,
};

use crate::{SLUG, store, store::Stack, workload::Workload};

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

pub(super) async fn enable(
    host: &dyn Host,
    db: &Connection,
    placement: Stack,
    gateway: SocketAddr,
) -> HostResult<()> {
    if store::stack(db).await?.is_none() {
        store::place(db, &placement).await?;
    }
    let credentials = store::credentials(db).await?;
    for workload in Workload::ALL {
        if let Some(process) = host
            .process(&placement.node, &workload.name(&placement))
            .await?
        {
            if Workload::running(&process) {
                continue;
            }
            settled(host, host.process_destroy(process.id).await?).await?;
        }
        let process = workload.spec(&placement, gateway, host.name_prefix(), &credentials);
        settled(host, host.process_create(process).await?).await?;
    }
    if route(host, &placement)
        .await?
        .is_some_and(|route| route.status == "active")
    {
        return Ok(());
    }
    let (id, operation) = host
        .route_create(RouteCreate {
            domain: placement.domain,
            publication: RoutePublication::ExtensionPrivate(SLUG),
            target: RouteTarget::Proxy {
                node: placement.node,
                upstream: Workload::Grafana.url(),
            },
        })
        .await?;
    store::record_route(db, id).await?;
    settled(host, operation).await
}

pub(super) async fn disable(host: &dyn Host, db: &Connection) -> HostResult<()> {
    let Some(placement) = store::stack(db).await? else {
        return Ok(());
    };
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

async fn settled(host: &dyn Host, operation: OperationFacts) -> HostResult<()> {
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
