//! Connects the app-dev model forwarder to Gateway-owned guards and the CLIProxyAPI relay.

use std::net::SocketAddr;

use futures::StreamExt as _;
use laravel::{
    container::Inject,
    http::{IntoResponse as _, Next, Request, Response, middleware},
};
use orbit_ai_forwarder::{GuardStore, NODE_PROOF, Snapshot, snapshot_subject};
use orbit_extension::{HostResult, Refusal};

use crate::{AppState, db};

pub(crate) async fn start(state: &AppState, address: Option<SocketAddr>) -> anyhow::Result<()> {
    let store = GuardStore::open(state.nats.clone(), &state.subject_prefix).await?;
    let topic = snapshot_subject(&state.subject_prefix, "*");
    let mut requests = state.nats.subscribe(topic).await?;
    state.nats.flush().await?;
    let state = state.clone();
    laravel::task::spawn(async move {
        while let Some(request) = requests.next().await {
            if let Err(error) = answer(&state, &store, address, request).await {
                tracing::warn!(%error, "AI Router guard snapshot response failed");
            }
        }
        tracing::error!("AI Router guard snapshot subscription ended");
        std::process::exit(1);
    });
    Ok(())
}

async fn answer(
    state: &AppState,
    store: &GuardStore,
    address: Option<SocketAddr>,
    request: async_nats::Message,
) -> anyhow::Result<()> {
    let Some(reply) = request.reply else {
        return Ok(());
    };
    let Some(node) = request.subject.split('.').nth(2) else {
        return Ok(());
    };
    if !crate::objects::own_inbox(node, &reply)
        || !db::access::has_active_role(node, "app-dev")
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?
    {
        return Ok(());
    }
    let guards = store.snapshot(node).await?;
    let snapshot = Snapshot {
        origin: address,
        guards,
    };
    state
        .nats
        .publish(reply, serde_json::to_vec(&snapshot)?.into())
        .await?;
    Ok(())
}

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
    let peer = request
        .extension::<axum::extract::ConnectInfo<SocketAddr>>()
        .ok_or_else(refused)?
        .0
        .ip();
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
