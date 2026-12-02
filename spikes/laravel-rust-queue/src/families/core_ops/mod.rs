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
