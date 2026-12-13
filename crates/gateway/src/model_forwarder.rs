//! Connects the app-dev and macOS runner model forwarders to Gateway-owned guards and the CLIProxyAPI relay.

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
    let proof = request
        .headers()
        .get(NODE_PROOF)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(refused)?;
    admit(&state.subject_prefix, &caller.node, proof).await
}

/// Admits a node whose registered key signed the forwarding proof: a Linux node with the active `app-dev` role,
/// or a macOS task runner, which cannot hold the Linux-only `app-dev` role, so its platform admits it.
async fn admit(prefix: &str, name: &str, proof: &str) -> HostResult<()> {
    let node = db::get_node(name)
        .await
        .map_err(|_| refused())?
        .ok_or_else(refused)?;
    let key = node.nats_key.as_deref().ok_or_else(refused)?;
    if !orbit_ai_forwarder::verify_node_proof(key, prefix, name, proof) {
        return Err(refused());
    }
    if node.platform != "macos"
        && !db::access::has_active_role(name, "app-dev")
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
        "An authenticated app-dev or macOS model forwarder is required.",
    )
}

#[cfg(test)]
mod tests;
