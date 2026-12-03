pub(crate) mod cli_converge;
pub(crate) mod conn_server_rollout;
#[allow(
    dead_code,
    reason = "Fleet membership is staged ahead of public admission"
)]
mod membership;
mod peer_dns;
mod peer_dns_policy;
mod peer_dns_worker;
mod public;
pub(crate) mod rollout;
pub(crate) mod worker;

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] = &[
    rollout::HANDLER,
    cli_converge::HANDLER,
    conn_server_rollout::HANDLER,
];

pub(super) fn register(routing: &mut laravel::routing::Routing) {
    routing.api(|route| {
        route.post("/v1/fleet/rollout", public::rollout);
        route.post("/v1/fleet/reboot", public::reboot);
        route.post("/v1/fleet/cli/converge", public::cli);
        route.post("/v1/fleet/conn-server/rollout", public::conn_server);
        route.post("/v1/fleet/nodes/{node}/peer-dns", peer_dns::start);
    });
}
