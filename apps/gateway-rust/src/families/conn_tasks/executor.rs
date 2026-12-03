//! Private transitions for managed no-op and single-sleep fixture proofs.

use laravel::routing::Routing;

#[path = "executor_proof.rs"]
mod executor_proof;
pub(crate) use executor_proof::run_public_proof;

use crate::firewall_notices;

// The extracted coordinator shares the engine's lock on the Gateway writer.
mod engine {
    pub(super) fn fail(code: &str) -> laravel::Error {
        laravel::abort_with(409, code.to_owned())
    }
}

/// Register only on the private Gateway listener. The stock helper owns admission,
/// signing, publishing and waiting. Both fixture kinds use the same transitions.
pub(crate) fn register_private_routes(routing: &mut Routing) {
    routing.routes(|route| {
        route.post("/engine/executor-proof/start", executor_proof::start);
        route.post("/engine/executor-proof/finish", executor_proof::finish);
    });
}

pub(crate) fn register_public_route(routing: &mut Routing) {
    routing.api(|route| {
        route.post("/v1/nodes/{node}/executor/proof", executor_proof::diagnose);
    });
}
