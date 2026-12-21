//! Connects the app-dev and macOS runner model forwarders to Gateway-owned guards and the CLIProxyAPI relay.

use std::net::SocketAddr;

use laravel::{
    container::Inject,
    http::{IntoResponse as _, Next, Request, Response, middleware},
};
use orbit_ai_forwarder::NODE_PROOF;
use orbit_extension::{HostResult, Refusal};

use crate::AppState;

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
    let proof = request
        .headers()
        .get(NODE_PROOF)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(refused)?;
    admit(&state.subject_prefix, &caller.node, proof).await
}

/// Admits a node whose registered key signed the forwarding proof
/// ([`crate::access::instance_caller::forwarder`], which Instance callers share).
async fn admit(prefix: &str, name: &str, proof: &str) -> HostResult<()> {
    match crate::access::instance_caller::forwarder(prefix, name, proof).await {
        Ok(true) => Ok(()),
        _ => Err(refused()),
    }
}

fn refused() -> Refusal {
    Refusal::new(
        403,
        "ai_router.node_refused",
        "An authenticated app-dev or macOS model forwarder is required.",
    )
}

#[cfg(test)]
mod tests;
