use laravel::routing::Routing;

mod manager_scope;
mod package;
mod public_repository;
pub(crate) use public_repository::commit as remove_repository;
mod public_tools;
mod release;
mod repository;
#[allow(
    dead_code,
    reason = "repository comparison helpers stay staged alongside valid_definition"
)]
mod repository_policy;
mod repository_remove_plan;
pub(crate) mod worker;

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] =
    &[repository::HANDLER, release::HANDLER, package::HANDLER];

pub(crate) fn register_public(routing: &mut Routing) {
    routing.api(|route| {
        route.post("/v1/apt-repositories", public_tools::add_apt_repository);
        route.delete(
            "/v1/apt-repositories/{repository}",
            public_repository::remove,
        );
        route.post("/v1/tools", public_tools::install_tool);
        route.post("/v1/tools/{tool}/update", public_tools::update_tool);
        route.delete("/v1/tools/{tool}", public_tools::remove_tool);
        route.post(
            "/v1/nodes/{node}/tools/converge",
            public_tools::converge_tools,
        );
    });
}
