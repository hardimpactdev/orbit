mod sleep;
mod sleep_bus;

use laravel::routing::Routing;

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post("/v1/private/instance-power/sleep/admit", sleep::admit);
    });
}

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] = &[sleep::ENGINE_HANDLER];
