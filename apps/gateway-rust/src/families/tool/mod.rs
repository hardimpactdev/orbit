use laravel::routing::Routing;

mod package;
mod public_repository;
mod release;
mod repository;
#[allow(
    dead_code,
    reason = "repository policy is staged ahead of public admission"
)]
mod repository_policy;
mod repository_remove_plan;

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] =
    &[repository::HANDLER, release::HANDLER, package::HANDLER];

pub(crate) fn register_public(routing: &mut Routing) {
    routing.api(|route| {
        route.delete(
            "/v1/apt-repositories/{repository}",
            public_repository::remove,
        );
    });
}
