use std::time::Duration;

use laravel::db::Connection;
use orbit_extension::{
    Host, HostResult, OperationFacts, OperationStatus, Refusal, RouteCreate, RouteFacts,
    RoutePublication, RouteTarget,
};

use crate::{
    SLUG,
    image::Version,
    store::{self, Stack},
    workload::{UPSTREAM, Workload},
};

const CHILD_TIMEOUT: Duration = Duration::from_mins(26);

pub(super) async fn require_node(host: &dyn Host, name: &str) -> HostResult<()> {
    let node = host
        .node(name)
        .await?
        .ok_or_else(|| Refusal::new(404, "not_found", format!("Node {name} not found.")))?;
    if node.platform != "linux" || !node.online || !node.wireguard_peer || !node.serves_routes {
        return Err(Refusal::conflict(
            "analytics.node_unavailable",
            "Select an online Linux node with a WireGuard address and an active Caddy role.",
        ));
    }
    Ok(())
}

pub(super) async fn route(host: &dyn Host, placement: &Stack) -> HostResult<Option<RouteFacts>> {
    let route = host.route(&placement.domain).await?;
    if let Some(route) = &route
        && (Some(route.id) != placement.route_id
            || route.node != placement.node
            || route.upstream.as_deref() != Some(UPSTREAM))
    {
        return Err(Refusal::conflict(
            "analytics.route_taken",
            format!("The Route {} is already in use.", placement.domain),
        ));
    }
    Ok(route)
}

pub(super) async fn enable(host: &dyn Host, db: &Connection, placement: Stack) -> HostResult<()> {
    if store::stack(db).await?.is_none() {
        store::place(db, &placement).await?;
    }
    let runtime = store::prepare_runtime(db, &placement.node).await?;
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
        let spec = workload.spec(&placement, &runtime, host.name_prefix());
        settled(host, host.process_create(spec).await?).await?;
    }
    if route(host, &placement)
        .await?
        .is_some_and(|route| route.status == "active")
    {
        return host.refresh_routes(&placement.node).await;
    }
    let (id, operation) = host
        .route_create(RouteCreate {
            domain: placement.domain,
            publication: RoutePublication::ExtensionPrivate(SLUG),
            target: RouteTarget::Proxy {
                node: placement.node,
                upstream: UPSTREAM.into(),
            },
        })
        .await?;
    store::record_route(db, id).await?;
    settled(host, operation).await
}

pub(super) async fn disable(host: &dyn Host, db: &Connection) -> HostResult<()> {
    if store::has_tracking(db).await? {
        return Err(Refusal::conflict(
            "analytics.tracking_enabled",
            "Disable Instance tracking before removing its Plausible stack.",
        ));
    }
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

pub(super) async fn update(
    host: &dyn Host,
    db: &Connection,
    node: &str,
    process: i64,
    version: Version,
    image: String,
) -> HostResult<()> {
    // Migrations can commit before a health failure or a Gateway restart. Keep the requested
    // pin for retries and future deployments of these volumes, even if Docker restores the old container.
    store::pin_image(db, node, version, &image).await?;
    settled(host, host.process_update_image(process, image).await?).await
}

pub(super) async fn settled(host: &dyn Host, operation: OperationFacts) -> HostResult<()> {
    let outcome = host.wait_operation(operation.id, CHILD_TIMEOUT).await?;
    if outcome.status == OperationStatus::Succeeded {
        Ok(())
    } else {
        Err(Refusal::conflict(
            "analytics.child_failed",
            format!("{} Operation {} failed.", outcome.kind, outcome.id),
        ))
    }
}
