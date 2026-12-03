mod public_release;
pub(crate) mod release;
mod release_artifact;
pub(crate) mod release_facts;
mod release_grants;
mod release_layout;
mod release_lock;
mod release_records;
mod release_request;
mod release_retained;

pub(super) fn register(routing: &mut laravel::routing::Routing) {
    routing.api(|route| {
        route.post("/v1/gateway/releases", public_release::deploy);
        route.post(
            "/v1/gateway/releases/{release}/rollback",
            public_release::rollback,
        );
    });
}

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] = &[release::HANDLER];
