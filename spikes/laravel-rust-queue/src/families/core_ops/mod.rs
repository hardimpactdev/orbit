pub(crate) mod metrics_exporter;
mod vault_retention;
#[cfg(test)]
mod ai_router_result;
#[cfg(test)]
mod vault_result;

use laravel::routing::Routing;

use crate::{firewall, firewall_deny, firewall_list, firewall_remove, route_create, route_ingress};

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post("/v1/nodes/{node}/firewall-rules/allow", firewall::allow);
        route.post("/v1/nodes/{node}/firewall-rules/deny", firewall_deny::deny);
        route.post("/v1/nodes/{node}/firewall-rules/remove", firewall_remove::remove);
        route.get("/v1/firewall-rules", firewall_list::list);
    });
}

pub(crate) fn register_private_routes(routing: &mut Routing) {
    routing.api(|route| {
        route.post("/v1/routes", route_create::admit);
        route.delete("/v1/routes/{route}", route_ingress::destroy);
        route.patch("/v1/routes/{route}", route_ingress::update);
    });
}


pub(crate) fn register_vault(routing: &mut Routing) {
    routing.api(|route| {
        route.delete("/v1/vault", vault_retention::retain);
    });
}

async fn advance_metrics(id: i64, deadline: bool) -> laravel::Result<()> {
    let _writer = crate::engine::WRITER.lock().await;
    let mut tx = crate::activity_http::gateway_db()?.begin().await?;
    crate::engine::claim(&mut tx, id).await?;
    metrics_exporter::settle(&mut tx, id, deadline).await?;
    tx.commit().await?;
    Ok(())
}

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] = &[
    super::EngineHandler {
        supports: metrics_exporter::for_kind,
        advance: |id, deadline| Box::pin(advance_metrics(id, deadline)),
        on_receipt: |_, _| Box::pin(async { Ok(()) }),
    },
    super::EngineHandler {
        supports: |kind| matches!(kind, "firewall.allow" | "firewall.deny" | "firewall.remove")
            || crate::route_engine::for_kind(kind),
        advance: |id, deadline| Box::pin(crate::engine::advance_core(id, deadline)),
        on_receipt: |node, line| Box::pin(crate::engine::on_receipt_core(node, line)),
    },
];
