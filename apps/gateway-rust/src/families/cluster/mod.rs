use laravel::routing::Routing;

mod admission;
pub(in crate::families) use admission::lock_router;
mod public;
#[allow(
    dead_code,
    reason = "Router publication helpers retained alongside catalog"
)]
mod publication;
mod router_set;
pub(crate) mod worker;
#[allow(
    dead_code,
    reason = "Router workflow helpers retained alongside native admission"
)]
mod workflow;

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] = &[router_set::HANDLER];

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.put("/v1/clusters/{cluster}/router/{node}", public::set);
        route.delete("/v1/clusters/{cluster}/router", public::unset);
    });
}
