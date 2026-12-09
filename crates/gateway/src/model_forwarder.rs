//! Connects the app-dev model forwarder to Gateway-owned guards and the CLIProxyAPI relay.

use std::net::SocketAddr;

use laravel::{
    container::Inject,
    http::{IntoResponse as _, Next, Request, Response, middleware},
};
use orbit_ai_forwarder::NODE_PROOF;
use orbit_extension::{HostResult, Refusal};

use crate::{AppState, db};

pub(crate) fn routes(router: &mut laravel::routing::Router) {
    router.middleware(authenticate).group(|router| {
        for extension in crate::extensions::registry().iter() {
            extension.node_routes(router);
        }
    });
}

#[middleware]
async fn authenticate(state: Inject<AppState>, request: Request, next: Next) -> Response {
    match authorize(&state, &request).await {
        Ok(()) => next.run(request).await,
        Err(error) => error.into_response(),
    }
}

async fn authorize(state: &AppState, request: &Request) -> HostResult<()> {
    let socket_peer = request
        .extension::<axum::extract::ConnectInfo<SocketAddr>>()
        .ok_or_else(refused)?
        .0
        .ip();
    let (peer, _) = crate::access::resolve_peer_ip(socket_peer, request.headers());
    let caller = crate::access::wireguard_caller(peer)
        .await
        .map_err(|_| refused())?
        .ok_or_else(refused)?;
    let node = db::get_node(&caller.node)
        .await
        .map_err(|_| refused())?
        .ok_or_else(refused)?;
    let key = node.nats_key.ok_or_else(refused)?;
    let proof = request
        .headers()
        .get(NODE_PROOF)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(refused)?;
    if !orbit_ai_forwarder::verify_node_proof(&key, &state.subject_prefix, &caller.node, proof)
        || !db::access::has_active_role(&caller.node, "app-dev")
            .await
            .map_err(|_| refused())?
    {
        return Err(refused());
    }
    Ok(())
}

fn refused() -> Refusal {
    Refusal::new(
        403,
        "ai_router.node_refused",
        "An authenticated app-dev model forwarder is required.",
    )
}

#[cfg(test)]
mod tests;
